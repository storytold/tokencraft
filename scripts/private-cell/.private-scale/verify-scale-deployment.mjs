import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { promisify } from "node:util";
import { timingSafeEqual } from "node:crypto";
import { mkdtemp, readFile, rm, stat, writeFile } from "node:fs/promises";
import { registerHooks } from "node:module";
import path from "node:path";
import { pathToFileURL } from "node:url";
import { test } from "node:test";
import { assembleScaleCell, assembleScaleImage } from "./assemble-scale-cell.mjs";

const [workspace, wrangler] = process.argv.slice(2);
const revision = "2".repeat(40);
const account = "d".repeat(32);
const token = "v".repeat(43);
const profile = {
  version: 1,
  branch: "tc-capacity-fixture",
  branch_id: "testbranch1234",
  scopes: Array.from("abcdefgh", (letter, index) => ({
    account_id: "acct_" + letter.repeat(26),
    project_id: "proj_" + String(index + 1).repeat(26),
    expires_at: new Date(Date.now() + 120_000).toISOString(),
  })),
};
const budget = {
  branch: profile.branch, branch_id: profile.branch_id, usable_for_replica_fleets: 428,
  two_fleet_configuration: {
    accepted: true,
    configured: { apis: 4, workers: 4, workflows: 4, workerPool: 22, workflowPool: 10, writerBudget: 428 },
  },
};
const build = {
  workspace, account, subdomain: "fixture", writer: "aws-us-east-2-fixture.psdb.cloud", revision, budget, rawProfile: JSON.stringify(profile),
  image: `registry.cloudflare.com/${account}/fixture@sha256:${"5".repeat(64)}`,
};

test("the private deployment connects the exact 12 replicas and gates ingress", async () => {
  const scratch = await mkdtemp(path.join(process.cwd(), "package-test."));
  try {
    const imageContext = path.join(scratch, "context");
    await assembleScaleImage(imageContext);
    assert.match(await readFile(path.join(imageContext, "Dockerfile"), "utf8"), /FROM \$\{GATEWAY_BASE\}/);
    assert.match(await readFile(path.join(imageContext, "Dockerfile"), "utf8"), /COPY --chmod=0444/);
    const output = path.join(scratch, "cell");
    const underfunded = structuredClone(budget);
    underfunded.usable_for_replica_fleets = 423;
    underfunded.two_fleet_configuration.configured.writerBudget = 423;
    await assert.rejects(() => assembleScaleCell({ ...build, output, budget: underfunded }),
      /two-fleet preflight/);
    await assert.rejects(() => assembleScaleCell({ ...build, output,
      budget: { ...budget, branch_id: "unrelatedbranch" },
    }), /two-fleet preflight/);
    await assert.rejects(() => assembleScaleCell({ ...build, output, image: "private:latest" }),
      /private image digest/);
    const config = await assembleScaleCell({ ...build, output });
    assert.equal(config.name, profile.branch);
    assert.equal(config.vars.TOKENCRAFT_CELL_WORKFLOW_REPLICAS, "4");
    assert.equal(config.vpc_services, undefined);
    assert.deepEqual(config.placement, { host: "aws-us-east-2-fixture.psdb.cloud:5432" });
    assert.deepEqual(config.services, [{ binding: "SELF", service: config.name }]);
    assert.equal(config.routes, undefined);
    assert.equal(config.preview_urls, false);
    assert.equal(config.vars.DATABASE_URL, undefined);
    assert.equal(config.vars.TOKENCRAFT_SCALE_INGRESS_TOKEN, undefined);
    assert.equal((await stat(output)).mode & 0o777, 0o700);
    assert.equal(await readFile(path.join(output, "edge", "production-worker.mjs"), "utf8"),
      await readFile(path.join(workspace, "deploy", "cloudflare", "production-worker.mjs"), "utf8"));

    const mockRuntime = `
      export class DurableObject { constructor(ctx, env) { this.ctx = ctx; this.env = env; } }
      export class WorkerEntrypoint { constructor(ctx, env) { this.ctx = ctx; this.env = env; } }
    `;
    const hook = registerHooks({ resolve(specifier, context, next) {
      if (specifier === "cloudflare:workers") {
        return { url: `data:text/javascript,${encodeURIComponent(mockRuntime)}`, shortCircuit: true };
      }
      return next(specifier, context);
    } });
    const { Gateway, ProviderStateOutbound, default: worker } = await import(
      pathToFileURL(path.join(output, "edge", "scale-worker.mjs"))).finally(() => hook.deregister());
    Object.defineProperty(crypto.subtle, "timingSafeEqual", { value: timingSafeEqual, configurable: true });
    const started = [];
    const requests = [];
    let probeCase = "normal";
    let probes = 0;
    const replicas = new Map();
    const jurisdictions = [];
    const interceptions = [];
    const env = {
      ...config.vars,
      DATABASE_URL: "postgresql://fixture.testbranch1234:synthetic@aws-us-east-2-example.psdb.cloud:5432/postgres?sslmode=verify-full",
      SESSION_SECRET: "a1".repeat(32),
      TOKENCRAFT_DEMO_PAYLOAD_KEY: "b2".repeat(32),
      TOKENCRAFT_SCALE_INGRESS_TOKEN: token,
      TOKENCRAFT_SCALE_AUDIT_TOKEN: "x".repeat(43),
      TOKENCRAFT_SCALE_METRICS_TOKEN: "q".repeat(43),
      TOKENCRAFT_CAPACITY_TOKEN: "c3".repeat(32),
      PROVIDER_JOB_STATE: { getByName(name) {
        assert.equal(name, `rehearsal:${profile.scopes[0].account_id}:${profile.scopes[0].project_id}`);
        return { rehearsalPage(after) {
          assert.equal(after, "event-1");
          return Response.json({ rows: [{ kind: "start" }], next: null });
        } };
      } },
      FAL_KEY: "ignored-fixture-setting",
      SELF: { async fetch(request) {
        assert.equal(request.url, env.CONSOLE_ORIGIN + "/_tokencraft/cell-replicas");
        assert.equal(request.redirect, "error");
        assert.equal(request.method, "GET");
        assert.deepEqual([...request.headers], [["x-tokencraft-cell-access", token]]);
        return worker.fetch(request, env);
      } },
      GATEWAY: { jurisdiction(region) {
        assert.equal(region, "us");
        jurisdictions.push(region);
        return { getByName: getReplica };
      } },
    };
    function getReplica(name, options) {
        assert.deepEqual(options, { locationHint: "enam" });
        if (!replicas.has(name)) {
          const container = {
            images: { gateway: config.vars.TOKENCRAFT_GATEWAY_IMAGE },
            running: false,
            async interceptOutboundHttp(host, fetcher) {
              interceptions.push([name, host]);
              assert(fetcher instanceof ProviderStateOutbound);
            },
            start(options) {
              this.running = true;
              started.push([name, options]);
            },
            async setInactivityTimeout(timeout) { assert.equal(timeout, 120_000); },
            getTcpPort(port) {
              assert.equal(port, 4000);
              return { async fetch(request) {
                if (typeof request === "string") {
                  return new Response(null, { headers: { "TokenCraft-Source-Revision": revision } });
                }
                if (new URL(request.url).pathname === "/internal/capacity") {
                  probes++;
                  const api = Number(name.slice(-1));
                  const lane = name.split("-").at(-2);
                  assert.deepEqual([...request.headers], [["authorization", "Bearer " + env.TOKENCRAFT_CAPACITY_TOKEN]]);
                  assert.equal(request.method, "GET");
                  assert.equal(request.redirect, "error");
                  const activity = { connector_permit_checkouts: 23, connector_permit_reused: 7,
                    connector_permit_from_claim: 2, writer_samples: 2, writer_failures: 0, checkout_us: 5,
                    submissions: probeCase === "missingSubmit" ? [] : [0, 1].map(i => ({
                      samples: 3, checkout_us: 5300, begin_us: 9200, select_us: 12000 + i,
                      finish_us: probeCase === "badTiming" ? true : 6000, initial_slots: 4,
                      checkout_slots: 5, selection_slots: probeCase === "badSlots" ? 4 : 6,
                      jobs: 5, private: "omit-me",
                    })),
                    writer_query_us: 4600, claims: Array.from({ length: 4 }, () => ({
                      calls: 3, failures: 0, reserved: 7, claimed: probeCase === "badClaim" ? -1 : 5, elapsed_us: 300,
                    })) };
                  if (lane !== "api") {
                    const n = api + (lane === "requests" ? 4 : 8);
                    if (probeCase === "lostWorker") return new Response("private", { status: 503 });
                    return Response.json({
                      role: "worker", worker_lanes: probeCase === "badLane" ? "all" : lane, ready: true,
                      instance_id: probeCase === "alias" ? "1".repeat(32) : n.toString(16).repeat(32),
                      database_pool_connections: 8, database_pool_idle: 3,
                      database_pool_capacity: probeCase === "badPool" ? 9 : lane === "requests" ? 22 : 10,
                      provider_tasks: 2, provider_capacity: 12, workflow_tasks: 2, workflow_capacity: 12,
                      admission_capacity: probeCase === "staleLimit" ? 7 : 6,
                      local_bindings: ["omit-me"], activity,
                    });
                  }
                  if (api === 3 && probeCase === "error") return new Response("private", { status: 503 });
                  if (api === 3 && probeCase === "redirect") return Response.redirect(env.CONSOLE_ORIGIN);
                  const timer = { micros: 100, samples: 2, private: "omit-me" };
                  const causes = { account_permit: 0, database_wait: 1, process_permit: api,
                    shared_pool_permit: 0, transaction_start: 0, waiter_limit: 2, private: "omit-me" };
                  return Response.json({
                    instance_id: String(probeCase === "duplicate" ? 1 : api).repeat(32),
                    activity, worker_lanes: null, database_pool_capacity: 13,
                    ready: probeCase !== "unready", role: "api", database_pool_connections: 13,
                    database_pool_idle: 1, sse_readers: 14, sse_capacity: 128, local_bindings: ["omit-me"],
                    ...Object.fromEntries(["credential_reads", "stream_reads", "scope_reads",
                      "status_reads", "usage_reports"].flatMap(name => [
                      [name + "_active", 1], [name + "_capacity", 4],
                      [name + "_rejected_total", api], [name + "_timed_out_total", 0],
                      [name + "_private", "omit-me"]
                    ])),
                    credential_reads_active: probeCase === "badGauge" ? true : 1,
                    scope_reads_timed_out_total: probeCase === "badCounter" ? -1 : 0,
                    committed_submissions: Object.fromEntries(["text", "other", "workflow", "child"].map(kind =>
                      [kind, { samples: api, checkout_us: 10, begin_us: 20, body_us: 30,
                        commit_us: probeCase === "badCommit" ? true : 40, extra_private: "omit-me" }])),
                    usage_reports_waiting: 2, usage_queue_full_total: api, usage_queue_expired_total: 3,
                    admission_active: 2, admission_capacity: 9, admission_rejected_total: api + 3,
                    admission_rejections_by_cause: causes, admission_begin_time: timer,
                    admission_permit_time: timer, admission_queue_time: probeCase === "missing" ? null : timer,
                  });
                }
                requests.push([name, request, await request.text()]);
                return new Response("data: [DONE]\n\n", { headers: { "Content-Type": "text/event-stream" } });
              } };
            },
          };
          const ctx = { id: { name }, container, waitUntil(promise) { void promise; }, exports: { ProviderStateOutbound: new ProviderStateOutbound({}, env) } };
          replicas.set(name, new Gateway(ctx, env));
        }
        return replicas.get(name);
    }

    const makeRequest = (pathname, access, origin = env.CONSOLE_ORIGIN) => new Request(origin + pathname, {
      method: "POST", headers: {
        Authorization: "Bearer fixture-project-key",
        "Idempotency-Key": "rehearsal-fanout-example",
        ...(access && { "X-TokenCraft-Cell-Access": access }),
      },
      body: '{"stream":true}',
    });
    const route = "/v1/chat/completions";
    assert.match(config.vars.TC_FIXTURE_MARKER, /^[a-f0-9]{32}$/);
    for (const [path, method] of [["/_tokencraft/cell-replicas", "GET"], ["/ready", "GET"],
                                 ["/v1/image", "POST"], [route, "POST"], ["/internal/capacity", "GET"]]) {
      const denied = await worker.fetch(new Request(env.CONSOLE_ORIGIN + path, { method }), env);
      assert.equal(denied.status, 404);
      assert.equal(denied.headers.get("X-TC-Fixture"), config.vars.TC_FIXTURE_MARKER);
      assert.equal(denied.headers.get("Cache-Control"), "no-store");
      assert.equal(await denied.text(), "");
    }
    assert.equal((await worker.fetch(makeRequest(route, "w".repeat(43)), env)).status, 404);
    assert.equal((await worker.fetch(makeRequest(route, token, "https://tokencraft-console.fixture.workers.dev"), env)).status, 404);
    const foreign = "/v1/projects/proj_" + "x".repeat(26) + "/workflow-endpoints/wf_" + "y".repeat(26) + "/runs";
    assert.equal((await worker.fetch(makeRequest(foreign, token), env)).status, 404);
    assert.equal((await worker.fetch(makeRequest("/v1/admin", token), env)).status, 404);
    assert.equal(replicas.size, 0);
    assert.deepEqual(jurisdictions, []);
    // Reject a missing jurisdiction API. Never fall back to an unscoped ID.
    let fallback = false;
    await assert.rejects(worker.fetch(makeRequest(route, token), { ...env, GATEWAY: {
      getByName() { fallback = true; },
    } }), /jurisdiction/);
    assert.equal(fallback, false);
    const journal = env.CONSOLE_ORIGIN + "/_tokencraft/cell-journal/tenant-a?after=event-1";
    const auditKey = { "X-TokenCraft-Cell-Audit": env.TOKENCRAFT_SCALE_AUDIT_TOKEN };
    const loadKey = { "X-TokenCraft-Cell-Audit": token };
    assert.equal((await worker.fetch(new Request(journal, { headers: loadKey }), env)).status, 404);
    assert.equal((await worker.fetch(new Request(journal, { method: "DELETE", headers: auditKey }), env)).status, 404);
    assert.equal((await worker.fetch(new Request(journal + "&after=event-2", { headers: auditKey }), env)).status, 404);
    assert.deepEqual(await (await worker.fetch(new Request(journal, { headers: auditKey }), env)).json(),
      { rows: [{ kind: "start" }], next: null });
    assert.equal(replicas.size, 0);
    const metrics = env.CONSOLE_ORIGIN + "/_tokencraft/cell-metrics";
    const monitor = { "X-TokenCraft-Cell-Metrics": env.TOKENCRAFT_SCALE_METRICS_TOKEN };
    const query = async (headers = monitor, path = metrics, method = "GET", scope = env) =>
      worker.fetch(new Request(path, { method, headers }), scope);
    for (const headers of [{}, auditKey, { "X-TokenCraft-Cell-Access": token },
        { "X-TokenCraft-Cell-Metrics": token }, { ...monitor, ...auditKey }, { ...monitor, Authorization: "private" }]) {
      assert.equal((await query(headers)).status, 404);
    }
    for (const path of [metrics + "?tenant=a", metrics.replace("fixture.", "other."), journal,
        env.CONSOLE_ORIGIN + "/internal/capacity", env.CONSOLE_ORIGIN + "/ready"]) {
      assert.equal((await query(monitor, path)).status, 404);
    }
    assert.equal((await query(monitor, metrics, "POST")).status, 404);
    assert.equal((await query(monitor, metrics, "GET", { ...env, TOKENCRAFT_SCALE_AUDIT_TOKEN:
      env.TOKENCRAFT_SCALE_METRICS_TOKEN })).status, 404);
    assert.equal((await query({ "X-TokenCraft-Cell-Access": token },
      env.CONSOLE_ORIGIN + "/internal/capacity")).status, 404);
    assert.equal(replicas.size, 0);
    await assert.rejects(worker.scheduled({}, { ...env, SELF: {
      fetch: async () => Response.json({ apisReady: 4, workersReady: 3, workflowsReady: 4 }),
    } }), /Incomplete private warmup/);
    await worker.scheduled({}, env);
    assert.equal(started.length, 12);
    let totalSlots = 0;
    for (const [, { env: vars }] of started) {
      assert.equal(vars.TOKENCRAFT_SCALE_METRICS_TOKEN, undefined);
      assert.equal(vars.TOKENCRAFT_SCALE_AUDIT_TOKEN, undefined);
      assert.equal(vars.TOKENCRAFT_CAPACITY_TOKEN, env.TOKENCRAFT_CAPACITY_TOKEN);
      if (vars.TOKENCRAFT_PROCESS_ROLE === "api") {
        assert.equal(vars.TOKENCRAFT_API_DATABASE_CONNECTIONS, "13");
        totalSlots += 13 + 8;
      } else {
        assert.equal(vars.TOKENCRAFT_PROCESS_ROLE, "worker");
        const expected = { requests: "22", workflows: "10" }[vars.TOKENCRAFT_WORKER_LANES];
        assert(expected);
        assert.equal(vars.TOKENCRAFT_WORKER_DATABASE_CONNECTIONS, expected);
        totalSlots += Number(expected);
      }
    }
    assert.equal(totalSlots, 212);
    assert(totalSlots * 2 <= Number(config.vars.TOKENCRAFT_CELL_CONNECTION_BUDGET));
    const malformed = "/v1/requests/req_" + "a".repeat(26) + "/result/other";
    assert.equal((await worker.fetch(new Request(env.CONSOLE_ORIGIN + malformed,
      { headers: { "X-TokenCraft-Cell-Access": token } }), env)).status, 404);
    assert.equal(interceptions.length, 12);
    assert(interceptions.every(([, host]) => host === "tokencraft-provider-state.invalid"));
    assert.equal(started.filter(([, { env }]) => env.TOKENCRAFT_PROCESS_ROLE === "api").length, 4);
    for (const lane of ["requests", "workflows"]) {
      assert.equal(started.filter(([, { env }]) => env.TOKENCRAFT_WORKER_LANES === lane).length, 4);
    }
    for (const [, options] of started) {
      assert.deepEqual(options.entrypoint, ["/usr/local/bin/node", "/opt/tokencraft/scale-entrypoint.mjs"]);
      assert.equal(options.env.FOUNDATION_ENV, "production");
      assert.equal(options.env.FAL_KEY, undefined);
      assert.equal(options.env.TOKENCRAFT_SCALE_INGRESS_TOKEN, undefined);
      assert.equal(options.env.TOKENCRAFT_CRAFT_IDENTITY_SECRET, undefined);
    }
    const inventory = await worker.fetch(new Request(env.CONSOLE_ORIGIN + "/_tokencraft/cell-replicas", {
      headers: { "X-TokenCraft-Cell-Access": token },
    }), env);
    assert.deepEqual(await inventory.json(), { apisReady: 4, workersReady: 4, workflowsReady: 4 });
    for (let index = 0; index < 4; index++) {
      const response = await worker.fetch(makeRequest(route, token), env);
      assert.equal(response.status, 200);
      assert.match(response.headers.get("X-TC-Fixture-API"), /^[1-4]$/);
      assert.equal(await response.text(), "data: [DONE]\n\n");
    }
    assert.equal(requests.length, 4);
    assert.equal(new Set(requests.map(([name]) => name)).size, 4);
    for (const [name, request, body] of requests) {
      assert.match(name, /-api-[1-4]$/);
      assert.equal(request.headers.get("X-TokenCraft-Cell-Access"), null);
      assert.equal(request.headers.get("Authorization"), "Bearer fixture-project-key");
      assert.equal(request.headers.get("Idempotency-Key"), "rehearsal-fanout-example");
      assert.equal(body, '{"stream":true}');
    }
    const snapshot = await query({ ...monitor, "x-extra": "never-forward" });
    assert.equal(snapshot.status, 200);
    assert.equal(snapshot.headers.get("Cache-Control"), "no-store");
    const result = await snapshot.json();
    assert.equal(probes, 4);
    assert.deepEqual(result.readings.map(r => r.rejections.process_permit), [1, 2, 3, 4]);
    assert.deepEqual(result.readings[0].permit, { micros: 100, samples: 2 });
    assert.deepEqual(result.readings.map(r => r.read_failures.credential_reads_rejected_total), [1, 2, 3, 4]);
    assert.equal(result.readings[0].read_gauges.stream_reads_capacity, 4);
    assert.deepEqual(result.readings.map(r => r.committed.workflow_samples), [1, 2, 3, 4]);
    assert.equal(result.readings[0].committed.other_commit_us, 40);
    assert.equal(Object.keys(result.readings[0].committed).length, 20);
    assert.equal(Object.keys(result.readings[0].read_failures).length, 12);
    assert.equal(Object.keys(result.readings[0].read_gauges).length, 11);
    assert.equal(result.readings[0].read_gauges.usage_reports_waiting, 2);
    assert.deepEqual(result.readings.map(r => r.read_failures.usage_queue_full_total), [1, 2, 3, 4]);
    assert.equal(result.readings[0].read_failures.usage_queue_expired_total, 3);
    assert(Buffer.byteLength(JSON.stringify(result)) < 16384);
    assert(!JSON.stringify(result).includes("omit-me"));
    for (probeCase of ["missing", "unready", "error", "duplicate", "redirect", "badCounter", "badGauge", "badCommit"]) {
      const invalid = await query();
      assert.equal(invalid.status, 503);
      assert.equal(await invalid.text(), "");
    }
    const topo = { ...monitor, "X-TokenCraft-Cell-View": "topology" };
    assert.equal((await query({ ...monitor, "X-TokenCraft-Cell-View": "other" })).status, 404);
    assert.equal((await query({ ...loadKey, "X-TokenCraft-Cell-View": "topology" })).status, 404);
    assert.equal((await query(topo, env.CONSOLE_ORIGIN + "/internal/capacity")).status, 404);
    assert.ok(jurisdictions.length > 0);
    assert.deepEqual([...new Set(jurisdictions)], ["us"]);
    assert.equal(replicas.size, 12);
    const workerDO = [...replicas].find(([name]) => name.endsWith("-requests-1"))[1];
    const privatePath = env.CONSOLE_ORIGIN + "/internal/capacity";
    assert.equal((await workerDO.fetch(new Request(privatePath))).status, 404);
    probeCase = "normal";
    const observed = await query(topo);
    assert.equal(observed.status, 200);
    assert.equal(observed.headers.get("Cache-Control"), "no-store");
    const body = await observed.text();
    assert(Buffer.byteLength(body) < 16384 && !body.includes("omit-me"));
    const rows = JSON.parse(body).readings;
    assert.equal(rows.length, 12);
    assert.equal(new Set(rows.map(r => r.instance)).size, 12);
    assert.equal(rows[4].totals.chat_claimed, 5);
    assert.equal(rows[4].totals.chat_submit_select_us, 12000);
    assert.equal(rows[7].totals.connector_submit_select_us, 12001);
    assert.equal(rows[3].totals.chat_submit_samples, undefined);
    assert.equal(rows[4].totals.connector_permit_checkouts, 23);
    assert.equal(rows[4].totals.connector_permit_reused, 7);
    assert.equal(rows[4].totals.connector_permit_from_claim, 2);
    assert.equal(rows[8].totals.connector_permit_checkouts, undefined);
    assert.equal(rows[8].totals.connector_submit_samples, undefined);
    assert.equal(rows[8].gauges.workflow_tasks, 2);
    assert.equal(rows[8].gauges.admission_capacity, 6);
    for (probeCase of ["badLane", "lostWorker", "badClaim", "missingSubmit", "badTiming", "badSlots", "alias", "badPool", "staleLimit"]) {
      const invalid = await query(topo);
      assert.equal(invalid.status, 503);
      assert.equal(await invalid.text(), "");
    }
    let dryRunPassed = false;
    if (wrangler) {
      const { stdout } = await promisify(execFile)(process.execPath, [
        wrangler, "deploy", "--dry-run", "--config", path.join(output, "wrangler.json"),
        "--outdir", path.join(scratch, "bundle"),
      ], { cwd: output, env: { PATH: process.env.PATH, WRANGLER_SEND_METRICS: "false" }, timeout: 30_000 });
      assert.match(stdout, /dry-run/);
      dryRunPassed = true;
    }
    await writeFile("hosted-deployment-package-proof.json", JSON.stringify({
      scope: "Local Cloudflare Worker and Container API fixtures",
      image_context_generated: true,
      wrangler_dry_run: dryRunPassed,
      private_metrics: { distinct_access: true, default_api_only: true, allowlisted: true, complete_apis: 4,
        topology: 12, self_warm: true, placement: config.placement.host,
        invalid_samples_excluded: ["missing", "unready", "error", "duplicate", "redirect", "badCounter", "badGauge", "badCommit"] },
      production_worker_reused_byte_for_byte: true,
      replicas_started: { api: 4, requests: 4, workflows: 4 },
      authenticated_ready_inventory: { api: 4, requests: 4, workflows: 4 },
      public_job_routes_denied_without_cell_token: true,
      foreign_workflow_denied: true,
      separate_read_only_synthetic_journal_access: true,
      vendor_and_identity_bindings_excluded: true,
      forwarded_stream_matches: true,
      launched_cloud_resources: 0,
    }, null, 2) + "\n", { mode: 0o600 });
  } finally {
    delete crypto.subtle.timingSafeEqual;
    await rm(scratch, { recursive: true, force: true });
  }
});
