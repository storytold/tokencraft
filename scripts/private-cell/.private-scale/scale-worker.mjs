import { WorkerEntrypoint } from "cloudflare:workers";
import base, { Gateway as OriginalGateway, ProviderJobState } from "./production-worker.mjs";
import { ProviderStateOutbound as Journal } from "./provider-job-state.mjs";
import { cellReplicaConfig, gatewayReplicaPool } from "./gateway-replicas.mjs";
import { gatewayPort } from "./gateway-runtime.mjs";
import { activeCellProfile } from "./scale-runtime.mjs";
import { routeScaleJournal } from "./scale-journal.mjs";

export { ProviderJobState };

// Only for fresh private cells. A jurisdiction changes object IDs. Keep
// the same US namespace for first access, telemetry and API-driven refresh.
// Let first access from the writer-targeted Worker guide placement. Drop
// the generic regional hint only here, inside the US jurisdiction.
const scopedBindings = new WeakMap();
function usGateways(env) {
  if (!scopedBindings.has(env)) {
    const gateways = env.GATEWAY.jurisdiction("us");
    scopedBindings.set(env, { ...env, GATEWAY: {
      getByName(name) { return gateways.getByName(name); },
    } });
  }
  return scopedBindings.get(env);
}

// Instrument the private fixture only, after the gateway chooses its response.
// Never read or buffer a response body. Expose only one of four ordinals.
export class Gateway extends OriginalGateway {
  constructor(ctx, env) {
    super(ctx, usGateways(env));
  }

  async fetch(request) {
    const url = new URL(request.url);
    if (url.pathname === "/internal/capacity" && /-(requests|workflows)-[1-4]$/.test(this.ctx.id.name)) {
      const secret = this.env.TOKENCRAFT_CAPACITY_TOKEN;
      const auth = request.headers.get("Authorization") ?? "";
      if (request.method !== "GET" || url.origin !== this.env.CONSOLE_ORIGIN || url.search ||
          !/^[0-9a-f]{64}$/.test(secret ?? "") || !/^Bearer [0-9a-f]{64}$/.test(auth) ||
          !crypto.subtle.timingSafeEqual(encoder.encode(auth.slice(7)), encoder.encode(secret))) {
        return deny(this.env);
      }
      activeCellProfile(this.env);
      if (!this.ctx.container.running) return new Response(null, { status: 503 });
      return this.ctx.container.getTcpPort(gatewayPort).fetch(new Request("http://container/internal/capacity", {
        headers: { Authorization: auth }, redirect: "error", signal: AbortSignal.timeout(2_000),
      }));
    }
    const reply = await super.fetch(request);
    const ordinal = /-api-([1-4])$/.exec(this.ctx.id.name)?.[1];
    if (!ordinal || new URL(request.url).pathname.startsWith("/_tokencraft/")) return reply;
    const result = new Response(reply.body, reply);
    result.headers.set("X-TC-Fixture-API", ordinal);
    return result;
  }
}

const accessHeader = "X-TokenCraft-Cell-Access";
const metricsHeader = "X-TokenCraft-Cell-Metrics";
const auditHeader = "X-TokenCraft-Cell-Audit";
const encoder = new TextEncoder();
const deny = (env) => new Response(null, { status: 404, headers: {
  "Cache-Control": "no-store", "X-TC-Fixture": env.TC_FIXTURE_MARKER ?? "unset",
} });

export class ProviderStateOutbound extends WorkerEntrypoint {
  fetch(request) {
    return routeScaleJournal(request, activeCellProfile(this.env), this.env, Journal.prototype.fetch);
  }
}

function allowedRoute(method, pathname, scope) {
  if (method === "GET") {
    if (["/ready", "/v1/features", "/v1/usage"].includes(pathname) ||
        pathname === "/v1/requests/receipt" || /^\/v1\/requests\/req_[a-z0-9]{26}(?:\/result)?$/.test(pathname)) return true;
  } else if (method === "POST" && ["/v1/chat/completions", "/v1/image"].includes(pathname)) {
    return true;
  }
  const workflow = /^\/v1\/projects\/(proj_[a-z0-9]{26})\/workflow-endpoints\/wf_[a-z0-9]{26}\/runs(\/wfr_[a-z0-9]{26})?$/.exec(pathname);
  return workflow && (workflow[2] ? method === "GET" : method === "POST") &&
    scope.scopes.some((tenant) => tenant.project_id === workflow[1]);
}

function authorized(request, header, token) {
  const given = request.headers.get(header) ?? "";
  return /^[a-zA-Z0-9_-]{43}$/.test(token ?? "") && /^[a-zA-Z0-9_-]{43}$/.test(given) &&
    crypto.subtle.timingSafeEqual(encoder.encode(token), encoder.encode(given));
}

function journalPage(request, env, scope, url, index) {
  if (request.method !== "GET" || env.TOKENCRAFT_SCALE_AUDIT_TOKEN === env.TOKENCRAFT_SCALE_INGRESS_TOKEN ||
      !authorized(request, auditHeader, env.TOKENCRAFT_SCALE_AUDIT_TOKEN)) return deny(env);
  const after = url.searchParams.get("after");
  if (url.searchParams.size > 1 || (url.searchParams.size !== 0 && !/^[a-z0-9_-]{1,80}$/.test(after ?? ""))) {
    return deny(env);
  }
  const tenant = scope.scopes[index];
  const name = `rehearsal:${tenant.account_id}:${tenant.project_id}`;
  return env.PROVIDER_JOB_STATE.getByName(name).rehearsalPage(after);
}

// Read only the four API replicas in this isolated cell. Never relay the
// native response, client headers, arbitrary paths or redirects to the caller.
function capacitySummary(data, api) {
  if (data.role !== "api" || data.ready !== true || !/^[a-f0-9]{32}$/.test(data.instance_id)) {
    throw new Error("Incomplete API probe");
  }
  const counter = (v) => {
    if (!Number.isSafeInteger(v) || v < 0) throw new Error("Invalid capacity counter");
    return v;
  };
  const only = (row, keys) => Object.fromEntries(keys.map(k => [k, counter(row[k])]));
  const summary = { api, instance: data.instance_id,
    ...only(data, ["admission_active", "admission_capacity", "admission_rejected_total",
      "database_pool_connections", "database_pool_idle", "sse_readers", "sse_capacity"]),
    rejections: only(data.admission_rejections_by_cause, ["process_permit", "account_permit",
      "shared_pool_permit", "waiter_limit", "database_wait", "transaction_start"]) };
  for (const name of ["queue", "begin", "permit"]) {
    summary[name] = only(data["admission_" + name + "_time"], ["samples", "micros"]);
  }
  // These aggregate gauges may decrease. Only rejection and timeout counts are monotonic.
  const lanes = ["credential_reads", "stream_reads", "scope_reads", "status_reads", "usage_reports"];
  summary.read_gauges = only(data, lanes.flatMap(k => [k + "_active", k + "_capacity"]));
  summary.read_failures = only(data, lanes.flatMap(k => [k + "_rejected_total", k + "_timed_out_total"]));
  summary.read_gauges.usage_reports_waiting = counter(data.usage_reports_waiting);
  Object.assign(summary.read_failures, only(data, ["usage_queue_full_total", "usage_queue_expired_total"]));
  const stages = ["samples", "checkout_us", "begin_us", "body_us", "commit_us"];
  summary.committed = Object.fromEntries(["text", "other", "workflow", "child"].flatMap(kind => {
    const values = only(data.committed_submissions[kind], stages);
    return stages.map(field => [kind + "_" + field, values[field]]);
  }));
  return summary;
}

const roleFields = {
  api: ["admission_active", "admission_capacity"],
  requests: ["provider_tasks", "provider_capacity"],
  workflows: ["workflow_tasks", "workflow_capacity", "admission_capacity"],
};

function activitySummary(data, lane, ordinal) {
  if (data.role !== (lane === "api" ? "api" : "worker") ||
      data.worker_lanes !== (lane === "api" ? null : lane) ||
      data.ready !== true || !/^[a-f0-9]{32}$/.test(data.instance_id) ||
      typeof data.instance_id !== "string") throw new Error("Unexpected process");
  const pick = (row, fields) => Object.fromEntries(fields.map(key => {
    const n = row[key];
    if (!Number.isSafeInteger(n) || n < 0) throw new Error("Invalid count");
    return [key, n];
  }));
  const activity = data.activity;
  const totals = pick(activity, ["writer_samples", "writer_failures", "checkout_us", "writer_query_us"]);
  if (!Array.isArray(activity.claims) || activity.claims.length !== 4) throw new Error("Incomplete claims");
  if (lane === "requests") {
    const permits = pick(activity, [
      "connector_permit_checkouts", "connector_permit_reused", "connector_permit_from_claim",
    ]);
    if (permits.connector_permit_from_claim > permits.connector_permit_reused ||
        permits.connector_permit_reused > permits.connector_permit_checkouts) throw new Error("Invalid permit checkouts");
    Object.assign(totals, permits);
    if (!Array.isArray(activity.submissions) || activity.submissions.length !== 2) {
      throw new Error("Missing submission timings");
    }
    for (const [i, kind] of ["chat", "connector"].entries()) {
      const values = pick(activity.submissions[i], [
        "samples", "checkout_us", "begin_us", "select_us", "finish_us",
        "initial_slots", "checkout_slots", "selection_slots", "jobs",
      ]);
      if (values.initial_slots > values.checkout_slots || values.checkout_slots > values.selection_slots ||
          values.jobs > values.selection_slots) throw new Error("Inconsistent claim slots");
      for (const [key, n] of Object.entries(values)) totals[kind + "_submit_" + key] = n;
    }
    for (const [i, kind] of ["poll", "chat", "connector", "lookup"].entries()) {
      const stats = pick(activity.claims[i], ["calls", "failures", "reserved", "claimed", "elapsed_us"]);
      for (const [key, n] of Object.entries(stats)) totals[kind + "_" + key] = n;
    }
  }
  const gauges = pick(data, ["database_pool_capacity", "database_pool_connections", "database_pool_idle", ...roleFields[lane]]);
  if (gauges.database_pool_capacity !== (lane === "api" ? 13 : lane === "requests" ? 22 : 10)) throw new Error("Wrong pool");
  if (lane === "api" && gauges.admission_capacity !== 9) throw new Error("Wrong API admission limit");
  if (lane === "workflows" && gauges.admission_capacity !== 6) throw new Error("Wrong child limit");
  return { lane, ordinal, instance: data.instance_id, gauges, totals };
}

async function measureApis(env, topology) {
  const headers = { "Cache-Control": "no-store" };
  try {
    const pool = gatewayReplicaPool(env);
    const { api, worker, workflow } = await pool.members;
    const names = topology ? [...api, ...worker, ...workflow] : api;
    const size = topology ? 12 : 4;
    if (names.length !== size || new Set(names).size !== size) throw new Error("Incomplete pool");
    const readings = await Promise.all(names.map(async (name, i) => {
      const internal = new Request(env.CONSOLE_ORIGIN + "/internal/capacity", {
        headers: { Authorization: "Bearer " + env.TOKENCRAFT_CAPACITY_TOKEN },
        redirect: "error", signal: AbortSignal.timeout(2_000),
      });
      const reply = await pool.stub(name).fetch(internal);
      if (reply.status !== 200 || reply.redirected) {
        await reply.body?.cancel();
        throw new Error("API probe unavailable");
      }
      const data = await reply.json();
      return topology ? activitySummary(data, ["api", "requests", "workflows"][Math.floor(i / 4)], i % 4 + 1)
        : capacitySummary(data, i + 1);
    }));
    if (new Set(readings.map(r => r.instance)).size !== size) throw new Error("Duplicate process");
    return Response.json({ readings }, { headers });
  } catch {
    return new Response(null, { status: 503, headers });
  }
}

function verifyTopology(env) {
  const config = cellReplicaConfig(env);
  if (config?.apis !== 4 || config.workers !== 4 || config.workflows !== 4) {
    throw new Error("Expected the isolated twelve-replica topology");
  }
}

export default {
  async scheduled(event, env) {
    activeCellProfile(env);
    verifyTopology(env);
    const response = await env.SELF.fetch(new Request(env.CONSOLE_ORIGIN + "/_tokencraft/cell-replicas", {
      headers: { [accessHeader]: env.TOKENCRAFT_SCALE_INGRESS_TOKEN }, redirect: "error",
    }));
    if (response.status !== 200 || response.redirected) {
      await response.body?.cancel();
      throw new Error("Private warmup failed");
    }
    const result = await response.json();
    if (result.apisReady !== 4 || result.workersReady !== 4 || result.workflowsReady !== 4) {
      throw new Error("Incomplete private warmup");
    }
  },

  async fetch(request, env, ctx) {
    const url = new URL(request.url);
    const audit = /^\/_tokencraft\/cell-journal\/tenant-([a-h])$/.exec(url.pathname);
    const metrics = url.pathname === "/_tokencraft/cell-metrics";
    const view = request.headers.get("X-TokenCraft-Cell-View");
    if (view !== null && (!metrics || view !== "topology")) return deny(env);
    if (metrics) {
      const secret = env.TOKENCRAFT_SCALE_METRICS_TOKEN;
      if (request.method !== "GET" || url.search || request.headers.has(accessHeader) ||
          request.headers.has(auditHeader) || request.headers.has("Authorization") ||
          [env.TOKENCRAFT_SCALE_AUDIT_TOKEN, env.TOKENCRAFT_SCALE_INGRESS_TOKEN].includes(secret) ||
          !authorized(request, metricsHeader, secret) || !/^[0-9a-f]{64}$/.test(env.TOKENCRAFT_CAPACITY_TOKEN ?? "") ||
          [env.SESSION_SECRET, env.TOKENCRAFT_DEMO_PAYLOAD_KEY].includes(env.TOKENCRAFT_CAPACITY_TOKEN)) {
        return deny(env);
      }
    } else if (request.headers.has(metricsHeader) ||
        (!audit && !authorized(request, accessHeader, env.TOKENCRAFT_SCALE_INGRESS_TOKEN))) return deny(env);
    let scope;
    try {
      scope = activeCellProfile(env);
      verifyTopology(env);
    } catch {
      return deny(env);
    }
    if (url.origin !== env.CONSOLE_ORIGIN) return deny(env);
    if (metrics) return measureApis(usGateways(env), view === "topology");
    if (audit) return journalPage(request, env, scope, url, audit[1].charCodeAt(0) - 97);
    if (url.search) return deny(env);
    if (url.pathname === "/_tokencraft/cell-replicas" && request.method === "GET") {
      const topology = await gatewayReplicaPool(usGateways(env))?.warm();
      return Response.json(topology, { headers: { "Cache-Control": "no-store" } });
    }
    if (!allowedRoute(request.method, url.pathname, scope)) return deny(env);
    const headers = new Headers(request.headers);
    headers.delete(accessHeader);
    headers.delete(auditHeader);
    return base.fetch(new Request(request, { headers }), usGateways(env), ctx);
  },
};
