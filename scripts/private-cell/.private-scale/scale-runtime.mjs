import { readCellProfile, verifyCellWriter } from "./scale-profile.mjs";

const activeProfiles = new WeakMap();
export const journalOrigin = "http://tokencraft-provider-state.invalid";

export function activeCellProfile(env, now = Date.now()) {
  if (!activeProfiles.has(env)) {
    const scope = readCellProfile(env.TOKENCRAFT_SCALE_CELL_PROFILE, now);
    verifyCellWriter(scope, env.DATABASE_URL);
    const url = new URL(env.CONSOLE_ORIGIN);
    if (url.protocol !== "https:" || url.port || url.origin !== env.CONSOLE_ORIGIN ||
        !new RegExp(`^${scope.branch}\\.[a-z0-9-]+\\.workers\\.dev$`).test(url.hostname)) {
      throw new Error("Expected the dedicated private scale Worker origin");
    }
    activeProfiles.set(env, { scope, expires: Math.min(...scope.scopes.map((tenant) => Date.parse(tenant.expires_at))) });
  }
  const { scope, expires } = activeProfiles.get(env);
  if (now >= expires) throw new Error("The synthetic scale cell has expired");
  return scope;
}

export function privateGatewayRuntime(env, role, workerLanes) {
  activeCellProfile(env);
  if (!["api", "worker", "combined"].includes(role) ||
      (role === "worker" && !["requests", "workflows"].includes(workerLanes))) {
    throw new Error("Expected isolated API, request worker, or workflow worker");
  }
  const session = env.SESSION_SECRET;
  const payload = env.TOKENCRAFT_DEMO_PAYLOAD_KEY;
  if (![session, payload].every((secret) => /^[0-9a-f]{64}$/.test(secret ?? "")) || session === payload) {
    throw new Error("Expected distinct, private cell session and payload secrets");
  }
  const internal = env.TOKENCRAFT_CAPACITY_TOKEN;
  if (!/^[0-9a-f]{64}$/.test(internal ?? "") || [session, payload].includes(internal)) {
    throw new Error("Expected an independent internal probe credential");
  }
  return {
    usesConnectors: true,
    entrypoint: ["/usr/local/bin/node", "/opt/tokencraft/scale-entrypoint.mjs"],
    processEnv: {
      FOUNDATION_ENV: "production",
      API_GATEWAY_PORT: "4000",
      TOKENCRAFT_LISTEN_IP: "0.0.0.0",
      APP_BASE_URL: env.CONSOLE_ORIGIN,
      COOKIE_SECURE: "true",
      DATABASE_URL: env.DATABASE_URL,
      SESSION_SECRET: session,
      TOKENCRAFT_DEMO_PAYLOAD_KEY: payload,
      TOKENCRAFT_PROCESS_ROLE: role,
      TOKENCRAFT_CAPACITY_TOKEN: internal,
      ...(workerLanes && { TOKENCRAFT_WORKER_LANES: workerLanes }),
      TOKENCRAFT_SCALE_CELL_PROFILE: env.TOKENCRAFT_SCALE_CELL_PROFILE,
      TOKENCRAFT_QUEUE_STATE_ORIGIN: journalOrigin,
      TOKENCRAFT_API_DATABASE_CONNECTIONS: env.TOKENCRAFT_API_DATABASE_CONNECTIONS,
      ...(role === "worker" && {
        TOKENCRAFT_WORKER_DATABASE_CONNECTIONS: env.TOKENCRAFT_WORKER_DATABASE_CONNECTIONS,
      }),
      TOKENCRAFT_API_STREAM_CONCURRENCY: env.TOKENCRAFT_API_STREAM_CONCURRENCY,
      TOKENCRAFT_PROVIDER_CONCURRENCY: env.TOKENCRAFT_PROVIDER_CONCURRENCY,
      TOKENCRAFT_WORKFLOW_CONCURRENCY: env.TOKENCRAFT_WORKFLOW_CONCURRENCY,
    },
  };
}

/** Fixed telemetry categories only. Never use client metadata for authorization. */
export function trialApplicationName(role, lanes) {
  if (lanes === undefined && role === "api") return "tc_fixture_api";
  if (lanes === undefined && role === "combined") return "tc_fixture_combined";
  if (role === "worker" && lanes === "requests") return "tc_fixture_requests";
  if (role === "worker" && lanes === "workflows") return "tc_fixture_workflows";
  throw new Error("Invalid private cell process role or worker lanes");
}
