import { execFileSync } from "node:child_process";
import { fileURLToPath, pathToFileURL } from "node:url";

const consoleReleaseFiles = new Set([
  ".github/workflows/ci.yml",
  ".github/workflows/cloudflare-auth-staging.yml",
  ".github/workflows/cloudflare-production.yml",
  ".github/workflows/container-smoke.yml",
  ".github/workflows/release-cutover.yml",
  "deploy/cloudflare/gateway-runtime.mjs",
  "deploy/cloudflare/gateway-runtime.test.mjs",
  "deploy/cloudflare/gateway-replicas.mjs",
  "deploy/cloudflare/gateway-replicas.test.mjs",
  "deploy/cloudflare/production-config.mjs",
  "deploy/cloudflare/production-config.test.mjs",
  "deploy/cloudflare/production-profile.mjs",
  "deploy/cloudflare/production-profile.test.mjs",
  "deploy/cloudflare/production-release.mjs",
  "deploy/cloudflare/production-release.test.mjs",
  "scripts/smoke_hosted_console.sh",
  "scripts/soak_live_rehearsal.py",
  "scripts/test_smoke_hosted_console.py",
  "scripts/test_soak_live_rehearsal.py",
]);

export function releasePlan(changes) {
  if (changes.some((path) => path.startsWith("crates/db/migrations/") || path.startsWith("deploy/postgres/"))) {
    return "database";
  }
  return changes.every((path) => path.startsWith("frontend/") || path.startsWith("docs/") || consoleReleaseFiles.has(path))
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

if (process.argv[1] && pathToFileURL(process.argv[1]).href === import.meta.url) {
  console.log(compareRelease(...process.argv.slice(2)));
}
