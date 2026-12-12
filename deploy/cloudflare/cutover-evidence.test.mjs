import assert from "node:assert/strict";
import { test } from "node:test";
import { verifyCutoverEvidence, verifyLiveCutoverNeighbors } from "./cutover-evidence.mjs";

const origin = "https://tokencraft-console-staging.fixture.workers.dev";
const issuer = "https://auth-staging.craft.ing/realms/craft-staging";
const artCraftOrigin = "https://app-staging.craft.ing";
const hubOrigin = "https://hub-staging.craft.ing";
const revision = "a".repeat(40);
const digest = "b".repeat(64);
const gatewayImage = account => `registry.cloudflare.com/${account}/tokencraft-gateway@sha256:${digest}`;
const edgeVerified = "2026-12-12T16:00:00Z";
const now = Date.parse("2026-12-12T18:00:00Z");
const target = { revision, image: gatewayImage("c".repeat(32)), origin, now };
const stagingRelease = { source_revision: revision, image: gatewayImage("d".repeat(32)), staging_origin: origin,
  keycloak_issuer: issuer, artcraft_portal: `${artCraftOrigin}/auth/craft`, craft_hub_origin: hubOrigin, edge_verified_at: edgeVerified };

function report(mode, browserChecks) {
  return { environment: "staging", result: "passed", mode, issuer,
    loginWorkerVersion: "cdccfd50-fcb8-4c0a-b503-250a228d4554",
    origins: { tokencraft: origin, artcraft: artCraftOrigin, "craft-hub": hubOrigin },
    artCraftGatewayRevision: "e".repeat(40), artCraftWorkerSourceRevision: "7".repeat(40),
    artCraftWorkerVersion: "4430bb72-6bba-4fc1-85da-37b407fdba80", craftHubSourceRevision: "f".repeat(40),
    craftHubWorkerVersion: "cbd57497-5eb8-4eed-8130-83b43886bbb3", tokenCraftSourceRevision: revision,
    startedAt: "2026-12-12T16:10:00.000Z", finishedAt: "2026-12-12T16:15:00.000Z", browserVersion: "135.0.7049.10",
    checks: ["TokenCraft release and Bingo sign-in", ...browserChecks, "TokenCraft release and Bingo sign-in after browser checks",
      "public issuer on the approved Bingo login Worker and private endpoint isolation",
      "uncached issuer navigation on the approved Bingo login Worker",
      "public issuer on the approved Bingo login Worker and private endpoint isolation after browser checks",
      ...(mode === "invitation" ? [] : ["ArtCraft portal and native API on the approved Worker",
        "ArtCraft portal and native API on the approved Worker after browser checks", "Crafting Hub release and ArtCraft ID",
        "Crafting Hub release and ArtCraft ID after browser checks"])]
      .map(name => ({ name, result: "passed" })),
  };
}

function rehearsal() {
  return [
    report("handoff", ["both account consents", "same issuer session, original product IDs, and workspace membership", "distinct host-only app session cookies"]),
    report("invitation", ["invited TokenCraft profile and workspace after an interrupted response"]),
    report("revocation", ["original cookies denied after Keycloak session revocation",
      "fresh sign-in restores profile and project access while old cookies stay revoked"]),
  ];
}

test("the first cutover accepts the staged content digest and all three authenticated reports", () => {
  assert.doesNotThrow(() => verifyCutoverEvidence(stagingRelease, rehearsal().reverse(), target));
});

test("the first cutover rejects a different digest, revision, origin, or realm", () => {
  for (const receipt of [
    undefined, { ...stagingRelease, image: stagingRelease.image.replace(digest, "a".repeat(64)) },
    { ...stagingRelease, source_revision: "7".repeat(40) }, { ...stagingRelease, staging_origin: "https://other-staging.craft.ing" },
    { ...stagingRelease, keycloak_issuer: "https://auth.craft.ing/realms/artcraft" },
    { ...stagingRelease, keycloak_issuer: "https://credential@auth-staging.craft.ing/realms/craft-staging" },
    { ...stagingRelease, artcraft_portal: "https://app.getartcraft.com/auth/craft" },
    { ...stagingRelease, craft_hub_origin: undefined },
    { ...stagingRelease, craft_hub_origin: artCraftOrigin },
    { ...stagingRelease, edge_verified_at: "2026-12-12T19:00:00Z" },
  ]) {
    assert.throws(() => verifyCutoverEvidence(receipt, rehearsal(), target), /match the production gateway image/);
  }
});

test("the first cutover requires passing browser checks from after the verified staging deployment", () => {
  for (const invalid of [
    { result: "failed" }, { browserVersion: null }, { issuer: "https://other-staging.craft.ing/realms/craft-staging" },
    { origins: { tokencraft: "https://other-staging.craft.ing" } }, { tokenCraftSourceRevision: "7".repeat(40) },
    { startedAt: "2026-12-12T15:59:59Z" }, { startedAt: "2026-12-12T16:20:00Z" }, { finishedAt: "2026-12-12T20:00:00Z" },
  ]) {
    const reports = rehearsal();
    Object.assign(reports[0], invalid);
    assert.throws(() => verifyCutoverEvidence(stagingRelease, reports, target), /handoff report must be a successful browser run/);
  }
  for (const adjust of [
    (reports) => reports[1].checks.splice(1, 1), (reports) => { reports[2].checks[1].result = "failed"; },
    (reports) => reports[1].checks.push(reports[1].checks[1]),
    (reports) => reports[0].checks.pop(),
    (reports) => { reports[1].checks = reports[1].checks
      .filter(check => check.name !== "uncached issuer navigation on the approved Bingo login Worker"); },
  ]) {
    const reports = rehearsal();
    adjust(reports);
    assert.throws(() => verifyCutoverEvidence(stagingRelease, reports, target), /missing required passing Auth checks/);
  }
  const [handoff, invitation] = rehearsal();
  assert.throws(() => verifyCutoverEvidence(stagingRelease, [handoff, invitation, handoff], target), /one Bingo smoke report each/);
});

test("all three authenticated reports name the same approved Bingo login Worker", () => {
  const skewed = rehearsal();
  skewed[1].loginWorkerVersion = "d64ac8b1-a1b3-40cf-84c3-c51eee1c4b0b";
  assert.throws(() => verifyCutoverEvidence(stagingRelease, skewed, target), /same Bingo login Worker version/);

  const missing = rehearsal();
  for (const report of missing) delete report.loginWorkerVersion;
  assert.throws(() => verifyCutoverEvidence(stagingRelease, missing, target), /same Bingo login Worker version/);
});

test("the authenticated reports cover the same neighboring app releases", () => {
  for (const field of ["artCraftWorkerVersion", "craftHubWorkerVersion"]) {
    const reports = rehearsal();
    reports[2][field] = "87d75895-6657-4ea2-a4be-78044212a01b";
    assert.throws(() => verifyCutoverEvidence(stagingRelease, reports, target), /same ArtCraft and Crafting Hub releases/);
  }
  const missing = rehearsal();
  for (const report of missing) delete report.artCraftWorkerSourceRevision;
  assert.throws(() => verifyCutoverEvidence(stagingRelease, missing, target), /same ArtCraft and Crafting Hub releases/);
  assert.throws(() => verifyCutoverEvidence({ ...stagingRelease, artcraft_portal: "https://other-staging.craft.ing/auth/craft" },
    rehearsal(), target), /same ArtCraft and Crafting Hub releases/);
  const otherHub = rehearsal();
  for (const index of [0, 2]) otherHub[index].origins["craft-hub"] = "https://other-hub-staging.example.test";
  assert.throws(() => verifyCutoverEvidence(stagingRelease, otherHub, target), /same ArtCraft and Crafting Hub releases/);
});

function liveFixture(release) {
  const fresh = { "cache-control": "private, no-store" };
  const artCraft = { ...fresh, "x-artcraft-worker-revision": release.artCraftWorkerSourceRevision,
    "x-artcraft-worker-version": release.artCraftWorkerVersion };
  return new Map([
    [`${issuer}/.well-known/openid-configuration`, () => Response.json({
      issuer, authorization_endpoint: `${issuer}/protocol/openid-connect/auth`,
    }, { headers: { ...fresh, "x-bingo-login-worker-version": release.loginWorkerVersion } })],
    [stagingRelease.artcraft_portal, () => new Response("Continue with ArtCraft ID", {
      headers: { ...artCraft, "content-type": "text/html" },
    })],
    [`${artCraftOrigin}/v1/session`, () => Response.json({ success: true, logged_in: false, user: null },
      { headers: { ...artCraft, "x-build-sha": release.artCraftGatewayRevision } })],
    [`${hubOrigin}/api/health`, () => Response.json({
      ok: true, revision: release.craftHubSourceRevision, worker_version: release.craftHubWorkerVersion,
    }, { headers: fresh })],
    [`${hubOrigin}/api/v1/session`, () => Response.json({ user: null, demo: false, craft_identity: true }, { headers: fresh })],
  ]);
}

test("cutover rechecks the approved issuer and app releases with anonymous, direct requests", async () => {
  const release = verifyCutoverEvidence(stagingRelease, rehearsal(), target);
  const fixture = liveFixture(release);
  const seen = [];
  await verifyLiveCutoverNeighbors(release, async (url, options) => {
    assert.equal(options.redirect, "error");
    assert.equal(options.headers, undefined);
    assert.equal(options.method, undefined);
    seen.push(url);
    return fixture.get(url)();
  });
  assert.deepEqual(seen, [...fixture.keys()]);
});

test("cutover rejects cached, replaced, unavailable, or disabled staging routes", async () => {
  const release = verifyCutoverEvidence(stagingRelease, rehearsal(), target);
  for (const [url, change, label] of [
    [`${issuer}/.well-known/openid-configuration`, response => response.headers.set("x-bingo-login-worker-version", "replaced"), /Bingo issuer/],
    [stagingRelease.artcraft_portal, response => response.headers.set("cf-cache-status", "HIT"), /ArtCraft sign-in portal/],
    [`${artCraftOrigin}/v1/session`, response => response.headers.set("x-build-sha", "c".repeat(40)), /ArtCraft session API/],
    [`${hubOrigin}/api/health`, response => response.headers.set("cdn-cache-control", 'public, example="foo,no-store,bar"'), /Crafting Hub Worker/],
    [`${hubOrigin}/api/health`, () => { throw new Error("host unreachable"); }, /Crafting Hub Worker/],
    [`${hubOrigin}/api/v1/session`, () => Response.json({ user: null, demo: false, craft_identity: false },
      { headers: { "cache-control": "no-store" } }), /Crafting Hub sign-in/],
  ]) {
    const fixture = liveFixture(release);
    await assert.rejects(verifyLiveCutoverNeighbors(release, async requested => {
      const response = fixture.get(requested)();
      return requested === url ? change(response) ?? response : response;
    }), label);
  }
});
