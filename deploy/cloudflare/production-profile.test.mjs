import assert from "node:assert/strict";
import { test } from "node:test";
import { activeGateway, activeVersion, cutoverStagingOrigin, productionProfile, stripeProfile } from "./production-profile.mjs";

const fal = { type: "plain_text", name: "TOKENCRAFT_PROVIDER_CATALOG",
  text: JSON.stringify({ version: 1, offers: [{ id: "fal_flux_schnell" }] }) };
const artcraft = { type: "plain_text", name: "TOKENCRAFT_ARTCRAFT_INFERENCE", text: "true" };
const worker = (bindings) => ({ resources: { bindings } });
const plain = (name, text) => ({ type: "plain_text", name, text });
const account = "a".repeat(32);
const revision = "b".repeat(40);
const image = `registry.cloudflare.com/${account}/tokencraft-gateway@sha256:${"c".repeat(64)}`;
const gateway = [plain("SOURCE_REVISION", revision), plain("TOKENCRAFT_GATEWAY_IMAGE", image)];

test("the first Craft Auth cutover requires a manual rehearsal confirmation and the matching hosted staging release", () => {
  const legacy = worker([...gateway, plain("TOKENCRAFT_ARTCRAFT_ISSUER", "https://auth.craft.ing/realms/artcraft")]);
  const origin = "https://tokencraft-console-staging.fixture.workers.dev";
  const approved = { enabled: true, event: "workflow_dispatch", confirmed: "true", releaseRevision: revision, gatewayRevision: revision, origin };
  assert.equal(cutoverStagingOrigin(legacy, { ...approved, enabled: false }), undefined);
  assert.equal(cutoverStagingOrigin(legacy, approved), origin);
  assert.throws(() => cutoverStagingOrigin(legacy, { ...approved, event: "workflow_run" }), /manually/);
  assert.throws(() => cutoverStagingOrigin(legacy, { ...approved, confirmed: "false" }), /select the verification path/);
  assert.throws(() => cutoverStagingOrigin(legacy, { ...approved, gatewayRevision: "e".repeat(40) }), /same source revision/);
  assert.throws(() => cutoverStagingOrigin(legacy, { ...approved, origin: undefined }), /exact HTTPS staging console/);
  assert.throws(() => cutoverStagingOrigin(legacy, { ...approved, origin: "https://tokencraft-console.brandon-396.workers.dev" }),
    /exact HTTPS staging console/);
});

test("a direct production cutover still requires a manual release and matching source", () => {
  const live = worker(gateway);
  const release = { enabled: true, event: "workflow_dispatch", withoutStaging: true, releaseRevision: revision, gatewayRevision: revision };
  assert.equal(cutoverStagingOrigin(live, release), undefined);
  assert.throws(() => cutoverStagingOrigin(live, { ...release, event: "workflow_run" }), /manually/);
  assert.throws(() => cutoverStagingOrigin(live, { ...release, gatewayRevision: "e".repeat(40) }), /same source revision/);
});
test("routine Craft Auth releases require complete, unambiguous live identity metadata", () => {
  const bingo = [
    plain("TOKENCRAFT_CRAFT_IDENTITY_ORIGIN", "https://bingo.bingo.svc.cluster.local:8443"),
    plain("TOKENCRAFT_CRAFT_IDENTITY_ISSUER", "https://auth.craft.ing/realms/artcraft"),
    plain("TOKENCRAFT_CRAFT_IDENTITY_VPC_SERVICE_ID", "f11fca1e-a081-42bb-8efa-616ed91a015b"),
  ];
  const automatic = { enabled: true, event: "workflow_run" };
  assert.equal(cutoverStagingOrigin(worker([...gateway, ...bingo]), automatic), undefined);
  assert.throws(() => cutoverStagingOrigin(worker([...gateway, ...bingo]), { ...automatic, enabled: false }), /Keep Craft Auth enabled/);
  assert.throws(() => cutoverStagingOrigin(worker([...gateway, ...bingo.slice(0, 2)]), automatic), /manually/);
  assert.throws(() => cutoverStagingOrigin(worker([...gateway, ...bingo, bingo[0]]), automatic), /unsupported/);
});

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
