import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { test } from "node:test";
import vm from "node:vm";
import * as runtime from "./gateway-runtime.mjs";
import { gatewayRoutes } from "./production-routes.mjs";

async function workerFixture() {
  let now = 0;
  const events = [];
  const context = vm.createContext({
    Request, Response, Headers, URL, AbortSignal, Date: { now: () => now },
    console: { info: (event) => events.push(event), error: (event) => events.push(event) },
    scheduler: { wait(delay) { now += delay; } },
  });
  const code = await readFile(new URL("./production-worker.mjs", import.meta.url), "utf8");
  const module = new vm.SourceTextModule(code, { context });
  class DurableObject {
    constructor(ctx, env) { this.ctx = ctx; this.env = env; }
  }
  const imports = {
    "cloudflare:workers": { DurableObject },
    "./gateway-runtime.mjs": runtime,
    "./production-routes.mjs": { gatewayRoutes },
    "./provider-job-state.mjs": { ProviderJobState: {}, ProviderStateOutbound: {} },
  };
  await module.link((name) => new vm.SyntheticModule(Object.keys(imports[name]), function () {
    for (const [key, value] of Object.entries(imports[name])) this.setExport(key, value);
  }, { context }));
  await module.evaluate();

  const calls = [];
  const env = {
    CONSOLE_ORIGIN: "https://console.example.test",
    SOURCE_REVISION: "a".repeat(40),
    TOKENCRAFT_GATEWAY_IMAGE: "fixture-image",
    TOKENCRAFT_ARTCRAFT_INFERENCE: "true",
    TOKENCRAFT_PROVIDER_CREDENTIAL_KEY: "fixture-credential-key",
    TOKENCRAFT_DEMO_PAYLOAD_KEY: "fixture-payload-key",
    DATABASE_URL: "postgres://database.example.test/tokencraft",
    SESSION_SECRET: "fixture-session-secret",
    GATEWAY: { getByName: () => gateway },
  };
  const container = {
    running: false,
    images: { gateway: env.TOKENCRAFT_GATEWAY_IMAGE },
    start({ image, env: processEnv }) {
      assert.equal(image, this.images.gateway);
      assert.equal(this.running, false);
      this.running = true;
      this.capacityToken = processEnv.TOKENCRAFT_CAPACITY_TOKEN;
      calls.push("start");
    },
    async interceptOutboundHttp(host) { calls.push(host); },
    async setInactivityTimeout(delay) { calls.push(delay); },
    getTcpPort(port) {
      assert.equal(port, runtime.gatewayPort);
      return { fetch: async (input) => {
        const request = new Request(input);
        calls.push(`${request.method} ${new URL(request.url).pathname}`);
        return this.respond(request);
      } };
    },
    respond(request) {
      const headers = { "TokenCraft-Source-Revision": env.SOURCE_REVISION };
      if (new URL(request.url).pathname === "/internal/capacity") {
        assert.match(this.capacityToken, /^[a-f\d]{64}$/);
        assert.equal(request.headers.get("Authorization"), `Bearer ${this.capacityToken}`);
        return Response.json({ role: "combined", ready: true, checks: { ready: true, database: "ready", migrations: "ready",
          worker: "ready", provider_worker: "ready", artifact_storage: "ready" } }, { headers });
      }
      return Response.json({ ready: true }, { headers });
    },
  };
  const gateway = new module.namespace.Gateway({ container, exports: { ProviderStateOutbound: {} } }, env);
  return { calls, container, worker: module.namespace.default, env, events, advance: (delay) => { now += delay; } };
}

test("scheduled checks start and keep a provider gateway warm without public traffic", async () => {
  const { calls, worker, env, events } = await workerFixture();
  await worker.scheduled({}, env);
  await worker.scheduled({}, env);
  assert.deepEqual(calls, [runtime.journalHost, "start", 90_000, "GET /ready", "GET /internal/capacity", "GET /internal/capacity"]);
  assert.deepEqual(events.map(({ event, outcome, release }) => [event, outcome, release]), [
    ["tokencraft_gateway_check", "ready", env.SOURCE_REVISION],
    ["tokencraft_gateway_check", "ready", env.SOURCE_REVISION],
  ]);
});

test("scheduled checks report a mismatched release even when the upstream returns HTTP 200", async () => {
  const { container, worker, env, events } = await workerFixture();
  await worker.scheduled({}, env);
  assert.equal(events[0].http_status, 200);
  assert.ok(events[0].elapsed_ms >= 0);

  container.respond = () => Response.json({ ready: true }, { headers: { "TokenCraft-Source-Revision": "b".repeat(40) } });
  await assert.rejects(worker.scheduled({}, env), /gateway is unavailable/);
  assert.equal(events.at(-1).outcome, "failed");
  assert.equal(events.at(-1).http_status, 503);
  assert.equal(events.find(({ event }) => event === "tokencraft_gateway_revision_mismatch").http_status, 200);
  assert.ok(events.at(-1).elapsed_ms >= 0);
});

test("scheduled checks report a shared storage outage behind a ready public gateway", async () => {
  const { container, worker, env, events } = await workerFixture();
  container.respond = (request) => {
    const pathname = new URL(request.url).pathname;
    const headers = { "TokenCraft-Source-Revision": env.SOURCE_REVISION };
    if (pathname === "/ready") return Response.json({ ready: true }, { headers });
    assert.equal(pathname, "/internal/capacity");
    return Response.json({ role: "combined", ready: true, checks: { ready: false,
      database: "ready", migrations: "ready", worker: "ready", provider_worker: "ready", artifact_storage: "unavailable" },
    }, { headers });
  };
  await assert.rejects(worker.scheduled({}, env), /gateway dependencies are unavailable/);
  assert.equal(events.at(-1).outcome, "failed");
  assert.equal(events.at(-1).http_status, 200);
  assert.deepEqual(Array.from(events.at(-1).failed_checks), ["artifact_storage"]);
  assert.ok(!JSON.stringify(events).includes(container.capacityToken));
});

test("the internal capacity probe stays outside the public gateway routes", async () => {
  const { calls, container, worker, env } = await workerFixture();
  await worker.scheduled({}, env);
  calls.length = 0;
  env.ASSETS = { fetch: () => new Response("static", { status: 404 }) };
  const response = await worker.fetch(new Request(`${env.CONSOLE_ORIGIN}/internal/capacity`, {
    headers: { Authorization: `Bearer ${container.capacityToken}` },
  }), env);
  assert.equal(response.status, 404);
  assert.deepEqual(calls, []);
});

test("scheduled checks reject missing provider tracking and malformed capacity", async () => {
  const { container, worker, env, events } = await workerFixture();
  await worker.scheduled({}, env);
  const respond = (data) => Response.json(data, { headers: { "TokenCraft-Source-Revision": env.SOURCE_REVISION } });
  container.respond = () => respond({ role: "combined", ready: true, checks: { ready: true,
    database: "ready", migrations: "ready", worker: "ready", provider_worker: "not_configured", artifact_storage: "ready" },
  });
  await assert.rejects(worker.scheduled({}, env), /gateway dependencies are unavailable/);
  assert.deepEqual(Array.from(events.at(-1).failed_checks), ["provider_worker"]);
  container.respond = () => respond({ ready: true });
  await assert.rejects(worker.scheduled({}, env), /capacity response is invalid/);
  assert.equal(events.at(-1).outcome, "failed");
});

test("staged Stripe without inference can pass the private scheduled probe", async () => {
  const { calls, container, worker, env, events } = await workerFixture();
  env.TOKENCRAFT_ARTCRAFT_INFERENCE = undefined;
  env.TOKENCRAFT_STRIPE_CHECKOUT = "paused";
  for (const key of runtime.stripeCheckoutSecrets) env[key] = `fixture-${key}`;
  const healthy = container.respond;
  container.respond = async (request) => {
    const response = healthy.call(container, request);
    const data = await response.json();
    if (data.checks) data.checks.provider_worker = "not_configured";
    return Response.json(data, { headers: response.headers });
  };
  await worker.scheduled({}, env);
  assert.deepEqual(calls, ["start", 90_000, "GET /ready", "GET /internal/capacity"]);
  assert.equal(events.at(-1).outcome, "ready");
});

test("cold startup stops probing a wrong revision and keeps submissions out until it rechecks", async () => {
  const { advance, calls, container, worker, env } = await workerFixture();
  const healthy = container.respond;
  container.respond = () => Response.json({ ready: true }, { headers: { "TokenCraft-Source-Revision": "b".repeat(40) } });
  const submit = () => worker.fetch(new Request(`${env.CONSOLE_ORIGIN}/v1/requests`, {
    method: "POST", body: "{}", headers: { "Idempotency-Key": "fixture-submission" },
  }), env);
  const responses = await Promise.all([submit(), submit()]);
  for (const response of responses) {
    assert.equal(response.status, 503);
    assert.equal(response.headers.get("Retry-After"), "5");
  }
  assert.deepEqual(calls, [runtime.journalHost, "start", 90_000, "GET /ready"]);

  container.respond = healthy;
  assert.equal((await submit()).status, 503);
  assert.equal(calls.length, 4);
  advance(5_000);
  assert.equal((await submit()).status, 200);
  assert.deepEqual(calls, [runtime.journalHost, "start", 90_000, "GET /ready",
    runtime.journalHost, 90_000, "GET /ready", "POST /v1/requests"]);
});

test("a warm gateway drops an unexpected response body without replaying the request", async () => {
  const { advance, calls, container, worker, env } = await workerFixture();
  await worker.scheduled({}, env);
  const healthy = container.respond;
  let cancelled = false;
  container.respond = () => new Response(new ReadableStream({
    cancel() {
      cancelled = true;
      return new Promise(() => {});
    },
  }), { headers: { "TokenCraft-Source-Revision": "b".repeat(40) } });
  calls.length = 0;
  const response = await worker.fetch(new Request(`${env.CONSOLE_ORIGIN}/v1/requests`, {
    method: "POST", body: "{}", headers: { "Idempotency-Key": "fixture-submission" },
  }), env);
  assert.equal(response.status, 503);
  assert.equal(response.headers.get("Cache-Control"), "private, no-store");
  assert.equal(cancelled, true);
  assert.deepEqual(calls, ["POST /v1/requests"]);

  container.respond = healthy;
  advance(5_000);
  await worker.scheduled({}, env);
  assert.deepEqual(calls, ["POST /v1/requests", runtime.journalHost, 90_000, "GET /ready", "GET /internal/capacity"]);
});

test("a matching revision preserves streaming and the gateway's retry response", async () => {
  const { calls, container, worker, env } = await workerFixture();
  await worker.scheduled({}, env);
  const headers = { "TokenCraft-Source-Revision": env.SOURCE_REVISION, "Cache-Control": "private, no-store" };
  let stream;
  container.respond = () => new Response(new ReadableStream({ start(controller) { stream = controller; } }), {
    headers: { ...headers, "Content-Type": "text/event-stream" },
  });
  const response = await worker.fetch(new Request(`${env.CONSOLE_ORIGIN}/v1/chat/completions`, {
    method: "POST", body: '{"stream":true}',
  }), env);
  assert.equal(response.headers.get("Content-Type"), "text/event-stream");
  const reader = response.body.getReader();
  const chunk = new TextEncoder().encode("data: first\n\n");
  stream.enqueue(chunk);
  assert.deepEqual(await reader.read(), { value: chunk, done: false });
  stream.close();
  assert.equal((await reader.read()).done, true);

  const failure = { error: { code: "fixture_unavailable" } };
  container.respond = () => Response.json(failure, { status: 503, headers: { ...headers, "Retry-After": "9" } });
  calls.length = 0;
  const unavailable = await worker.fetch(new Request(`${env.CONSOLE_ORIGIN}/v1/models`), env);
  assert.equal(unavailable.status, 503);
  assert.equal(unavailable.headers.get("Retry-After"), "9");
  assert.deepEqual(await unavailable.json(), failure);
  assert.deepEqual(calls, ["GET /v1/models"]);
});

test("a container that exits during startup fails promptly and the next scheduled check starts it", async () => {
  const { calls, container, worker, env, events } = await workerFixture();
  const healthy = container.respond;
  container.respond = () => {
    container.running = false;
    throw new Error("fixture process exited");
  };
  await assert.rejects(worker.scheduled({}, env), /gateway is unavailable/);
  assert.deepEqual(calls, [runtime.journalHost, "start", 90_000, "GET /ready"]);
  container.respond = healthy;
  calls.length = 0;
  await worker.scheduled({}, env);
  assert.deepEqual(calls, [runtime.journalHost, "start", 90_000, "GET /ready", "GET /internal/capacity"]);
  assert.deepEqual(events.filter(({ event }) => event === "tokencraft_gateway_check").map(({ outcome }) => outcome),
    ["failed", "ready"]);
});

test("a proxy disconnect rechecks readiness on the next invocation without replaying a submission", async () => {
  const { calls, container, worker, env } = await workerFixture();
  await worker.scheduled({}, env);
  const healthy = container.respond;
  container.respond = (request) => {
    if (request.method === "POST") throw new Error("fixture connection lost after send");
    return healthy.call(container, request);
  };
  calls.length = 0;
  const response = await worker.fetch(new Request(`${env.CONSOLE_ORIGIN}/v1/requests`, {
    method: "POST", body: "{}", headers: { "Idempotency-Key": "fixture-submission" },
  }), env);
  assert.equal(response.status, 503);
  assert.equal(response.headers.get("Retry-After"), "5");
  assert.deepEqual(calls, ["POST /v1/requests"]);
  await worker.scheduled({}, env);
  assert.deepEqual(calls, ["POST /v1/requests", runtime.journalHost, 90_000, "GET /ready", "GET /internal/capacity"]);
});
