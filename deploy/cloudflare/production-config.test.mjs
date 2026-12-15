import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { copyFileSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";

test("production config requires a provider for either Storage Craft integration", (context) => {
  const directory = mkdtempSync(join(tmpdir(), "tokencraft-cloudflare-config-"));
  context.after(() => rmSync(directory, { recursive: true, force: true }));
  const worker = join(directory, "deploy", "cloudflare");
  const assets = join(directory, "frontend", "dist");
  mkdirSync(worker, { recursive: true });
  mkdirSync(assets, { recursive: true });
  for (const file of ["production-config.mjs", "production-routes.mjs", "gateway-runtime.mjs",
    "production-release.mjs", "provider-pilot.json"]) {
    copyFileSync(new URL(file, import.meta.url), join(worker, file));
  }

  const account = "a".repeat(32);
  const revision = "b".repeat(40);
  const image = `registry.cloudflare.com/${account}/tokencraft-gateway@sha256:${"c".repeat(64)}`;
  writeFileSync(join(assets, "release.json"), JSON.stringify({ source_revision: revision }));
  const generate = (env) => spawnSync(process.execPath, [join(worker, "production-config.mjs"), image, revision], {
    env: { CLOUDFLARE_ACCOUNT_ID: account, ...env }, encoding: "utf8",
  });
  const parse = ({ status, stderr, stdout }) => {
    assert.equal(status, 0, stderr);
    return JSON.parse(stdout);
  };
  assert.deepEqual(parse(generate({})).triggers.crons, []);

  const origin = "https://storage.example.test";
  for (const key of ["TOKENCRAFT_STORAGE_CRAFT_ORIGIN", "TOKENCRAFT_MANAGED_STORAGE_ORIGIN"]) {
    const invalid = generate({ [key]: origin, TOKENCRAFT_STRIPE_CHECKOUT: "paused" });
    assert.equal(invalid.status, 1);
    assert.match(invalid.stderr, /Enable fal or ArtCraft inference/);
    for (const provider of ["TOKENCRAFT_PROVIDER_PILOT", "TOKENCRAFT_ARTCRAFT_INFERENCE"]) {
      const config = parse(generate({ [key]: origin, [provider]: "true" }));
      assert.equal(config.vars[key], origin);
      assert.deepEqual(config.triggers.crons, ["* * * * *"]);
    }
  }
});
