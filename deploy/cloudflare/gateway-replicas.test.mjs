import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import { test } from "node:test";
import { cellReplicaConfig, gatewayReplicaProcess, gatewayReplicaPool, replicaProbePath, replicaWarmPath } from "./gateway-replicas.mjs";

const configured = {
  TOKENCRAFT_CELL_API_REPLICAS: "2",
  TOKENCRAFT_CELL_WORKER_REPLICAS: "2",
  TOKENCRAFT_CELL_CONNECTION_BUDGET: "112",
};

function fixture(options = {}) {
  const dispatches = [];
  const warm = [];
  const probes = [];
  const env = {
    ...configured,
    CONSOLE_ORIGIN: "https://cell.example.test",
    DATABASE_URL: "postgres://fixture:synthetic@db.example.test/tokencraft",
    SESSION_SECRET: "fixture-session",
    TOKENCRAFT_DEMO_PAYLOAD_KEY: "fixture-payload-key",
    TOKENCRAFT_CRAFT_IDENTITY_VPC_SERVICE_ID: "00000000-0000-4000-8000-000000000001",
    TOKENCRAFT_CRAFT_IDENTITY_ORIGIN: "https://identity.example.test",
    TOKENCRAFT_CRAFT_IDENTITY_ISSUER: "https://id.example.test/realms/fixture",
    TOKENCRAFT_CRAFT_IDENTITY_SECRET: "s".repeat(43),
    TOKENCRAFT_CRAFT_IDENTITY_SERVICE: { fetch() {} },
    TOKENCRAFT_GATEWAY_IMAGE: "gateway-image-fixture",
    SOURCE_REVISION: "a".repeat(40),
    GATEWAY: {
      getByName(name) {
        assert.match(name, /^gateway-[\da-f]{32}-(api|worker)-[12]$/);
        return {
          async fetch(request) {
            const path = new URL(request.url).pathname;
            if (path === replicaProbePath) {
              probes.push(name);
              await options.beforeProbe?.(name);
              if (options.probeFailure?.(name)) throw new Error("replica probe failed");
              return new Response(null, { status: options.unavailable?.(name) ? 503 : 204 });
            }
            if (path === replicaWarmPath) {
              warm.push(name);
              return new Response(null, { status: options.unavailable?.(name) ? 503 : 204 });
            }
            dispatches.push({ name, request, body: await request.text() });
            if (options.respond) return options.respond(name, request);
            if (options.failedDispatch) throw new Error("submission reply lost");
            return new Response("data: done\n\n", { headers: { "Content-Type": "text/event-stream" } });
          },
        };
      },
    },
  };
  return { env, dispatches, warm, probes };
}

function submission() {
  return new Request("https://cell.example.test/v1/chat/completions", {
    method: "POST",
    headers: { "Idempotency-Key": "same-scoped-intent" },
    body: JSON.stringify({ stream: true }),
  });
}

test("the split cell requires valid counts and budget for two fleets", () => {
  assert.equal(cellReplicaConfig({}), undefined);
  assert.deepEqual(cellReplicaConfig(configured), { apis: 2, workers: 2, workflows: 0, workerPool: 10, writerBudget: 112 });
  assert.throws(() => cellReplicaConfig({ TOKENCRAFT_CELL_API_REPLICAS: "2" }), /WORKER_REPLICAS/);
  assert.throws(() => cellReplicaConfig({ ...configured, TOKENCRAFT_CELL_WORKER_REPLICAS: "5" }), /WORKER_REPLICAS/);
  assert.throws(() => cellReplicaConfig({ ...configured, TOKENCRAFT_CELL_CONNECTION_BUDGET: "111" }),
    /cover 112 connections/);
  assert.throws(() => cellReplicaConfig({ ...configured, TOKENCRAFT_WORKER_DATABASE_CONNECTIONS: "14" }),
    /cover 128 connections/);
});

test("the writer budget covers both generations of the three replica groups", () => {
  const env = {
    TOKENCRAFT_CELL_API_REPLICAS: "4",
    TOKENCRAFT_CELL_WORKER_REPLICAS: "4",
    TOKENCRAFT_CELL_WORKFLOW_REPLICAS: "4",
    TOKENCRAFT_API_DATABASE_CONNECTIONS: "12",
    TOKENCRAFT_CELL_CONNECTION_BUDGET: "320",
  };
  assert.deepEqual(cellReplicaConfig(env), { apis: 4, workers: 4, workflows: 4, workerPool: 10, writerBudget: 320 });
  assert.throws(() => cellReplicaConfig({ ...env, TOKENCRAFT_CELL_CONNECTION_BUDGET: "319" }),
    /cover 320 connections/);
  assert.throws(() => cellReplicaConfig({ ...env, TOKENCRAFT_CELL_WORKFLOW_REPLICAS: "5" }),
    /WORKFLOW_REPLICAS/);
});

test("each request is sent intact to one ready API replica", async () => {
  const { env, dispatches, probes } = fixture();
  const pool = gatewayReplicaPool(env);
  assert.equal(gatewayReplicaPool(env), pool);
  const requests = Array.from({ length: 4 }, submission);
  const responses = await Promise.all(requests.map((request) => pool.forward(request)));
  assert.equal(probes.length, 2);
  assert.equal(dispatches.length, 4);
  assert.equal(new Set(dispatches.map(({ name }) => name)).size, 2);
  assert.equal(dispatches.filter(({ name }) => name.endsWith("-api-1")).length, 2);
  for (const { request, body } of dispatches) {
    assert.ok(requests.includes(request));
    assert.equal(request.headers.get("Idempotency-Key"), "same-scoped-intent");
    assert.equal(body, '{"stream":true}');
  }
  for (const response of responses) {
    assert.equal(response.headers.get("Content-Type"), "text/event-stream");
    assert.equal(await response.text(), "data: done\n\n");
  }
});

test("failed readiness excludes the API replica and a failed dispatch is sent once", async () => {
  const { env, dispatches } = fixture({ probeFailure: (name) => name.endsWith("-api-1"), failedDispatch: true });
  await assert.rejects(gatewayReplicaPool(env).forward(submission()), /submission reply lost/);
  assert.equal(dispatches.length, 1);
  assert.match(dispatches[0].name, /-api-2$/);
});

test("a healthy replica can take submissions while a peer probe is pending", async () => {
  const slow = Promise.withResolvers();
  const healthy = Promise.withResolvers();
  const background = [];
  const { env, dispatches, probes } = fixture({
    async beforeProbe(name) {
      if (name.endsWith("-api-1")) await slow.promise;
      else healthy.resolve();
    },
  });
  const pool = gatewayReplicaPool(env);
  const response = pool.forward(submission(), { waitUntil: (promise) => background.push(promise) });
  try {
    await healthy.promise;
    await new Promise(setImmediate);
    assert.equal(dispatches.length, 1);
    assert.match(dispatches[0].name, /-api-2$/);
    assert.equal(background.length, 1);
    assert.equal(probes.length, 2);
  } finally {
    slow.resolve();
    await response;
    await Promise.all(background);
  }

  const previous = dispatches.length;
  await pool.forward(submission());
  await pool.forward(submission());
  assert.equal(new Set(dispatches.slice(previous).map(({ name }) => name)).size, 2);
  assert.equal(probes.length, 2);
});

test("the next readiness sample withdraws and restores an API replica", async (t) => {
  t.mock.timers.enable({ apis: ["Date"], now: 1_000 });
  let unavailable = false;
  const { env, dispatches } = fixture({ unavailable: (name) => unavailable && name.endsWith("-api-2") });
  const pool = gatewayReplicaPool(env);
  await Promise.all([pool.forward(submission()), pool.forward(submission())]);
  assert.equal(new Set(dispatches.splice(0).map(({ name }) => name)).size, 2);

  unavailable = true;
  t.mock.timers.tick(1_000);
  await Promise.all([pool.forward(submission()), pool.forward(submission())]);
  assert.ok(dispatches.splice(0).every(({ name }) => name.endsWith("-api-1")));

  unavailable = false;
  t.mock.timers.tick(1_000);
  await Promise.all([pool.forward(submission()), pool.forward(submission())]);
  assert.equal(new Set(dispatches.map(({ name }) => name)).size, 2);
});

test("scheduled warmup checks both roles and unavailable API members receive no submissions", async () => {
  const { env, dispatches, warm } = fixture({ unavailable: (name) => !name.endsWith("-worker-1") });
  const pool = gatewayReplicaPool(env);
  assert.deepEqual(await pool.warm(), { apisReady: 0, workersReady: 1 });
  assert.equal(warm.length, 4);
  assert.equal(warm.filter((name) => gatewayReplicaProcess(name).role === "worker").length, 2);
  assert.equal(await pool.forward(submission()), undefined);
  assert.equal(dispatches.length, 0);
  assert.deepEqual(gatewayReplicaProcess(`gateway-${"a".repeat(32)}`), { role: "combined" });
});

test("the hosted Worker starts all three fleets and keeps public traffic on API instances", async () => {
  const stubModule = `export class DurableObject {
    constructor(ctx, env) { this.ctx = ctx; this.env = env; }
  }
  export class WorkerEntrypoint {}`;
  const hook = registerHooks({
    resolve(specifier, context, nextResolve) {
      if (specifier === "cloudflare:workers") {
        return { url: `data:text/javascript,${encodeURIComponent(stubModule)}`, shortCircuit: true };
      }
      return nextResolve(specifier, context);
    },
  });
  const { Gateway, default: worker } = await import("./production-worker.mjs").finally(() => hook.deregister());
  const { env } = fixture();
  Object.assign(env, {
    TOKENCRAFT_CELL_API_REPLICAS: "4",
    TOKENCRAFT_CELL_WORKER_REPLICAS: "4",
    TOKENCRAFT_CELL_WORKFLOW_REPLICAS: "4",
    TOKENCRAFT_API_DATABASE_CONNECTIONS: "12",
    TOKENCRAFT_CELL_CONNECTION_BUDGET: "320",
  });
  const objects = new Map();
  const refreshes = [];
  let workflowsReady = true;
  const started = [];
  const dispatched = [];
  env.GATEWAY = {
    getByName(name) {
      if (!objects.has(name)) {
        const container = {
          images: { gateway: "fixture-image" },
          running: false,
          async interceptOutboundHttp() {},
          async setInactivityTimeout(milliseconds) { assert.equal(milliseconds, 120_000); },
          start(config) {
            this.running = true;
            started.push([name, config.env.TOKENCRAFT_PROCESS_ROLE, config.env.TOKENCRAFT_WORKER_LANES]);
          },
          getTcpPort(port) {
            assert.equal(port, 4000);
            return {
              async fetch(request) {
                if (request === "http://container/ready") {
                  if (!workflowsReady && gatewayReplicaProcess(name).workerLanes === "workflows") {
                    return new Response(null, { status: 503 });
                  }
                  return new Response(null, { headers: { "TokenCraft-Source-Revision": env.SOURCE_REVISION } });
                }
                dispatched.push([name, request.headers.get("Idempotency-Key"), await request.text()]);
                return new Response("data: done\n\n", { headers: { "Content-Type": "text/event-stream" } });
              },
            };
          },
        };
        objects.set(name, new Gateway({ id: { name }, container, waitUntil: (p) => refreshes.push(p), exports: { CraftAuthOutbound: {} } }, env));
      }
      return objects.get(name);
    },
  };
  await worker.scheduled({}, env);
  assert.equal(started.length, 12);
  for (const [name, role, workerLanes] of started) {
    assert.deepEqual({ role, workerLanes }, { workerLanes: undefined, ...gatewayReplicaProcess(name) });
  }
  assert.equal(started.filter(([, role]) => role === "api").length, 4);
  assert.equal(started.filter(([, role, lanes]) => role === "worker" && lanes === "requests").length, 4);
  assert.equal(started.filter(([, role, lanes]) => role === "worker" && lanes === "workflows").length, 4);
  workflowsReady = false;
  await assert.rejects(worker.scheduled({}, env), /role has no ready replicas/);
  workflowsReady = true;
  await worker.scheduled({}, env);
  for (let index = 0; index < 4; index++) {
    const response = await worker.fetch(submission(), env);
    assert.equal(response.status, 200);
    assert.equal(await response.text(), "data: done\n\n");
  }
  assert.equal(dispatched.length, 4);
  assert.equal(new Set(dispatched.map(([name]) => name)).size, 4);
  await Promise.all(refreshes);
  assert.equal(refreshes.length, 4);
  for (const [name, object] of objects) {
    if (gatewayReplicaProcess(name).role === "worker") object.ctx.container.running = false;
  }
  const api = objects.get(dispatched[0][0]);
  await api.fetch(submission());
  assert.equal(refreshes.length, 4);
  api.nextWorkerRefresh = Date.now() - 1;
  await Promise.all([api.fetch(submission()), api.fetch(submission())]);
  assert.equal(refreshes.length, 5);
  await refreshes.at(-1);
  assert.equal(started.length, 20);
  assert.ok(started.slice(12).every(([, role]) => role === "worker"));
  assert.equal(dispatched.length, 7);
  for (const [name, key, body] of dispatched) {
    assert.equal(gatewayReplicaProcess(name).role, "api");
    assert.equal(key, "same-scoped-intent");
    assert.equal(body, '{"stream":true}');
  }
  for (const [name, role] of started) {
    if (role === "worker") assert.equal((await objects.get(name).fetch(submission())).status, 404);
  }
});

test("overlapping admissions favor an idle peer until the slower call receives its headers", async () => {
  const waiting = Promise.withResolvers();
  const started = Promise.withResolvers();
  let first;
  const { env, dispatches } = fixture({
    async respond(name) {
      if (!first) {
        first = name;
        started.resolve();
        return waiting.promise;
      }
      return new Response(null, { status: 204 });
    },
  });
  const pool = gatewayReplicaPool(env);
  const slow = pool.forward(submission());
  await started.promise;
  try {
    for (let i = 0; i < 5; i++) await pool.forward(submission());
    assert.equal(dispatches.length, 6);
    assert.ok(dispatches.slice(1).every(({ name }) => name !== first));
  } finally {
    const stream = new Response(new ReadableStream({ start(controller) { controller.enqueue(new Uint8Array([65])); } }));
    waiting.resolve(stream);
    assert.equal(await slow, stream);
    assert.equal(stream.bodyUsed, false);
    await pool.forward(submission());
    assert.equal(dispatches.at(-1).name, first);
    await stream.body.cancel();
  }
});

test("overload and transport signals expire and do not replay or suppress requests", async (t) => {
  t.mock.timers.enable({ apis: ["Date"], now: 1_000 });
  for (const failure of ["transport", 503, 429]) {
    let call = 0;
    const { env, dispatches } = fixture({
      respond() {
        if (call++) return new Response(null, { status: 204 });
        if (failure === "transport") throw new Error("lost acknowledgment");
        return new Response(null, { status: failure });
      },
    });
    const pool = gatewayReplicaPool(env);
    const sent = pool.forward(submission());
    if (failure === "transport") await assert.rejects(sent, /lost acknowledgment/);
    else assert.equal((await sent).status, failure);
    assert.equal(dispatches.length, 1);
    const first = dispatches[0].name;
    await pool.forward(submission());
    await pool.forward(submission());
    assert.equal(dispatches[2].name === first, failure === 429);
    t.mock.timers.tick(1_001);
    await pool.forward(submission());
    await pool.forward(submission());
    assert.equal(new Set(dispatches.slice(3).map(({ name }) => name)).size, 2);
    assert.equal(dispatches.length, 5);
  }
});

test("all busy replicas still receive balanced, single-attempt traffic", async () => {
  const { env, dispatches } = fixture({ respond: () => new Response(null, { status: 503 }) });
  const pool = gatewayReplicaPool(env);
  for (let i = 0; i < 10; i++) assert.equal((await pool.forward(submission())).status, 503);
  assert.equal(dispatches.length, 10);
  assert.equal(dispatches.filter(({ name }) => name.endsWith("-api-1")).length, 5);
});
