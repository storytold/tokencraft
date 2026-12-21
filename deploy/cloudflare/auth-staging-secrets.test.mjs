import assert from "node:assert/strict";
import { test } from "node:test";
import { stagingWorkerSecrets } from "./auth-staging-secrets.mjs";

const required = {
  DATABASE_URL: "postgresql://fixture:synthetic@writer.example.test/tokencraft?sslmode=verify-full",
  SESSION_SECRET: "ab20".repeat(16),
  TOKENCRAFT_DEMO_PAYLOAD_KEY: "12cd".repeat(16),
  TOKENCRAFT_CRAFT_IDENTITY_SECRET: Buffer.alloc(32, 7).toString("base64url"),
};

test("auth staging forwards only required gateway secrets and configured legacy provider pairs", () => {
  assert.deepEqual(stagingWorkerSecrets({
    ...required, FAL_KEY: "other-fixture", CLOUDFLARE_API_TOKEN: "deployment-fixture",
    GITHUB_CLIENT_ID: "staging-client", GITHUB_CLIENT_SECRET: "staging-secret",
    TOKENCRAFT_LEGACY_GOOGLE_CLIENT_ID: "", TOKENCRAFT_LEGACY_GOOGLE_CLIENT_SECRET: "",
  }), { ...required, GITHUB_CLIENT_ID: "staging-client", GITHUB_CLIENT_SECRET: "staging-secret" });
  assert.throws(() => stagingWorkerSecrets({ ...required, GITHUB_CLIENT_ID: "staging-client" }), /Configure both GITHUB/u);
  assert.throws(() => stagingWorkerSecrets({ ...required, TOKENCRAFT_LEGACY_GOOGLE_CLIENT_SECRET: "staging-secret" }),
    /Configure both TOKENCRAFT_LEGACY_GOOGLE/u);
});

test("auth staging requires writer TLS and independent gateway credentials before deployment", () => {
  for (const DATABASE_URL of [
    "not a URL", "https://writer.example.test/?sslmode=verify-full",
    "postgresql://writer.example.test/tokencraft?sslmode=require",
    required.DATABASE_URL + "&sslmode=disable",
    required.DATABASE_URL + "&host=/tmp",
  ]) {
    assert.throws(() => stagingWorkerSecrets({ ...required, DATABASE_URL }), /PostgreSQL writer/u);
  }
  assert.throws(() => stagingWorkerSecrets({ ...required, SESSION_SECRET: "" }), /SESSION_SECRET/u);
  assert.throws(() => stagingWorkerSecrets({ ...required, SESSION_SECRET: "ab".repeat(32) }), /SESSION_SECRET/u);
  assert.throws(() => stagingWorkerSecrets({ ...required, SESSION_SECRET: required.TOKENCRAFT_DEMO_PAYLOAD_KEY.toUpperCase() }),
    /independent staging/u);
  assert.throws(() => stagingWorkerSecrets({ ...required, TOKENCRAFT_CRAFT_IDENTITY_SECRET: "wrong-credential" }),
    /staging Craft Auth/u);
});
