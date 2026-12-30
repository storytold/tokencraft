import assert from "node:assert/strict";
import test from "node:test";
import { ohioWriterPlacement } from "./.private-scale/placement.mjs";
import { gatewayReplicaPool, replicaProbePath } from "./gateway-replicas.mjs";

test("placement accepts only the direct Ohio writer DNS name", () => {
  for (const suffix of ["psdb.cloud", "db.planetscale.com"]) {
    const host = "aws-us-east-2-sample." + suffix;
    assert.deepEqual(ohioWriterPlacement(host), { host: host + ":5432" });
    for (const bad of [host + ".example", host + ":443", host + ":5432", host.replace("sample.", "sample."+ "a".repeat(64) + "."), host + "/path", "user@" + host,
                       "https://" + host, host.replace("east-2", "east-1"), undefined, host + "\n"]) {
      assert.throws(() => ohioWriterPlacement(bad), /Ohio/);
    }
  }
});

function setup() {
  const log = [];
  const env = {
    TOKENCRAFT_CELL_API_REPLICAS: "4", TOKENCRAFT_CELL_WORKER_REPLICAS: "4",
    TOKENCRAFT_CELL_WORKFLOW_REPLICAS: "4", TOKENCRAFT_CELL_CONNECTION_BUDGET: "428",
    TOKENCRAFT_API_DATABASE_CONNECTIONS: "13", TOKENCRAFT_WORKER_DATABASE_CONNECTIONS: "22",
    TOKENCRAFT_WORKFLOW_DATABASE_CONNECTIONS: "10",
    CONSOLE_ORIGIN: "https://cell.example.test", DATABASE_URL: "postgres://fixture@db.example.test/test",
    SESSION_SECRET: "fixture-session", TOKENCRAFT_DEMO_PAYLOAD_KEY: "fixture-payload",
    TOKENCRAFT_CRAFT_IDENTITY_VPC_SERVICE_ID: "00000000-0000-4000-8000-000000000001",
    TOKENCRAFT_CRAFT_IDENTITY_ORIGIN: "https://identity.example.test",
    TOKENCRAFT_CRAFT_IDENTITY_ISSUER: "https://id.example.test/realms/fixture",
    TOKENCRAFT_CRAFT_IDENTITY_SECRET: "s".repeat(43), TOKENCRAFT_CRAFT_IDENTITY_SERVICE: { fetch() {} },
    TOKENCRAFT_GATEWAY_IMAGE: "gateway-image-fixture", SOURCE_REVISION: "a".repeat(40),
    GATEWAY: { getByName(name, options) {
      assert.deepEqual(options, { locationHint: "enam" });
      return { async fetch(req) {
        if (new URL(req.url).pathname === replicaProbePath) return new Response(null, { status: 204 });
        log.push(name);
        return env.handle(name, req);
      } };
    } },
    handle: (name) => new Response(name),
  };
  const pool = gatewayReplicaPool(env);
  const send = (path = "/v1/usage", method = "GET") => pool.forward(new Request(env.CONSOLE_ORIGIN + path, {
    method, headers: { Authorization: "Bearer synthetic" },
  }), { waitUntil() {} });
  return { env, log, send };
}

test("usage affinity keeps authorization and each response independent", async () => {
  const { env, log, send } = setup();
  let calls = 0;
  env.handle = (_, req) => {
    assert.equal(req.headers.get("Authorization"), "Bearer synthetic");
    return new Response(String(++calls));
  };
  for (let i = 1; i <= 4; ++i) assert.equal(await (await send()).text(), String(i));
  assert.equal(new Set(log).size, 1);
  for (const [path, method] of [["/v1/usage?group=key", "GET"], ["/v1/image", "POST"]]) {
    for (let i = 0; i < 4; ++i) await send(path, method);
    assert.equal(new Set(log.slice(-4)).size, 4);
  }
});

test("matching reads spill over and avoid a temporarily busy peer", async () => {
  const { env, log, send } = setup();
  const done = [];
  await send();
  env.handle = () => new Promise(resolve => done.push(resolve));
  const calls = [send(), send(), send()];
  for (let attempt = 0; done.length < 3 && attempt < 1000; ++attempt) {
    await new Promise(resolve => setTimeout(resolve, 1));
  }
  assert.equal(done.length, 3);
  assert.equal(log[0], log[1]);
  assert.equal(log[1], log[2]);
  assert.notEqual(log[2], log[3]);
  for (const release of done) release(new Response(null));
  await Promise.all(calls);
  env.handle = () => new Response(null, { status: 503 });
  assert.equal((await send()).status, 503);
  assert.equal(log.length, 5);
  assert.equal(log[4], log[0]);
  env.handle = () => new Response(null);
  await send();
  assert.notEqual(log[5], log[0]);
});
