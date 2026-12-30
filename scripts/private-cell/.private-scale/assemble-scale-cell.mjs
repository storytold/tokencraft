import { copyFile, mkdir, readFile, rm, writeFile } from "node:fs/promises";
import { createHash, randomBytes } from "node:crypto";
import { parseArgs } from "node:util";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { ohioWriterPlacement } from "./placement.mjs";
import { readCellProfile } from "./scale-profile.mjs";

const sourceDir = path.dirname(fileURLToPath(import.meta.url));
const edgeFiles = ["scale-worker.mjs", "scale-runtime.mjs", "scale-profile.mjs", "scale-journal.mjs"];
const imageFiles = ["scale-entrypoint.mjs", "scale-runtime.mjs", "scale-profile.mjs", "scale-fixture.mjs"];
const reused = ["production-worker.mjs", "production-routes.mjs", "provider-job-state.mjs",
  "wallet-outbound.mjs", "gateway-replicas.mjs"];

const dockerfile = `ARG GATEWAY_BASE
FROM \${GATEWAY_BASE}
COPY --chmod=0444 scale-entrypoint.mjs scale-runtime.mjs scale-profile.mjs scale-fixture.mjs /opt/tokencraft/
ENTRYPOINT ["/usr/local/bin/node", "/opt/tokencraft/scale-entrypoint.mjs"]
`;

function validImage(image, account) {
  return new RegExp(`^registry\\.cloudflare\\.com/${account}/[^@/]+@sha256:[a-f0-9]{64}$`).test(image);
}

export async function assembleScaleImage(output) {
  await mkdir(output, { mode: 0o700 });
  try {
    for (const file of imageFiles) await copyFile(path.join(sourceDir, file), path.join(output, file));
    await writeFile(path.join(output, "Dockerfile"), dockerfile, { mode: 0o600 });
  } catch (error) {
    await rm(output, { recursive: true, force: true });
    throw error;
  }
}

export async function assembleScaleCell({ output, workspace, account, subdomain, image, revision, rawProfile, budget, writer }) {
  const profile = readCellProfile(rawProfile);
  if (!/^[a-f0-9]{32}$/.test(account) || !validImage(image, account) || !/^[a-f0-9]{40}$/.test(revision) ||
      !/^[a-z0-9-]+$/.test(subdomain)) {
    throw new Error("Set the target account, private image digest, and exact source revision");
  }
  const policy = budget?.two_fleet_configuration;
  if (budget?.branch !== profile.branch || budget.branch_id !== profile.branch_id ||
      policy?.accepted !== true || policy.configured?.apis !== 4 || policy.configured?.workers !== 4 ||
      policy.configured?.workflows !== 4 || policy.configured?.workerPool !== 22 || policy.configured?.workflowPool !== 10 ||
      policy.configured?.writerBudget !== budget.usable_for_replica_fleets ||
      !Number.isSafeInteger(budget.usable_for_replica_fleets) || budget.usable_for_replica_fleets < 424) {
    throw new Error("The dedicated writer must pass the two-fleet preflight");
  }
  const cloudflare = path.join(workspace, "deploy", "cloudflare");
  const original = await readFile(path.join(cloudflare, "gateway-runtime.mjs"), "utf8");
  const signature = 'export function gatewayRuntime(env, role = "combined", workerLanes) {';
  const start = original.indexOf(signature);
  const end = original.indexOf("\nconst names = ", start);
  if (start < 0 || end < 0 || original.indexOf(signature, start + 1) >= 0) {
    throw new Error("The pinned gateway runtime no longer matches the private override");
  }
  const runtime = 'import { privateGatewayRuntime } from "./scale-runtime.mjs";\n' +
    original.slice(0, start) + signature + '\n  const runtime = privateGatewayRuntime(env, role, workerLanes);\n  if (role === "worker" && workerLanes === "workflows") {\n    runtime.processEnv.TOKENCRAFT_WORKER_DATABASE_CONNECTIONS = env.TOKENCRAFT_WORKFLOW_DATABASE_CONNECTIONS;\n  }\n  return runtime;\n}\n' + original.slice(end);
  const config = {
    name: profile.branch,
    placement: ohioWriterPlacement(writer),
    services: [{ binding: "SELF", service: profile.branch }],
    account_id: account,
    main: "./edge/scale-worker.mjs",
    compatibility_date: "2026-12-02",
    compatibility_flags: ["enable_request_signal", "fetch_redirect_error"],
    workers_dev: true,
    preview_urls: false,
    vars: {
      CONSOLE_ORIGIN: `https://${profile.branch}.${subdomain}.workers.dev`,
      SOURCE_REVISION: revision,
      TC_FIXTURE_MARKER: randomBytes(16).toString("hex"),
      TOKENCRAFT_GATEWAY_IMAGE: image,
      TOKENCRAFT_SCALE_CELL_PROFILE: rawProfile,
      TOKENCRAFT_CELL_API_REPLICAS: "4",
      TOKENCRAFT_CELL_WORKER_REPLICAS: "4",
      TOKENCRAFT_CELL_WORKFLOW_REPLICAS: "4",
      TOKENCRAFT_CELL_CONNECTION_BUDGET: String(budget.usable_for_replica_fleets),
      TOKENCRAFT_API_DATABASE_CONNECTIONS: "13",
      TOKENCRAFT_WORKER_DATABASE_CONNECTIONS: "22",
      TOKENCRAFT_WORKFLOW_DATABASE_CONNECTIONS: "10",
      TOKENCRAFT_API_STREAM_CONCURRENCY: "128",
      TOKENCRAFT_PROVIDER_CONCURRENCY: "32",
      TOKENCRAFT_WORKFLOW_CONCURRENCY: "16",
    },
    durable_objects: { bindings: [
      { name: "GATEWAY", class_name: "Gateway" },
      { name: "PROVIDER_JOB_STATE", class_name: "ProviderJobState" },
    ] },
    migrations: [{ tag: "isolated-scale-v1", new_sqlite_classes: ["Gateway", "ProviderJobState"] }],
    containers: [{
      class_name: "Gateway", scheduling_policy: "durable_object", images: { gateway: { image } },
    }],
    triggers: { crons: ["* * * * *"] },
  };
  const files = {};
  await mkdir(output, { mode: 0o700 });
  try {
    const edge = path.join(output, "edge");
    const container = path.join(output, "container");
    await mkdir(edge);
    for (const file of reused) await copyFile(path.join(cloudflare, file), path.join(edge, file));
    for (const file of edgeFiles) await copyFile(path.join(sourceDir, file), path.join(edge, file));
    await writeFile(path.join(edge, "gateway-runtime.mjs"), runtime, { mode: 0o600 });
    await assembleScaleImage(container);
    await writeFile(path.join(output, "wrangler.json"), JSON.stringify(config, null, 2) + "\n", { mode: 0o600 });
    for (const rel of [...reused.map((file) => "edge/" + file), ...edgeFiles.map((file) => "edge/" + file),
      "edge/gateway-runtime.mjs", ...imageFiles.map((file) => "container/" + file), "container/Dockerfile", "wrangler.json"]) {
      files[rel] = createHash("sha256").update(await readFile(path.join(output, rel))).digest("hex");
    }
    await writeFile(path.join(output, "inputs.json"), JSON.stringify({ branch: profile.branch, revision, files }, null, 2) + "\n", { mode: 0o600 });
  } catch (error) {
    await rm(output, { recursive: true, force: true });
    throw error;
  }
  return config;
}

if (process.argv[1] && pathToFileURL(path.resolve(process.argv[1])).href === import.meta.url) {
  const { values } = parseArgs({ options: Object.fromEntries(
    ["output", "workspace", "account", "subdomain", "image", "revision", "profile", "budget", "writer", "container-context"]
      .map((key) => [key, { type: "string" }]),
  ) });
  const { profile, budget, "container-context": imageContext, ...args } = values;
  if (imageContext) {
    await assembleScaleImage(imageContext);
  } else {
    await assembleScaleCell({
      ...args,
      rawProfile: await readFile(profile, "utf8"),
      budget: JSON.parse(await readFile(budget, "utf8")),
    });
  }
}
