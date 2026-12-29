import assert from "node:assert/strict";
import { test } from "node:test";
import { releasePlan } from "./production-release.mjs";

test("reuses the active gateway for console, documentation, and release tooling", () => {
  assert.equal(releasePlan([]), "reuse");
  assert.equal(releasePlan([
    "frontend/src/App.tsx", "docs/deployment.md", ".github/workflows/cloudflare-production.yml",
    ".github/workflows/release-cutover.yml", ".github/workflows/cloudflare-auth-staging.yml",
    "deploy/cloudflare/production-config.mjs", "deploy/cloudflare/production-config.test.mjs",
    "deploy/cloudflare/production-profile.mjs", "deploy/cloudflare/production-profile.test.mjs",
    "scripts/soak_live_rehearsal.py", "scripts/test_soak_live_rehearsal.py",
  ]), "reuse");
});

test("uses the tested gateway when its code or API contract changes", () => {
  assert.equal(releasePlan(["frontend/src/App.tsx", "crates/bin/api-gateway/src/auth/mod.rs"]), "gateway");
  assert.equal(releasePlan([
    "deploy/cloudflare/production-config.mjs", "crates/bin/api-gateway/src/gateway_demo/providers/mod.rs",
  ]), "gateway");
  assert.equal(releasePlan(["contracts/openapi.json"]), "gateway");
});

test("leaves migrations and runtime grant changes for the manual rollout", () => {
  assert.equal(releasePlan(["crates/db/migrations/0152_example.sql", "crates/bin/api-gateway/src/auth/mod.rs"]), "database");
  assert.equal(releasePlan(["deploy/postgres/grant-runtime.sql"]), "database");
});
