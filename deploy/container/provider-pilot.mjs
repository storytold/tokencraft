import { spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { mkdtemp, readFile, writeFile } from "node:fs/promises";
import { createConnection } from "node:net";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { hostedQueueState } from "./plugins/providers/inference/queue-state.mjs";

const children = [];
let stopping = false;

function stop(signal, code) {
  if (stopping) return;
  stopping = true;
  process.exitCode = code;
  for (const child of children) child.kill(signal);
}

process.on("SIGTERM", () => stop("SIGTERM", 0));
process.on("SIGINT", () => stop("SIGINT", 0));

function launch(command, args, env) {
  const child = spawn(command, args, { stdio: "inherit", env });
  children.push(child);
  child.on("error", () => stop("SIGTERM", 1));
  child.on("exit", (code) => stop("SIGTERM", code || 1));
  return child;
}

async function waitForPort(port) {
  for (let attempt = 0; attempt < 100 && !stopping; attempt++) {
    const ready = await new Promise((done) => {
      const connection = createConnection({ host: "127.0.0.1", port });
      connection.once("error", () => done(false));
      connection.once("connect", () => {
        connection.destroy();
        done(true);
      });
    });
    if (ready) return;
    await delay(50);
  }
  throw new Error("Connector did not start");
}

const providers = [
  { name: "fal", key: "FAL_KEY", token: "TOKENCRAFT_CONNECTOR_TOKEN_FAL", port: 4021, binding: "queue",
    overrides: { FAL_ARTIFACT_ORIGINS: process.env.FAL_ARTIFACT_ORIGINS } },
  { name: "kinovi", key: "KINOVI_KEY", token: "TOKENCRAFT_CONNECTOR_TOKEN_KINOVI", port: 4023, binding: "queue",
    overrides: { KINOVI_ARTIFACT_ORIGINS: process.env.KINOVI_ARTIFACT_ORIGINS } },
  { name: "openrouter", key: "OPENROUTER_API_KEY", token: "TOKENCRAFT_LOCAL_CHAT_KEY_OPENROUTER", port: 4022, binding: "chat" },
];

async function start() {
  const catalog = JSON.parse(process.env.TOKENCRAFT_PROVIDER_CATALOG);
  const origin = process.env.TOKENCRAFT_QUEUE_STATE_ORIGIN;
  await Promise.all(["fal", "kinovi"].map((provider) => hostedQueueState(origin, provider).load("__startup_probe__")));
  const dir = await mkdtemp("/tmp/tokencraft-provider-pilot-");
  const gatewayEnv = { ...process.env };
  delete gatewayEnv.TOKENCRAFT_PROVIDER_CATALOG;
  delete gatewayEnv.TOKENCRAFT_QUEUE_STATE_ORIGIN;
  const registries = { queue: [], chat: [] };
  for (const provider of providers) {
    const { name, key, token, port, binding, overrides } = provider;
    delete gatewayEnv[key];
    gatewayEnv[token] = randomBytes(32).toString("hex");
    const plugin = new URL(`./plugins/providers/inference/${name}/`, import.meta.url);
    const bindings = JSON.parse(await readFile(new URL("bindings.example.json", plugin), "utf8"));
    const entry = bindings.bindings.find((candidate) => candidate.name === name);
    registries[binding].push(entry);
    const model = catalog.offers.find((offer) => offer.provider === name).upstream_model;
    launch(process.execPath, [new URL("index.mjs", plugin).pathname], {
      PORT: String(port),
      [key]: process.env[key],
      [token]: gatewayEnv[token],
      ...(binding === "queue" && { TOKENCRAFT_QUEUE_STATE_ORIGIN: process.env.TOKENCRAFT_QUEUE_STATE_ORIGIN }),
      ...(binding === "chat" && { OPENROUTER_MODELS: model }),
      ...overrides,
    });
  }
  await Promise.all(providers.map(({ port }) => waitForPort(port)));
  gatewayEnv.TOKENCRAFT_CORE_CATALOG = join(dir, "catalog.json");
  gatewayEnv.TOKENCRAFT_CONNECTORS = join(dir, "connectors.json");
  gatewayEnv.TOKENCRAFT_LOCAL_CHAT_BINDINGS = join(dir, "chat.json");
  await Promise.all([
    writeFile(gatewayEnv.TOKENCRAFT_CORE_CATALOG, JSON.stringify(catalog)),
    writeFile(gatewayEnv.TOKENCRAFT_CONNECTORS, JSON.stringify({ version: 1, bindings: registries.queue })),
    writeFile(gatewayEnv.TOKENCRAFT_LOCAL_CHAT_BINDINGS, JSON.stringify({ version: 1, bindings: registries.chat })),
  ]);
  if (!stopping) launch("/usr/local/bin/api-gateway", [], gatewayEnv);
}

try {
  await start();
} catch {
  console.error("TokenCraft provider pilot startup failed");
  stop("SIGTERM", 1);
}
