import { once } from "node:events";
import { spawn } from "node:child_process";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { startRehearsal } from "./rehearsal-provider.mjs";
import { readCellProfile, verifyCellWriter } from "./scale-profile.mjs";
import { startScaleProviders, writeScaleBindings } from "./scale-fixture.mjs";
import { journalOrigin, trialApplicationName } from "./scale-runtime.mjs";

const profile = readCellProfile(process.env.TOKENCRAFT_SCALE_CELL_PROFILE);
verifyCellWriter(profile, process.env.DATABASE_URL);
const allowed = [
  "DATABASE_URL", "SESSION_SECRET", "TOKENCRAFT_DEMO_PAYLOAD_KEY", "APP_BASE_URL",
  "COOKIE_SECURE", "API_GATEWAY_PORT", "TOKENCRAFT_LISTEN_IP", "FOUNDATION_ENV",
  "TOKENCRAFT_PROCESS_ROLE", "TOKENCRAFT_WORKER_LANES", "TOKENCRAFT_API_DATABASE_CONNECTIONS",
  "TOKENCRAFT_WORKER_DATABASE_CONNECTIONS", "TOKENCRAFT_API_STREAM_CONCURRENCY",
  "TOKENCRAFT_CAPACITY_TOKEN", "TOKENCRAFT_PROVIDER_CONCURRENCY", "TOKENCRAFT_WORKFLOW_CONCURRENCY",
];
const inherited = Object.fromEntries(allowed.filter((key) => key in process.env).map((key) => [key, process.env[key]]));
const applicationName = trialApplicationName(inherited.TOKENCRAFT_PROCESS_ROLE, inherited.TOKENCRAFT_WORKER_LANES);
const working = await mkdtemp(path.join(tmpdir(), "tokencraft-private-scale."));
let fixtures;
let child;
let stopRequested = false;
function stop() {
  stopRequested = true;
  child?.kill("SIGTERM");
}
process.on("SIGTERM", stop);
process.on("SIGINT", stop);

try {
  fixtures = await startScaleProviders(profile, { journalOrigin, startRehearsal });
  const bindings = await writeScaleBindings(working, fixtures);
  if (!stopRequested) {
    child = spawn("/usr/local/bin/api-gateway", [], {
      stdio: "inherit", env: { ...inherited, ...bindings, TOKENCRAFT_PRIVATE_RECEIPT_BATCH: "1", PGAPPNAME: applicationName },
    });
    const [code] = await once(child, "exit");
    process.exitCode = code ?? (stopRequested ? 0 : 1);
  }
} finally {
  try {
    await fixtures?.stop();
  } finally {
    process.off("SIGTERM", stop);
    process.off("SIGINT", stop);
    await rm(working, { recursive: true, force: true });
  }
}
