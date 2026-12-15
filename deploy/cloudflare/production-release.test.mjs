import assert from "node:assert/strict";
import { test } from "node:test";
import { isGatewayImageReference, releasePlan, verifiedGatewayImage } from "./production-release.mjs";

const account = "1".repeat(32);
const revision = "2".repeat(40);
const prefix = `registry.cloudflare.com/${account}/tokencraft-gateway@sha256:`;
const image = prefix + "3".repeat(64);

test("requires an exact digest reference from the designated registry repository", () => {
  assert.equal(isGatewayImageReference(image, account), true);
  for (const value of [image + "\n", image.slice(0, -1) + "\n", image + "/extra", prefix + "sha256:" + "3".repeat(64),
    image.replace("tokencraft-gateway", "other-gateway"), image.replace(account, "4".repeat(32)), null]) {
    assert.equal(isGatewayImageReference(value, account), false);
  }
});

test("binds manual and automatic gateway releases to the verified manifest's image and revision", () => {
  const manifest = { image, source_revision: revision };
  assert.equal(verifiedGatewayImage(manifest, account, revision), image);
  assert.equal(verifiedGatewayImage(manifest, account, revision, image), image);
  assert.throws(() => verifiedGatewayImage(manifest, account, revision, prefix + "4".repeat(64)), /digest differs/);
  assert.throws(() => verifiedGatewayImage(manifest, account, "4".repeat(40)), /for this source revision/);
  assert.throws(() => verifiedGatewayImage({ ...manifest, image: image + "x" }, account, revision), /verified gateway image/);
});

test("reuses the active gateway for console, documentation, and operator tooling", () => {
  assert.equal(releasePlan([]), "reuse");
  assert.equal(releasePlan([
    "frontend/src/App.tsx", "docs/deployment.md", ".github/workflows/cloudflare-production.yml",
    ".github/scripts/check-cloudflare-release-gates.sh", "scripts/test_cloudflare_release_gates.py",
    ".github/workflows/release-cutover.yml",
    "deploy/cloudflare/production-config.test.mjs",
    "deploy/cloudflare/production-worker.mjs", "deploy/cloudflare/production-worker.test.mjs",
    "deploy/cloudflare/production-profile.mjs", "deploy/cloudflare/production-profile.test.mjs",
    "deploy/monitoring/install.sql", "deploy/monitoring/monitor.py", "deploy/monitoring/web/console.js",
  ]), "reuse");
});

test("uses the tested gateway when its code or API contract changes", () => {
  assert.equal(releasePlan(["frontend/src/App.tsx", "crates/bin/api-gateway/src/auth/mod.rs"]), "gateway");
  assert.equal(releasePlan(["contracts/openapi.json"]), "gateway");
});

test("leaves migrations and runtime grant changes for the manual rollout", () => {
  assert.equal(releasePlan(["crates/db/migrations/0152_example.sql", "crates/bin/api-gateway/src/auth/mod.rs"]), "database");
  assert.equal(releasePlan(["deploy/postgres/grant-runtime.sql"]), "database");
});
