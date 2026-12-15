import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { fileURLToPath, pathToFileURL } from "node:url";

const consoleReleaseFiles = new Set([
  ".github/scripts/check-cloudflare-release-gates.sh",
  ".github/workflows/ci.yml",
  ".github/workflows/cloudflare-production.yml",
  ".github/workflows/container-smoke.yml",
  ".github/workflows/release-cutover.yml",
  "deploy/cloudflare/gateway-runtime.mjs",
  "deploy/cloudflare/gateway-runtime.test.mjs",
  "deploy/cloudflare/production-config.mjs",
  "deploy/cloudflare/production-config.test.mjs",
  "deploy/cloudflare/production-profile.mjs",
  "deploy/cloudflare/production-profile.test.mjs",
  "deploy/cloudflare/production-release.mjs",
  "deploy/cloudflare/production-release.test.mjs",
  "deploy/cloudflare/production-worker.mjs",
  "deploy/cloudflare/production-worker.test.mjs",
  "scripts/smoke_hosted_console.sh",
  "scripts/test_cloudflare_release_gates.py",
  "scripts/test_smoke_hosted_console.py",
]);

export function releasePlan(changes) {
  if (changes.some((path) => path.startsWith("crates/db/migrations/") || path.startsWith("deploy/postgres/"))) {
    return "database";
  }
  return changes.every((path) => path.startsWith("frontend/") || path.startsWith("docs/") ||
    path.startsWith("deploy/monitoring/") || consoleReleaseFiles.has(path))
    ? "reuse" : "gateway";
}

export function compareRelease(gatewayRevision, revision) {
  if (![gatewayRevision, revision].every((value) => /^[a-f0-9]{40}$/.test(value ?? ""))) {
    throw new Error("Compare two full Git source revisions for a production release");
  }
  const changes = execFileSync("git", ["diff", "--name-only", "--no-renames", "-z", gatewayRevision, revision], {
    cwd: fileURLToPath(new URL("../../", import.meta.url)),
    encoding: "utf8",
  }).split("\0").filter(Boolean);
  return releasePlan(changes);
}

export function isGatewayImageReference(image, accountId) {
  if (typeof image !== "string" || typeof accountId !== "string" ||
      accountId.length !== 32 || /[^a-f0-9]/.test(accountId)) {
    return false;
  }
  const prefix = `registry.cloudflare.com/${accountId}/tokencraft-gateway@sha256:`;
  const digest = image.slice(prefix.length);
  return image.startsWith(prefix) && digest.length === 64 && !/[^a-f0-9]/.test(digest);
}

export function verifiedGatewayImage(manifest, accountId, revision, requested = "") {
  if (!/^[a-f0-9]{40}$/.test(revision ?? "") || manifest?.source_revision !== revision ||
      !isGatewayImageReference(manifest?.image, accountId)) {
    throw new Error("Container smoke did not publish a verified gateway image for this source revision");
  }
  if (requested && requested !== manifest.image) {
    throw new Error("The requested gateway digest differs from the image published by Container smoke");
  }
  return manifest.image;
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href === import.meta.url) {
  const [mode, value, revision, requested] = process.argv.slice(2);
  const accountId = process.env.CLOUDFLARE_ACCOUNT_ID;
  if (mode === "published-image") {
    console.log(verifiedGatewayImage(JSON.parse(readFileSync(value, "utf8")), accountId, revision, requested));
  } else if (mode === "image-reference") {
    if (!isGatewayImageReference(value, accountId)) {
      throw new Error("Pass a digest-pinned TokenCraft gateway image from this Cloudflare account");
    }
  } else {
    console.log(compareRelease(mode, value));
  }
}
