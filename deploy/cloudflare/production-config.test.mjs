import assert from "node:assert/strict";
import { test } from "node:test";
import { renderHostedConfig } from "./production-config.mjs";
import { gatewayRuntime } from "./gateway-runtime.mjs";
import { releaseManifest } from "./production-routes.mjs";

const account = "a".repeat(32);
const revision = "b".repeat(40);
const image = "registry.cloudflare.com/" + account + "/tokencraft-gateway@sha256:" + "c".repeat(64);
const stage = { image, revision, staging: true };
const release = { source_revision: revision };
const staging = {
  CLOUDFLARE_ACCOUNT_ID: account,
  TOKENCRAFT_STAGING_CONSOLE_ORIGIN: "https://tokencraft-console-staging.fixture.workers.dev",
  TOKENCRAFT_CRAFT_IDENTITY_VPC_SERVICE_ID: "00000000-0000-4000-8000-000000000008",
  TOKENCRAFT_CRAFT_IDENTITY_ORIGIN: "https://craft-auth.staging.example.test:8443",
  TOKENCRAFT_CRAFT_IDENTITY_ISSUER: "https://auth-staging.craft.ing/realms/artcraft",
  TOKENCRAFT_ARTCRAFT_PORTAL_URL: "https://app-staging.craft.ing/auth/craft",
};

test("the release manifest keeps the asset bytes and overrides edge revalidation", async () => {
  const request = new Request("https://console.example.test/release.json");
  const assets = { fetch(input) {
    assert.equal(input, request);
    return Response.json(release, { headers: { "Cache-Control": "public, max-age=0, must-revalidate" } });
  } };
  const response = await releaseManifest(assets, request);
  assert.equal(response.headers.get("Cache-Control"), "no-store");
  assert.equal(response.headers.get("Content-Type"), "application/json");
  assert.equal(await response.text(), JSON.stringify(release));
});

test("auth staging renders an independent Worker and runs the gateway in hosted staging mode", () => {
  const config = renderHostedConfig(stage, {
    ...staging, TOKENCRAFT_API_STREAM_CONCURRENCY: "96", TOKENCRAFT_WORKFLOW_CONCURRENCY: "8",
  }, release);
  assert.equal(config.name, "tokencraft-console-staging");
  assert.ok(config.assets.run_worker_first.includes("/release.json"));
  assert.equal(config.workers_dev, true);
  assert.equal(config.routes, undefined);
  assert.equal(config.preview_urls, false);
  assert.deepEqual(config.triggers.crons, []);
  assert.equal(config.observability.logs.invocation_logs, false);
  assert.equal(config.containers[0].images.gateway.image, image);
  assert.deepEqual(config.vpc_services, [{
    binding: "TOKENCRAFT_CRAFT_IDENTITY_SERVICE",
    service_id: staging.TOKENCRAFT_CRAFT_IDENTITY_VPC_SERVICE_ID,
  }]);

  const bindings = {
    ...config.vars,
    DATABASE_URL: "postgres://fixture:synthetic@db.example.test/tokencraft?sslmode=verify-full",
    SESSION_SECRET: "fixture-session",
    TOKENCRAFT_DEMO_PAYLOAD_KEY: "fixture-payload-key",
    TOKENCRAFT_CRAFT_IDENTITY_SERVICE: { fetch() {} },
    TOKENCRAFT_CRAFT_IDENTITY_SECRET: "s".repeat(43),
  };
  const { processEnv } = gatewayRuntime(bindings);
  assert.equal(processEnv.FOUNDATION_ENV, "staging");
  assert.equal(processEnv.APP_BASE_URL, staging.TOKENCRAFT_STAGING_CONSOLE_ORIGIN);
  assert.equal(processEnv.COOKIE_SECURE, "true");
  assert.equal(processEnv.TOKENCRAFT_CRAFT_IDENTITY_ISSUER, staging.TOKENCRAFT_CRAFT_IDENTITY_ISSUER);
  assert.equal(processEnv.TOKENCRAFT_DISABLE_BYOK_AND_WORKFLOWS, "true");
  assert.equal(processEnv.TOKENCRAFT_API_STREAM_CONCURRENCY, "96");
  assert.equal(processEnv.TOKENCRAFT_PROVIDER_CONCURRENCY, undefined);
  assert.equal(processEnv.TOKENCRAFT_WORKFLOW_CONCURRENCY, "8");
  assert.throws(() => gatewayRuntime({ ...bindings, TOKENCRAFT_STRIPE_CHECKOUT: "paused" }), /auth staging/);
});

test("an approved staging custom domain replaces the default Worker route", () => {
  const config = renderHostedConfig(stage, {
    ...staging, TOKENCRAFT_STAGING_CONSOLE_ORIGIN: "https://tokencraft-staging.example.test",
  }, release);
  assert.equal(config.workers_dev, false);
  assert.deepEqual(config.routes, [{ pattern: "tokencraft-staging.example.test", custom_domain: true }]);
});

test("the hosted split cell arms the scheduler and sets the independent worker connection limit", () => {
  const config = renderHostedConfig(stage, {
    ...staging,
    TOKENCRAFT_CELL_API_REPLICAS: "3",
    TOKENCRAFT_CELL_WORKER_REPLICAS: "2",
    TOKENCRAFT_CELL_CONNECTION_BUDGET: "156",
    TOKENCRAFT_WORKER_DATABASE_CONNECTIONS: "12",
    TOKENCRAFT_PROVIDER_CONCURRENCY: "32",
    TOKENCRAFT_WORKFLOW_CONCURRENCY: "8",
  }, release);
  assert.deepEqual(config.triggers.crons, ["* * * * *"]);
  assert.equal(config.vars.TOKENCRAFT_CELL_API_REPLICAS, "3");
  assert.equal(config.vars.TOKENCRAFT_CELL_WORKER_REPLICAS, "2");
  assert.equal(config.vars.TOKENCRAFT_CELL_CONNECTION_BUDGET, "156");
  const bindings = {
    ...config.vars,
    DATABASE_URL: "postgres://fixture:synthetic@db.example.test/tokencraft?sslmode=verify-full",
    SESSION_SECRET: "fixture-session",
    TOKENCRAFT_DEMO_PAYLOAD_KEY: "fixture-payload-key",
    TOKENCRAFT_CRAFT_IDENTITY_SERVICE: { fetch() {} },
    TOKENCRAFT_CRAFT_IDENTITY_SECRET: "s".repeat(43),
  };
  assert.equal(gatewayRuntime(bindings, "api").processEnv.TOKENCRAFT_PROCESS_ROLE, "api");
  assert.equal(gatewayRuntime(bindings, "api").processEnv.TOKENCRAFT_WORKER_DATABASE_CONNECTIONS, undefined);
  const worker = gatewayRuntime(bindings, "worker").processEnv;
  assert.equal(worker.TOKENCRAFT_PROCESS_ROLE, "worker");
  assert.equal(worker.TOKENCRAFT_WORKER_LANES, undefined);
  assert.equal(worker.TOKENCRAFT_WORKER_DATABASE_CONNECTIONS, "12");
  assert.equal(worker.TOKENCRAFT_PROVIDER_CONCURRENCY, "32");
  assert.equal(worker.TOKENCRAFT_WORKFLOW_CONCURRENCY, "8");
});

test("auth staging rejects mismatched deployment and product inputs", () => {
  for (const overrides of [
    { TOKENCRAFT_STAGING_CONSOLE_ORIGIN: "https://tokencraft-console.brandon-396.workers.dev" },
    { TOKENCRAFT_STAGING_CONSOLE_ORIGIN: "https://other-staging.fixture.workers.dev" },
    { TOKENCRAFT_STAGING_CONSOLE_ORIGIN: "https://auth-staging.craft.ing" },
    { TOKENCRAFT_CRAFT_IDENTITY_ISSUER: "https://auth.craft.ing/realms/artcraft" },
    { TOKENCRAFT_CRAFT_IDENTITY_ISSUER: "https://auth-staging.craft.ing:8443/realms/craft-staging" },
    { TOKENCRAFT_CRAFT_IDENTITY_ORIGIN: "https://craft-auth.production.example.test:8443" },
    { TOKENCRAFT_ARTCRAFT_PORTAL_URL: "https://app.getartcraft.com/auth/craft" },
  ]) {
    assert.throws(() => renderHostedConfig(stage, { ...staging, ...overrides }, release),
      /staging|craft-staging/);
  }
  assert.throws(() => renderHostedConfig({ ...stage, gatewayRevision: "d".repeat(40) }, staging, release),
    /same console and gateway revision/);
  assert.throws(() => renderHostedConfig(stage, staging, { ...release, static_preview: true }),
    /same-origin hosted console/);
  assert.throws(() => renderHostedConfig(stage, { ...staging, TOKENCRAFT_API_STREAM_CONCURRENCY: "129" }, release),
    /TOKENCRAFT_API_STREAM_CONCURRENCY/);
  for (const value of ["3", "33", "24.5"]) {
    assert.throws(() => renderHostedConfig(stage, { ...staging, TOKENCRAFT_PROVIDER_CONCURRENCY: value }, release),
      /TOKENCRAFT_PROVIDER_CONCURRENCY/);
  }
  assert.throws(() => renderHostedConfig(stage, { ...staging, TOKENCRAFT_WORKFLOW_CONCURRENCY: "17" }, release),
    /TOKENCRAFT_WORKFLOW_CONCURRENCY/);
});

test("auth staging rejects live integration settings", () => {
  for (const overrides of [
    { TOKENCRAFT_PROVIDER_PILOT: "true" },
    { TOKENCRAFT_ARTCRAFT_INFERENCE: "true" },
    { TOKENCRAFT_STRIPE_CHECKOUT: "paused" },
    { TOKENCRAFT_CRAFT_WALLET_VPC_SERVICE_ID: staging.TOKENCRAFT_CRAFT_IDENTITY_VPC_SERVICE_ID },
    { TOKENCRAFT_STORAGE_CRAFT_ORIGIN: "https://storage.example.test" },
    { TOKENCRAFT_DISABLE_BYOK_AND_WORKFLOWS: "false" },
  ]) {
    assert.throws(() => renderHostedConfig(stage, { ...staging, ...overrides }, release), /auth staging/);
  }
});

test("production requires Craft Auth and ignores direct issuer settings", () => {
  const production = { image, revision };
  const bindings = {
    ...staging,
    TOKENCRAFT_CRAFT_IDENTITY_ORIGIN: "https://craft-auth.production.example.test:8443",
    TOKENCRAFT_CRAFT_IDENTITY_ISSUER: "https://auth.craft.ing/realms/artcraft",
    TOKENCRAFT_ARTCRAFT_PORTAL_URL: "https://app.getartcraft.com/auth/craft",
  };
  assert.throws(() => renderHostedConfig(production, staging, release), /production identity endpoints/);
  for (const name of ["TOKENCRAFT_CRAFT_IDENTITY_VPC_SERVICE_ID", "TOKENCRAFT_CRAFT_IDENTITY_ORIGIN", "TOKENCRAFT_CRAFT_IDENTITY_ISSUER"]) {
    assert.throws(() => renderHostedConfig(production, { ...bindings, [name]: undefined }, release), /Craft Auth/);
  }
  const config = renderHostedConfig(production, {
    ...bindings,
    TOKENCRAFT_ARTCRAFT_CLIENT_ID: "unused-legacy-client",
    TOKENCRAFT_ARTCRAFT_ISSUER: "https://old.example.test/realms/legacy",
    TOKENCRAFT_PROVIDER_CONCURRENCY: "4",
  }, release);
  assert.equal(config.name, "tokencraft-console");
  assert.ok(config.assets.run_worker_first.includes("/release.json"));
  assert.equal(config.vars.CONSOLE_ORIGIN, "https://tokencraft-console.brandon-396.workers.dev");
  assert.equal(config.vars.TOKENCRAFT_CLOUDFLARE_PROFILE, undefined);
  assert.equal(config.vars.TOKENCRAFT_PROVIDER_CONCURRENCY, "4");
  assert.equal(config.vars.TOKENCRAFT_ARTCRAFT_CLIENT_ID, undefined);
  assert.equal(config.vars.TOKENCRAFT_ARTCRAFT_ISSUER, undefined);
  assert.equal(config.vars.TOKENCRAFT_CRAFT_IDENTITY_ISSUER, "https://auth.craft.ing/realms/artcraft");
  assert.deepEqual(config.vpc_services, [{
    binding: "TOKENCRAFT_CRAFT_IDENTITY_SERVICE",
    service_id: bindings.TOKENCRAFT_CRAFT_IDENTITY_VPC_SERVICE_ID,
  }]);
});

test("the dedicated workflow fleet requires enabled or scoped Workflows", () => {
  const topology = {
    TOKENCRAFT_CELL_API_REPLICAS: "4",
    TOKENCRAFT_CELL_WORKER_REPLICAS: "4",
    TOKENCRAFT_CELL_WORKFLOW_REPLICAS: "4",
    TOKENCRAFT_API_DATABASE_CONNECTIONS: "12",
    TOKENCRAFT_CELL_CONNECTION_BUDGET: "320",
  };
  const production = { image, revision };
  const bindings = {
    ...staging,
    ...topology,
    TOKENCRAFT_CRAFT_IDENTITY_ORIGIN: "https://bingo.bingo.svc.cluster.local:8443",
    TOKENCRAFT_CRAFT_IDENTITY_ISSUER: "https://auth.craft.ing/realms/artcraft",
    TOKENCRAFT_ARTCRAFT_PORTAL_URL: "https://app.getartcraft.com/auth/craft",
  };
  assert.throws(() => renderHostedConfig(stage, { ...staging, ...topology }, release), /Dedicated workflow replicas/);
  assert.throws(() => renderHostedConfig(production, bindings, release), /Dedicated workflow replicas/);
  for (const enable of [
    { TOKENCRAFT_DISABLE_BYOK_AND_WORKFLOWS: "false" },
    { TOKENCRAFT_REHEARSAL_SCOPE: '{"synthetic":true}' },
  ]) {
    const config = renderHostedConfig(production, { ...bindings, ...enable }, release);
    assert.equal(config.vars.TOKENCRAFT_CELL_WORKFLOW_REPLICAS, "4");
    assert.deepEqual(config.triggers.crons, ["* * * * *"]);
  }
});
