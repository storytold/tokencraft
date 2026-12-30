import { gatewayName } from "../../deploy/cloudflare/gateway-runtime.mjs";

export const replicaProbePath = "/_tokencraft/replica-ready";
export const replicaWarmPath = "/_tokencraft/replica-warm";

const pools = new WeakMap();
const readinessTtlMs = 1_000;
// A completed all-negative sample can hide every recovered API. Check
// sooner only while empty. Concurrent callers still share one sample.
const emptyReadinessTtlMs = 250;
const probeGraceMs = 8;

function integer(value, name, minimum, maximum) {
  const number = Number(value);
  if (!/^[1-9][0-9]*$/.test(value ?? "") || !Number.isSafeInteger(number) ||
      number < minimum || number > maximum) {
    throw new Error(`${name} must be an integer from ${minimum} through ${maximum}`);
  }
  return number;
}

export function cellReplicaConfig(env) {
  const apiCount = env.TOKENCRAFT_CELL_API_REPLICAS;
  const workerCount = env.TOKENCRAFT_CELL_WORKER_REPLICAS;
  const workflowCount = env.TOKENCRAFT_CELL_WORKFLOW_REPLICAS;
  const budget = env.TOKENCRAFT_CELL_CONNECTION_BUDGET;
  const workerConnections = env.TOKENCRAFT_WORKER_DATABASE_CONNECTIONS;
  if (!apiCount && !workerCount && !workflowCount && !budget && !workerConnections) return undefined;

  const apis = integer(apiCount, "TOKENCRAFT_CELL_API_REPLICAS", 2, 4);
  const workers = integer(workerCount, "TOKENCRAFT_CELL_WORKER_REPLICAS", 1, 4);
  const workflows = workflowCount ? integer(workflowCount, "TOKENCRAFT_CELL_WORKFLOW_REPLICAS", 1, 4) : 0;
  const writerBudget = integer(budget, "TOKENCRAFT_CELL_CONNECTION_BUDGET", 1, 10_000);
  const apiPool = integer(env.TOKENCRAFT_API_DATABASE_CONNECTIONS || "10", "TOKENCRAFT_API_DATABASE_CONNECTIONS", 10, 24);
  const workerPool = integer(workerConnections || "10", "TOKENCRAFT_WORKER_DATABASE_CONNECTIONS", 10, 24);
  const workflowPool = integer(env.TOKENCRAFT_WORKFLOW_DATABASE_CONNECTIONS ?? String(workerPool),
    "TOKENCRAFT_WORKFLOW_DATABASE_CONNECTIONS", 10, 24);
  // Each API instance also opens a read pool of up to eight connections.
  const connections = apis * (apiPool + 8) + workers * workerPool + workflows * workflowPool;
  if (2 * connections > writerBudget) {
    throw new Error(`TOKENCRAFT_CELL_CONNECTION_BUDGET must cover ${2 * connections} connections for two fleets`);
  }
  return { apis, workers, workflows, workerPool, workflowPool, writerBudget };
}

export function gatewayReplicaProcess(name) {
  const group = /^gateway-[a-f0-9]{32}-(api|worker|requests|workflows)-[1-4]$/.exec(name ?? "")?.[1];
  if (group === "requests" || group === "workflows") return { role: "worker", workerLanes: group };
  return { role: group ?? "combined" };
}

export function gatewayReplicaPool(env) {
  if (!pools.has(env)) {
    const config = cellReplicaConfig(env);
    pools.set(env, config ? new ReplicaPool(env, config) : undefined);
  }
  return pools.get(env);
}

// Only the gateway can authorize and combine concurrent default usage reads.
// A routing hint keeps matching calls near its in-flight summary. Never retain
// a credential, digest, result or response body in the Worker.
async function usageReplica(request, api) {
  if (request.method !== "GET") return;
  const url = new URL(request.url);
  if (url.pathname !== "/v1/usage" || url.search) return;
  const auth = request.headers.get("Authorization");
  if (!auth || auth.length > 512 || !/^Bearer [^\s,]+$/.test(auth)) return;
  const bytes = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(auth));
  return api[new DataView(bytes).getUint32(0) % api.length];
}

class ReplicaPool {
  constructor(env, { apis, workers, workflows }) {
    this.env = env;
    this.members = gatewayName(env).then((base) => {
      const group = (name, count) => Array.from({ length: count }, (_, index) => `${base}-${name}-${index + 1}`);
      return {
        api: group("api", apis),
        worker: group(workflows ? "requests" : "worker", workers),
        workflow: group("workflows", workflows),
      };
    });
    this.cursor = Math.floor(Math.random() * apis);
    this.pending = new Map();
    this.busyUntil = new Map();
  }

  stub(name) {
    return this.env.GATEWAY.getByName(name, { locationHint: "enam" });
  }

  async probe(name) {
    try {
      const response = await this.stub(name).fetch(new Request(new URL(replicaProbePath, this.env.CONSOLE_ORIGIN), {
        signal: AbortSignal.timeout(1_200),
      }));
      await response.body?.cancel();
      return response.ok;
    } catch {
      return false;
    }
  }

  async readyMembers(ctx) {
    const { api } = await this.members;
    const now = Date.now();
    const ttl = this.readiness?.ready.size === 0 ? emptyReadinessTtlMs : readinessTtlMs;
    if (!this.readiness || (this.readiness.complete && now - this.readiness.checkedAt >= ttl)) {
      const sample = { checkedAt: now, ready: new Set(), complete: false };
      // One deadline per sample, measured from the first positive probe.
      // Individual requests never reset it, even if a peer is unresponsive.
      let release;
      let timer;
      sample.joined = new Promise((resolve) => { release = resolve; });
      sample.available = new Promise((signalReady) => {
        const completion = Promise.all(api.map(async (name) => {
          if (await this.probe(name)) {
            if (!sample.ready.size) timer = setTimeout(release, probeGraceMs);
            sample.ready.add(name);
            signalReady();
          }
        })).then(() => {
          sample.complete = true;
          clearTimeout(timer);
          release();
          signalReady();
        });
        ctx?.waitUntil(completion);
      });
      this.readiness = sample;
    }
    const sample = this.readiness;
    await sample.available;
    return { sample, api };
  }

  async forward(request, ctx) {
    const { sample, api } = await this.readyMembers(ctx);
    const preferred = await usageReplica(request, api);
    if (!sample.ready.size) return undefined;
    // Dispatch immediately to any idle, confirmed API. Only overlapping
    // requests wait briefly for the other probes in this same sample.
    if (!sample.complete && !api.some((name) => sample.ready.has(name) && !this.pending.get(name))) {
      await sample.joined;
    }
    const ready = api.filter((name) => sample.ready.has(name));
    // Track only this isolate's outstanding calls through response headers.
    // The original response (including a streaming body) passes through untouched.
    const now = Date.now();
    // When every ready peer recently failed, all penalties are equal.
    // A fast 503 can then win every least-pending decision while recovering
    // peers wait for headers. Rotate until the first penalty expires.
    const recovering = ready.every((name) => this.busyUntil.get(name) > now);
    let index = 0;
    let best = Infinity;
    for (let offset = 0; offset < ready.length; offset++) {
      const candidate = (this.cursor + offset) % ready.length;
      const member = ready[candidate];
      // A fast 503 must not attract all subsequent requests. Give it a
      // bounded penalty, allowing fallback even if every replica is busy.
      const penalty = this.busyUntil.get(member) > now ? 2 : 0;
      const score = recovering ? 0 : (this.pending.get(member) ?? 0) + penalty;
      if (score < best) {
        best = score;
        index = candidate;
      }
    }
    // At most one extra outstanding header wait. Never override the 503
    // penalty, rotate-all-recovering behavior, or membership in the sample.
    if (preferred && !recovering && sample.ready.has(preferred)
        && !(this.busyUntil.get(preferred) > now)
        && (this.pending.get(preferred) ?? 0) <= best + 1) {
      index = ready.indexOf(preferred);
    }
    const name = ready[index];
    this.cursor = (index + 1) % ready.length;
    this.pending.set(name, (this.pending.get(name) ?? 0) + 1);
    try {
      // The submission may have committed even if the response was lost.
      const response = await this.stub(name).fetch(request);
      if (response.status === 503) this.busyUntil.set(name, Date.now() + readinessTtlMs);
      return response;
    } catch (error) {
      this.busyUntil.set(name, Date.now() + readinessTtlMs);
      throw error;
    } finally {
      this.pending.set(name, this.pending.get(name) - 1);
    }
  }

  async warmMembers(members) {
    return Promise.allSettled(members.map(async (name) => {
      const response = await this.stub(name).fetch(new Request(new URL(replicaWarmPath, this.env.CONSOLE_ORIGIN)));
      await response.body?.cancel();
      if (!response.ok) throw new Error("TokenCraft replica is unavailable");
    }));
  }

  async warmWorkers() {
    const { worker, workflow } = await this.members;
    const results = await this.warmMembers([...worker, ...workflow]);
    const failures = results.filter((result) => result.status === "rejected").length;
    if (failures) console.warn("TokenCraft worker replicas unavailable", { failures });
  }

  async warm() {
    const { api, worker, workflow } = await this.members;
    const results = await this.warmMembers([...api, ...worker, ...workflow]);
    const readyCount = (start, end) => results.slice(start, end).filter((result) => result.status === "fulfilled").length;
    const workflowStart = api.length + worker.length;
    return {
      apisReady: readyCount(0, api.length),
      workersReady: readyCount(api.length, workflowStart),
      ...(workflow.length && { workflowsReady: readyCount(workflowStart) }),
    };
  }
}
