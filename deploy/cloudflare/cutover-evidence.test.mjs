import assert from "node:assert/strict";
import { test } from "node:test";
import { checks } from "../../scripts/smoke_craft_auth.mjs";
import { verifyCutoverEvidence } from "./cutover-evidence.mjs";

const revision = "a".repeat(40);
const image = `registry.cloudflare.com/${"b".repeat(32)}/tokencraft-gateway@sha256:${"c".repeat(64)}`;
const origin = "https://tokencraft-console-staging.fixture.workers.dev";
const receipt = { source_revision: revision, image, staging_origin: origin, issuer: "https://auth-staging.example.test/realms/artcraft" };
const expected = { revision, image, origin };

test("the tested gateway and the complete authenticated fixture report qualify the cutover", () => {
  assert.doesNotThrow(() => verifyCutoverEvidence(receipt, { checks }, expected));
  assert.throws(() => verifyCutoverEvidence(receipt, { checks: checks.slice(1) }, expected), /verify Craft Auth sign-in/);
  assert.throws(() => verifyCutoverEvidence(receipt, { checks: [checks[1], ...checks.slice(1)] }, expected), /verify Craft Auth sign-in/);
});

test("a different image, source revision, or issuer cannot qualify the cutover", () => {
  for (const changed of [
    { ...receipt, image: image.replace(/c$/, "d") },
    { ...receipt, source_revision: "b".repeat(40) },
    { ...receipt, issuer: "https://auth.craft.ing/realms/artcraft" },
    { ...receipt, issuer: origin + "/realms/artcraft" },
  ]) {
    assert.throws(() => verifyCutoverEvidence(changed, { checks }, expected), /match the gateway image/);
  }
});
