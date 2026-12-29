import { readFileSync, writeFileSync } from "node:fs";
import { fileURLToPath, pathToFileURL } from "node:url";
import { gatewayRoutes, releaseManifestRoute } from "./production-routes.mjs";
import { cellReplicaConfig } from "./gateway-replicas.mjs";
import { stagesStripeCheckout } from "./gateway-runtime.mjs";
import { compareRelease } from "./production-release.mjs";

const assets = new URL("../../frontend/dist/", import.meta.url);
const stagingWorker = "tokencraft-console-staging";

function isStagingHost(url) {
  return url?.hostname.split(/[.-]/).includes("staging") ?? false;
}

function stagingConsole(value) {
  const url = URL.parse(value ?? "");
  if (!isStagingHost(url) || url.protocol !== "https:" || url.username || url.password ||
      url.port || url.pathname !== "/" || url.search || url.hash) {
    throw new Error("Set TOKENCRAFT_STAGING_CONSOLE_ORIGIN to the exact HTTPS staging console origin");
  }
  if (url.hostname.endsWith(".workers.dev") &&
      !/^tokencraft-console-staging\.[a-z0-9-]+\.workers\.dev$/.test(url.hostname)) {
    throw new Error("Use the tokencraft-console-staging Worker hostname or an approved staging custom domain");
  }
  return url;
}

export function renderHostedConfig({ image, revision, gatewayRevision = revision, staging = false }, env, release) {
  const accountId = env.CLOUDFLARE_ACCOUNT_ID;
  const {
    TOKENCRAFT_CRAFT_IDENTITY_VPC_SERVICE_ID: identityService,
    TOKENCRAFT_CRAFT_IDENTITY_ORIGIN: identityOrigin,
    TOKENCRAFT_CRAFT_IDENTITY_ISSUER: identityIssuer,
    TOKENCRAFT_ARTCRAFT_PORTAL_URL: artcraftPortal,
  } = env;
  if (!/^[a-f0-9]{32}$/.test(accountId ?? "") ||
      !/^[a-f0-9]{40}$/.test(revision ?? "") ||
      !/^[a-f0-9]{40}$/.test(gatewayRevision ?? "") ||
      !image?.startsWith(`registry.cloudflare.com/${accountId}/tokencraft-gateway@sha256:`) ||
      !/@sha256:[a-f0-9]{64}$/.test(image)) {
    throw new Error("Set CLOUDFLARE_ACCOUNT_ID and pass the pinned gateway image and full source revision");
  }

  if (gatewayRevision !== revision && (staging || compareRelease(gatewayRevision, revision) !== "reuse")) {
    throw new Error(staging ? "Use the same console and gateway revision for staging" :
      "Reuse a production gateway only when gateway image inputs are unchanged");
  }

  if (release?.source_revision !== revision || release.static_preview === true || release.launcher_api === true ||
      ![undefined, "/"].includes(release.api_origin)) {
    throw new Error("Build the same-origin hosted console from the gateway revision");
  }

  const privateUrl = URL.parse(identityOrigin ?? "");
  const issuer = URL.parse(identityIssuer ?? "");
  if (!/^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/i.test(identityService ?? "")) {
    throw new Error("Set TOKENCRAFT_CRAFT_IDENTITY_VPC_SERVICE_ID to the Craft Auth HTTPS VPC Service ID");
  }
  if (![privateUrl, issuer].every((url) =>
    url?.protocol === "https:" && !url.username && !url.password && !url.search && !url.hash
  ) || privateUrl.pathname !== "/" || !/^\/realms\/[^/]+$/.test(issuer.pathname)) {
    throw new Error("Set the private Craft Auth HTTPS origin and full public Craft ID issuer");
  }
  const portal = artcraftPortal ? new URL(artcraftPortal) : undefined;
  if (portal && (portal.protocol !== "https:" || portal.username || portal.password || portal.search ||
      portal.hash || portal.pathname !== "/auth/craft")) {
    throw new Error("Set the exact HTTPS ArtCraft account migration portal URL");
  }

  const consoleOrigin = staging ? stagingConsole(env.TOKENCRAFT_STAGING_CONSOLE_ORIGIN) : undefined;
  if (staging) {
    const origins = [consoleOrigin, issuer, privateUrl, ...(portal ? [portal] : [])];
    if (issuer.port || portal?.port || !origins.every(isStagingHost) ||
        new Set(origins.map((url) => url.hostname)).size !== origins.length) {
      throw new Error("Use distinct staging hostnames for TokenCraft, Craft ID and the private Craft Auth service");
    }
  } else if (issuer.href !== "https://auth.craft.ing/realms/artcraft" ||
      [issuer, privateUrl, portal].some(isStagingHost)) {
    throw new Error("Use production identity endpoints for a production Worker");
  }

  const providerPilot = env.TOKENCRAFT_PROVIDER_PILOT === "true";
  const artcraft = env.TOKENCRAFT_ARTCRAFT_INFERENCE === "true";
  const rehearsal = env.TOKENCRAFT_REHEARSAL_SCOPE;
  const databaseConnections = env.TOKENCRAFT_API_DATABASE_CONNECTIONS;
  const streamConcurrency = env.TOKENCRAFT_API_STREAM_CONCURRENCY;
  const providerConcurrency = env.TOKENCRAFT_PROVIDER_CONCURRENCY;
  const workflowConcurrency = env.TOKENCRAFT_WORKFLOW_CONCURRENCY;
  const replicas = cellReplicaConfig(env);
  if (databaseConnections && !/^(1[0-9]|2[0-4])$/.test(databaseConnections)) {
    throw new Error("TOKENCRAFT_API_DATABASE_CONNECTIONS must be an integer from 10 through 24");
  }
  if (streamConcurrency && (!/^[0-9]+$/.test(streamConcurrency)
    || Number(streamConcurrency) < 64 || Number(streamConcurrency) > 128)) {
    throw new Error("TOKENCRAFT_API_STREAM_CONCURRENCY must be an integer from 64 through 128");
  }
  if (providerConcurrency && !/^(?:[4-9]|[12][0-9]|3[0-2])$/.test(providerConcurrency)) {
    throw new Error("TOKENCRAFT_PROVIDER_CONCURRENCY must be an integer from 4 through 32");
  }
  if (workflowConcurrency && !/^(?:[1-9]|1[0-6])$/.test(workflowConcurrency)) {
    throw new Error("TOKENCRAFT_WORKFLOW_CONCURRENCY must be an integer from 1 through 16");
  }
  const connectors = providerPilot || artcraft;
  const stripe = stagesStripeCheckout(env.TOKENCRAFT_STRIPE_CHECKOUT);
  const walletServiceId = env.TOKENCRAFT_CRAFT_WALLET_VPC_SERVICE_ID || undefined;
  if (walletServiceId && !/^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/.test(walletServiceId)) {
    throw new Error("Set the Craft Wallet VPC service ID to the private service UUID");
  }
  if (staging && (connectors || rehearsal || stripe || walletServiceId || env.TOKENCRAFT_STORAGE_CRAFT_ORIGIN ||
      env.TOKENCRAFT_DISABLE_BYOK_AND_WORKFLOWS === "false")) {
    throw new Error("Disable live provider, billing, Storage Craft, BYOK, and Workflows integrations for auth staging");
  }
  const busyGateway = connectors || rehearsal || stripe;
  const workersDev = !staging || consoleOrigin.hostname.endsWith(".workers.dev");
  const disableByokAndWorkflows = env.TOKENCRAFT_DISABLE_BYOK_AND_WORKFLOWS !== "false";
  if (replicas?.workflows && (staging || (disableByokAndWorkflows && !rehearsal))) {
    throw new Error("Dedicated workflow replicas require Workflows enabled in the cell or scoped to a rehearsal");
  }
  if (rehearsal && !disableByokAndWorkflows) {
    throw new Error("Rehearsal requires global BYOK and Workflows to remain disabled");
  }
  const catalog = providerPilot
    ? JSON.stringify(JSON.parse(readFileSync(new URL("provider-pilot.json", import.meta.url), "utf8")))
    : undefined;
  const mcpClients = [{
    client_id: "tokencraft-codex",
    name: "Codex",
    redirect_uris: ["http://127.0.0.1:37653/callback"],
  }];

  return {
    name: staging ? stagingWorker : "tokencraft-console",
    account_id: accountId,
    main: fileURLToPath(new URL("production-worker.mjs", import.meta.url)),
    compatibility_date: "2026-12-02",
    compatibility_flags: ["enable_request_signal"],
    workers_dev: workersDev,
    preview_urls: false,
    ...(!workersDev && { routes: [{ pattern: consoleOrigin.hostname, custom_domain: true }] }),
    vars: {
      CONSOLE_ORIGIN: consoleOrigin?.origin ?? "https://tokencraft-console.brandon-396.workers.dev",
      ...(staging && { TOKENCRAFT_CLOUDFLARE_PROFILE: "staging" }),
      SOURCE_REVISION: gatewayRevision,
      TOKENCRAFT_GATEWAY_IMAGE: image,
      TOKENCRAFT_PROVIDER_CATALOG: catalog,
      TOKENCRAFT_ARTCRAFT_INFERENCE: artcraft ? "true" : undefined,
      TOKENCRAFT_STRIPE_CHECKOUT: stripe ? "paused" : undefined,
      TOKENCRAFT_CRAFT_IDENTITY_ORIGIN: privateUrl.origin,
      TOKENCRAFT_CRAFT_IDENTITY_ISSUER: issuer.href,
      TOKENCRAFT_CRAFT_IDENTITY_VPC_SERVICE_ID: identityService,
      TOKENCRAFT_ARTCRAFT_PORTAL_URL: portal?.href,
      TOKENCRAFT_DISABLE_BYOK_AND_WORKFLOWS: disableByokAndWorkflows ? "true" : undefined,
      ...(rehearsal && { TOKENCRAFT_REHEARSAL_SCOPE: rehearsal }),
      ...(databaseConnections && { TOKENCRAFT_API_DATABASE_CONNECTIONS: databaseConnections }),
      ...(streamConcurrency && { TOKENCRAFT_API_STREAM_CONCURRENCY: streamConcurrency }),
      ...(providerConcurrency && { TOKENCRAFT_PROVIDER_CONCURRENCY: providerConcurrency }),
      ...(workflowConcurrency && { TOKENCRAFT_WORKFLOW_CONCURRENCY: workflowConcurrency }),
      ...(replicas && {
        TOKENCRAFT_CELL_API_REPLICAS: String(replicas.apis),
        TOKENCRAFT_CELL_WORKER_REPLICAS: String(replicas.workers),
        ...(replicas.workflows && { TOKENCRAFT_CELL_WORKFLOW_REPLICAS: String(replicas.workflows) }),
        TOKENCRAFT_CELL_CONNECTION_BUDGET: String(replicas.writerBudget),
        TOKENCRAFT_WORKER_DATABASE_CONNECTIONS: String(replicas.workerPool),
      }),
      TOKENCRAFT_MCP_CLIENTS: JSON.stringify(mcpClients),
      TOKENCRAFT_STORAGE_CRAFT_ORIGIN: env.TOKENCRAFT_STORAGE_CRAFT_ORIGIN || undefined,
      TOKENCRAFT_CRAFT_WALLET_VPC_SERVICE_ID: walletServiceId ?? "",
    },
    vpc_services: [
      { binding: "TOKENCRAFT_CRAFT_IDENTITY_SERVICE", service_id: identityService },
      ...(walletServiceId ? [{ binding: "CRAFT_WALLET", service_id: walletServiceId }] : []),
    ],
    triggers: { crons: busyGateway || replicas ? ["* * * * *"] : [] },
    ...((busyGateway || staging || replicas) && { observability: { enabled: true, logs: { invocation_logs: false } } }),
    assets: {
      directory: fileURLToPath(assets),
      binding: "ASSETS",
      not_found_handling: "single-page-application",
      run_worker_first: [...gatewayRoutes, releaseManifestRoute],
    },
    durable_objects: { bindings: [
      { name: "GATEWAY", class_name: "Gateway" },
      { name: "PROVIDER_JOB_STATE", class_name: "ProviderJobState" },
    ] },
    migrations: [
      { tag: "gateway-v1", new_sqlite_classes: ["Gateway"] },
      { tag: "provider-pilot-v1", new_sqlite_classes: ["ProviderJobState"] },
    ],
    containers: [{
      class_name: "Gateway",
      scheduling_policy: "durable_object",
      images: { gateway: { image } },
    }],
  };
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href === import.meta.url) {
  const args = process.argv.slice(2);
  const staging = args[0] === "--staging";
  const [outputPath, image, revision, gatewayRevision] = staging ? args.slice(1) : args;
  if (!outputPath) throw new Error("Pass the Wrangler configuration output path");
  const release = JSON.parse(readFileSync(new URL("release.json", assets), "utf8"));
  const config = renderHostedConfig({ image, revision, gatewayRevision, staging }, process.env, release);
  writeFileSync(outputPath, JSON.stringify(config, null, 2) + "\n", { mode: 0o600 });
}
