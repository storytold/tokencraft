import assert from "node:assert/strict";
import { setImmediate as turn } from "node:timers/promises";
import { test } from "node:test";
import { gatewayReplicaPool, replicaProbePath } from "./gateway-replicas.mjs";

async function fixture() {
  const gates = Array.from({ length: 4 }, () => Promise.withResolvers());
  const calls = [];
  let probes = 0;
  const env = {
    TOKENCRAFT_CELL_API_REPLICAS: "4",
    TOKENCRAFT_CELL_WORKER_REPLICAS: "4",
    TOKENCRAFT_CELL_WORKFLOW_REPLICAS: "4",
    TOKENCRAFT_CELL_CONNECTION_BUDGET: "424",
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
      getByName(name, options) {
        assert.deepEqual(options, { locationHint: "enam" });
        const index = Number(name.at(-1)) - 1;
        return {
          async fetch(request) {
            if (new URL(request.url).pathname === replicaProbePath) {
              probes++;
              return new Response(null, { status: await gates[index].promise });
            }
            calls.push(index);
            return new Response(null, { status: 202 });
          },
        };
      },
    },
  };
  const pool = gatewayReplicaPool(env);
  await pool.members;
  const send = () => pool.forward(new Request(env.CONSOLE_ORIGIN + "/v1/image", { method: "POST" }));
  return { gates, calls, send, probes: () => probes };
}

test("a cold burst shares one readiness sample and uses every ready API", async (t) => {
  const { gates, calls, send, probes } = await fixture();
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const burst = Array.from({ length: 8 }, send);
  gates[0].resolve(200);
  await turn();
  assert.equal(probes(), 4);
  t.mock.timers.tick(12);
  await turn();
  assert.deepEqual(calls, []);
  for (const gate of gates.slice(1)) gate.resolve(200);
  await Promise.all(burst);
  assert.deepEqual(calls.toSorted(), [0, 0, 1, 1, 2, 2, 3, 3]);
  assert.equal(probes(), 4);
});

test("slow and failed probes cannot reset the shared deadline or receive traffic", async (t) => {
  const { gates, calls, send, probes } = await fixture();
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const first = send();
  gates[0].resolve(503);
  gates[1].resolve(200);
  await turn();
  t.mock.timers.tick(23);
  const second = send();
  await turn();
  assert.deepEqual(calls, []);
  t.mock.timers.tick(1);
  await Promise.all([first, second]);
  assert.deepEqual(calls, [1, 1]);
  assert.equal(probes(), 4);
  gates[2].resolve(503);
  gates[3].resolve(503);
  await turn();
});

test("an all-negative sample never forwards a submission", async () => {
  const { gates, calls, send } = await fixture();
  for (const gate of gates) gate.resolve(503);
  assert.equal(await send(), undefined);
  assert.deepEqual(calls, []);
});
