import assert from "node:assert/strict";
import { test } from "node:test";
import { activeGateway, activeVersion, productionProfile, stripeProfile, verifyProductionSecrets } from "./production-profile.mjs";

const fal = { type: "plain_text", name: "TOKENCRAFT_PROVIDER_CATALOG",
  text: JSON.stringify({ version: 1, offers: [{ id: "fal_flux_schnell" }] }) };
const artcraft = { type: "plain_text", name: "TOKENCRAFT_ARTCRAFT_INFERENCE", text: "true" };
const worker = (bindings) => ({ resources: { bindings } });
const plain = (name, text) => ({ type: "plain_text", name, text });
const account = "a".repeat(32);
const revision = "b".repeat(40);
const image = `registry.cloudflare.com/${account}/tokencraft-gateway@sha256:${"c".repeat(64)}`;
const gateway = [plain("SOURCE_REVISION", revision), plain("TOKENCRAFT_GATEWAY_IMAGE", image)];

test("release planning recovers the active image and feature setting from Worker metadata", () => {
  assert.deepEqual(activeGateway(worker(gateway), account), { revision, image, disabled: false });
  assert.deepEqual(activeGateway(worker([
    ...gateway, plain("TOKENCRAFT_DISABLE_BYOK_AND_WORKFLOWS", "true"),
  ]), account), { revision, image, disabled: true });
});

test("release planning rejects invalid and ambiguous active gateway metadata", () => {
  assert.throws(() => activeGateway(worker([gateway[0]]), account), /verified gateway image and revision/);
  assert.throws(() => activeGateway(worker([...gateway, gateway[0]]), account), /unsupported SOURCE_REVISION/);
  assert.throws(() => activeGateway(worker(gateway), "d".repeat(32)), /verified gateway image and revision/);
  assert.throws(() => activeGateway(worker([
    gateway[0], plain("TOKENCRAFT_GATEWAY_IMAGE", `${image}@sha256:extra`),
  ]), account), /verified gateway image and revision/);
  assert.throws(() => activeGateway(worker([
    ...gateway, { type: "secret_text", name: "TOKENCRAFT_DISABLE_BYOK_AND_WORKFLOWS" },
  ]), account), /unsupported TOKENCRAFT_DISABLE_BYOK_AND_WORKFLOWS/);
});

test("preserve retains the modes in the active configuration", () => {
  assert.deepEqual(productionProfile("preserve", worker([fal, artcraft, { name: "FAL_KEY", type: "secret_text" }])),
    productionProfile("both"));
  assert.deepEqual(productionProfile("preserve", worker([fal])), productionProfile("fal"));
  const current = { ...fal, text: JSON.stringify({ version: 1,
    offers: [{ id: "fal_gpt_41_mini" }, { id: "fal_flux_schnell" }],
  }) };
  assert.deepEqual(productionProfile("preserve", worker([current])), productionProfile("fal"));
  assert.deepEqual(productionProfile("preserve", worker([artcraft])), productionProfile("artcraft"));
  assert.deepEqual(productionProfile("preserve", worker([])), productionProfile("none"));
});

test("an ambiguous configuration fails without exposing binding contents", () => {
  assert.throws(() => productionProfile("preserve", worker([fal, fal])), /unsupported inference configuration/);
  assert.throws(() => productionProfile("preserve", worker([{ ...artcraft, text: "false" }])),
    /unsupported ArtCraft inference setting/);
  assert.throws(() => productionProfile("preserve", worker([{ ...fal, text: "sensitive fixture" }])),
    { message: "The active Worker has an invalid managed catalog" });
  assert.throws(() => productionProfile("preserve"), /configuration is unavailable/);
});

test("production preserves Stripe staging and rejects unsupported configurations", () => {
  const stripe = { type: "plain_text", name: "TOKENCRAFT_STRIPE_CHECKOUT", text: "paused" };
  assert.equal(stripeProfile("preserve", worker([fal, stripe])), "paused");
  assert.equal(stripeProfile("preserve", worker([fal])), "off");
  assert.equal(stripeProfile("off", worker([stripe])), "off");
  assert.equal(stripeProfile("paused"), "paused");
  assert.throws(() => stripeProfile("preserve", worker([stripe, stripe])), /unsupported Stripe/);
  assert.throws(() => stripeProfile("preserve", worker([{ ...stripe, type: "secret_text" }])), /unsupported Stripe/);
  assert.throws(() => stripeProfile("preserve", worker([{ ...stripe, text: "open" }])), /unsupported Stripe/);
});

test("the latest deployment must send all traffic to exactly one version", () => {
  const older = { created_on: "2026-01-01T00:00:00Z", versions: [
    { version_id: "87d75895-6657-4ea2-a4be-78044212a01b", percentage: 100 },
  ] };
  const newer = { created_on: "2026-01-02T00:00:00Z", versions: [
    { version_id: "cbd57497-5eb8-4eed-8130-83b43886bbb3", percentage: 100 },
  ] };
  assert.equal(activeVersion([newer, older]), newer.versions[0].version_id);
  const split = { ...newer, versions: newer.versions.concat(older.versions) };
  assert.throws(() => activeVersion([older, split]), /single active Worker version/);
  assert.throws(() => activeVersion([]), /single active Worker version/);
});

const secret = (name) => ({ name, type: "secret_text" });
const coreSecrets = ["DATABASE_URL", "SESSION_SECRET", "TOKENCRAFT_DEMO_PAYLOAD_KEY", "TOKENCRAFT_ARTCRAFT_CLIENT_SECRET"].map(secret);
const providerSecrets = [...coreSecrets, secret("FAL_KEY")];
const falVars = { [fal.name]: fal.text };
const storageOrigin = "https://storage.example.test";

test("release preflight requires encrypted secrets for each enabled production integration", () => {
  verifyProductionSecrets({}, coreSecrets);
  assert.throws(() => verifyProductionSecrets(falVars, coreSecrets), /missing encrypted Worker secrets: FAL_KEY/i);
  assert.throws(() => verifyProductionSecrets({ [artcraft.name]: artcraft.text }, coreSecrets), /TOKENCRAFT_PROVIDER_CREDENTIAL_KEY/);
  assert.throws(() => verifyProductionSecrets({ TOKENCRAFT_STRIPE_CHECKOUT: "paused" }, coreSecrets), /TOKENCRAFT_STRIPE_WEBHOOK_SECRET/);

  const imports = { ...falVars, TOKENCRAFT_STORAGE_CRAFT_ORIGIN: storageOrigin };
  const managed = { ...falVars, TOKENCRAFT_MANAGED_STORAGE_ORIGIN: storageOrigin, TOKENCRAFT_MANAGED_STORAGE_WRITES: "0" };
  assert.throws(() => verifyProductionSecrets(imports, providerSecrets), /TOKENCRAFT_STORAGE_CRAFT_APP_SECRET/);
  assert.throws(() => verifyProductionSecrets(managed, providerSecrets), /TOKENCRAFT_MANAGED_STORAGE_SECRET/);
  verifyProductionSecrets({ ...imports, ...managed }, [
    ...providerSecrets, secret("TOKENCRAFT_STORAGE_CRAFT_APP_SECRET"), secret("TOKENCRAFT_MANAGED_STORAGE_SECRET"),
  ]);
});

test("Storage Craft import accepts an optional encrypted Access pair and rejects incomplete or plaintext bindings", () => {
  const imports = { ...falVars, TOKENCRAFT_STORAGE_CRAFT_ORIGIN: storageOrigin };
  const inventory = [...providerSecrets, secret("TOKENCRAFT_STORAGE_CRAFT_APP_SECRET")];
  const clientId = "TOKENCRAFT_STORAGE_CRAFT_ACCESS_CLIENT_ID";
  const clientSecret = "TOKENCRAFT_STORAGE_CRAFT_ACCESS_CLIENT_SECRET";
  verifyProductionSecrets(imports, inventory);
  assert.throws(() => verifyProductionSecrets(imports, [...inventory, secret(clientId)]), new RegExp(clientSecret));
  assert.throws(() => verifyProductionSecrets(imports, [...inventory, secret(clientSecret)]), new RegExp(clientId));
  assert.throws(() => verifyProductionSecrets(imports, [...inventory, plain(clientId, "fixture-plaintext"), secret(clientSecret)]),
    new RegExp(clientId));
  verifyProductionSecrets(imports, [...inventory, secret(clientId), secret(clientSecret)]);
});

test("automatic releases check retained Storage Craft origins and Access bindings", () => {
  const retained = worker([
    fal, plain("TOKENCRAFT_STORAGE_CRAFT_ORIGIN", storageOrigin),
    plain("TOKENCRAFT_MANAGED_STORAGE_ORIGIN", storageOrigin),
    plain("TOKENCRAFT_STORAGE_CRAFT_ACCESS_CLIENT_ID", "fixture-plaintext"),
  ]);
  assert.throws(() => verifyProductionSecrets(falVars, providerSecrets, retained),
    /TOKENCRAFT_STORAGE_CRAFT_APP_SECRET.*TOKENCRAFT_STORAGE_CRAFT_ACCESS_CLIENT_SECRET.*TOKENCRAFT_MANAGED_STORAGE_SECRET/);
  assert.throws(() => verifyProductionSecrets({}, coreSecrets, worker([plain("TOKENCRAFT_MANAGED_STORAGE_ORIGIN", storageOrigin)])),
    /Enable fal or ArtCraft inference/);
  verifyProductionSecrets(falVars, providerSecrets);
});
