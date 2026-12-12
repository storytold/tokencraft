import { readFileSync } from "node:fs";
import { pathToFileURL } from "node:url";
import { stagingConsole } from "./production-config.mjs";

const revisionPattern = /^[a-f0-9]{40}$/;
const imagePattern = /^registry\.cloudflare\.com\/[a-f0-9]{32}\/tokencraft-gateway@(sha256:[a-f0-9]{64})$/;
const workerVersion = /^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/;
const gatewayChecks = ["TokenCraft release and Bingo sign-in", "TokenCraft release and Bingo sign-in after browser checks"];
const issuerChecks = [
  "public issuer on the approved Bingo login Worker and private endpoint isolation",
  "uncached issuer navigation on the approved Bingo login Worker",
  "public issuer on the approved Bingo login Worker and private endpoint isolation after browser checks",
];
const artCraftWorkerChecks = [
  "ArtCraft portal and native API on the approved Worker",
  "ArtCraft portal and native API on the approved Worker after browser checks",
];
const browserChecks = {
  handoff: [
    ...artCraftWorkerChecks,
    "both account consents",
    "same issuer session, original product IDs, and workspace membership",
    "distinct host-only app session cookies",
  ],
  invitation: ["invited TokenCraft profile and workspace after an interrupted response"],
  revocation: [
    ...artCraftWorkerChecks,
    "original cookies denied after Keycloak session revocation",
    "fresh sign-in restores profile and project access while old cookies stay revoked",
  ],
};

function evidenceTime(value) {
  return typeof value === "string" && /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d{3})?Z$/.test(value)
    ? Date.parse(value) : NaN;
}

function stagingOrigin(value) {
  const url = typeof value === "string" && URL.parse(value);
  return url?.protocol === "https:" && url.origin === value && !url.port && url.hostname.split(/[.-]/).includes("staging");
}

export function verifyCutoverEvidence(staging, reports, { revision, image, origin, now = Date.now() }) {
  const expectedOrigin = stagingConsole(origin).origin;
  const digest = image?.match(imagePattern)?.[1];
  const stagingDigest = staging?.image?.match(imagePattern)?.[1];
  const issuer = typeof staging?.keycloak_issuer === "string" && URL.parse(staging.keycloak_issuer);
  const artCraft = typeof staging?.artcraft_portal === "string" && URL.parse(staging.artcraft_portal);
  const edgeVerifiedAt = evidenceTime(staging?.edge_verified_at);
  if (!revisionPattern.test(revision ?? "") || staging?.source_revision !== revision || !digest || stagingDigest !== digest
      || staging.staging_origin !== expectedOrigin || !(edgeVerifiedAt <= now) || !stagingOrigin(issuer?.origin)
      || issuer.href !== `${issuer.origin}/realms/craft-staging` || !stagingOrigin(artCraft?.origin)
      || artCraft.href !== `${artCraft.origin}/auth/craft`) {
    throw new Error("The successful auth staging release must match the production gateway image, revision, and staging endpoints");
  }

  const expectedModes = Object.keys(browserChecks);
  if (!Array.isArray(reports) || reports.length !== expectedModes.length ||
      !expectedModes.every(mode => reports.filter(report => report?.mode === mode).length === 1)) {
    throw new Error("Supply one Bingo smoke report each for handoff, invitation, and revocation");
  }

  for (const report of reports) {
    const started = evidenceTime(report.startedAt);
    const finished = evidenceTime(report.finishedAt);
    const checks = Array.isArray(report.checks) ? new Set(report.checks.map(check => check?.name)) : new Set();
    if (report.environment !== "staging" || report.result !== "passed" || report.issuer !== issuer.href
        || report.origins?.tokencraft !== expectedOrigin || report.tokenCraftSourceRevision !== revision
        || typeof report.browserVersion !== "string" || !/^\d+(?:\.\d+){1,3}$/.test(report.browserVersion)
        || !(edgeVerifiedAt <= started && started <= finished && finished <= now)) {
      throw new Error(`The ${report.mode} report must be a successful browser run for this staging release after edge verification`);
    }
    if (!Array.isArray(report.checks) || checks.size !== report.checks.length
        || report.checks.some(check => typeof check?.name !== "string" || !check.name || check.result !== "passed")
        || ![...gatewayChecks, ...issuerChecks, ...browserChecks[report.mode]].every(name => checks.has(name))) {
      throw new Error(`The ${report.mode} report is missing required passing Auth checks`);
    }
  }

  const handoff = reports.find(report => report.mode === "handoff");
  const revocation = reports.find(report => report.mode === "revocation");
  if (typeof handoff.loginWorkerVersion !== "string" || !workerVersion.test(handoff.loginWorkerVersion)
      || reports.some(report => report.loginWorkerVersion !== handoff.loginWorkerVersion)) {
    throw new Error("All three reports must cover the same Bingo login Worker version");
  }
  if (!revisionPattern.test(handoff.artCraftGatewayRevision ?? "")
      || !revisionPattern.test(handoff.artCraftWorkerSourceRevision ?? "")
      || !revisionPattern.test(handoff.craftHubSourceRevision ?? "")
      || !workerVersion.test(handoff.artCraftWorkerVersion ?? "") || !workerVersion.test(handoff.craftHubWorkerVersion ?? "")
      || ["artCraftGatewayRevision", "artCraftWorkerSourceRevision", "artCraftWorkerVersion",
        "craftHubSourceRevision", "craftHubWorkerVersion"]
        .some(field => handoff[field] !== revocation[field])
      || handoff.origins.artcraft !== artCraft.origin || revocation.origins.artcraft !== artCraft.origin
      || !stagingOrigin(handoff.origins["craft-hub"]) || handoff.origins["craft-hub"] !== revocation.origins["craft-hub"]) {
    throw new Error("The handoff and revocation reports must cover the same ArtCraft and Crafting Hub releases");
  }
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href === import.meta.url) {
  try {
    verifyCutoverEvidence(JSON.parse(readFileSync(process.argv[2], "utf8")), JSON.parse(process.env.AUTH_REHEARSAL_REPORTS || "null"), {
      revision: process.env.RELEASE_REVISION, image: process.env.GATEWAY_IMAGE, origin: process.env.STAGING_ORIGIN,
    });
    console.log("The staged gateway digest and all three authenticated smoke reports match this cutover.");
  } catch (error) {
    console.error(error instanceof SyntaxError || error instanceof TypeError || error.code
      ? "Could not read the staging release or authenticated smoke reports" : error.message);
    process.exitCode = 1;
  }
}
