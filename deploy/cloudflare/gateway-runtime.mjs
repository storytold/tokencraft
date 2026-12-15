export const gatewayPort = 4000;
export const journalHost = "tokencraft-provider-state.invalid";

export const stripeCheckoutSecrets = [
  "TOKENCRAFT_CHECKOUT_DATABASE_URL",
  "TOKENCRAFT_STRIPE_LIVE_KEY",
  "TOKENCRAFT_STRIPE_ACCOUNT_ID",
  "TOKENCRAFT_STRIPE_WEBHOOK_SECRET",
];

export function stagesStripeCheckout(mode) {
  if (mode === "paused") return true;
  if (mode === undefined || mode === "off") return false;
  throw new Error("Unknown Cloudflare Stripe checkout setting");
}

function storageCraftRuntime(env) {
  const origin = env.TOKENCRAFT_STORAGE_CRAFT_ORIGIN;
  if (!origin) return {};
  const secret = env.TOKENCRAFT_STORAGE_CRAFT_APP_SECRET;
  const accessId = env.TOKENCRAFT_STORAGE_CRAFT_ACCESS_CLIENT_ID;
  const accessSecret = env.TOKENCRAFT_STORAGE_CRAFT_ACCESS_CLIENT_SECRET;
  if (!secret) throw new Error("Storage Craft app secret is missing");
  if (Boolean(accessId) !== Boolean(accessSecret)) throw new Error("Provide both Storage Craft Access bindings");
  return {
    TOKENCRAFT_STORAGE_CRAFT_ORIGIN: origin,
    TOKENCRAFT_STORAGE_CRAFT_APP_SECRET: secret,
    ...(accessId && {
      TOKENCRAFT_STORAGE_CRAFT_ACCESS_CLIENT_ID: accessId,
      TOKENCRAFT_STORAGE_CRAFT_ACCESS_CLIENT_SECRET: accessSecret,
    }),
  };
}

function managedStorageRuntime(env) {
  const origin = env.TOKENCRAFT_MANAGED_STORAGE_ORIGIN;
  if (!origin) return {};
  const secret = env.TOKENCRAFT_MANAGED_STORAGE_SECRET;
  if (!secret) throw new Error("StorageCraft managed storage secret is missing");
  return {
    TOKENCRAFT_MANAGED_STORAGE_ORIGIN: origin,
    TOKENCRAFT_MANAGED_STORAGE_SECRET: secret,
    ...(env.TOKENCRAFT_MANAGED_STORAGE_WRITES && {
      TOKENCRAFT_MANAGED_STORAGE_WRITES: env.TOKENCRAFT_MANAGED_STORAGE_WRITES,
    }),
  };
}

function stripeRuntime(env) {
  if (!stagesStripeCheckout(env.TOKENCRAFT_STRIPE_CHECKOUT)) return {};
  const secrets = {};
  for (const key of stripeCheckoutSecrets) {
    if (!env[key]?.trim()) throw new Error(`Missing Stripe checkout Worker binding: ${key}`);
    secrets[key] = env[key];
  }
  return {
    ...secrets,
    TOKENCRAFT_ENABLE_MANAGED_CREDITS: "true",
    TOKENCRAFT_CHECKOUT_PROCESSOR: "stripe_live",
    TOKENCRAFT_PAUSE_NEW_CHECKOUTS: "true",
  };
}

export function gatewayRuntime(env) {
  const { DATABASE_URL, SESSION_SECRET, TOKENCRAFT_DEMO_PAYLOAD_KEY, CONSOLE_ORIGIN } = env;
  const catalog = env.TOKENCRAFT_PROVIDER_CATALOG;
  const artcraft = env.TOKENCRAFT_ARTCRAFT_INFERENCE;
  const usesConnectors = Boolean(catalog || artcraft);
  if (!DATABASE_URL || !SESSION_SECRET || !TOKENCRAFT_DEMO_PAYLOAD_KEY || !CONSOLE_ORIGIN) {
    throw new Error("TokenCraft gateway settings are missing");
  }
  if (catalog && !env.FAL_KEY?.trim()) throw new Error("fal Worker secret is missing");
  if (artcraft && !env.TOKENCRAFT_PROVIDER_CREDENTIAL_KEY) {
    throw new Error("TokenCraft provider credential key is missing");
  }
  return {
    usesConnectors,
    entrypoint: usesConnectors ? ["/usr/local/bin/node", "/opt/tokencraft/provider-pilot.mjs"] : [
      "/bin/sh", "-ec",
      'umask 077; printf \'%s\\n\' \'{"version":1,"offers":[]}\' > "$TOKENCRAFT_CORE_CATALOG"; exec /usr/local/bin/api-gateway',
    ],
    processEnv: {
      FOUNDATION_ENV: "production",
      API_GATEWAY_PORT: String(gatewayPort),
      TOKENCRAFT_LISTEN_IP: "0.0.0.0",
      TOKENCRAFT_PROCESS_ROLE: "combined",
      TOKENCRAFT_CORE_CATALOG: "/tmp/tokencraft-catalog.json",
      APP_BASE_URL: CONSOLE_ORIGIN,
      COOKIE_SECURE: "true",
      DATABASE_URL,
      SESSION_SECRET,
      TOKENCRAFT_DEMO_PAYLOAD_KEY,
      ...(env.TOKENCRAFT_MCP_CLIENTS && {
        TOKENCRAFT_MCP_ORIGIN: CONSOLE_ORIGIN,
        TOKENCRAFT_MCP_CLIENTS: env.TOKENCRAFT_MCP_CLIENTS,
      }),
      ...stripeRuntime(env),
      ...storageCraftRuntime(env),
      ...managedStorageRuntime(env),
      ...(env.TOKENCRAFT_DISABLE_BYOK_AND_WORKFLOWS === "true" && {
        TOKENCRAFT_DISABLE_BYOK_AND_WORKFLOWS: "true",
      }),
      ...(usesConnectors && { TOKENCRAFT_QUEUE_STATE_ORIGIN: `http://${journalHost}` }),
      ...(catalog && { FAL_KEY: env.FAL_KEY, TOKENCRAFT_PROVIDER_CATALOG: catalog }),
      ...(artcraft && {
        TOKENCRAFT_ARTCRAFT_INFERENCE: artcraft,
        TOKENCRAFT_PROVIDER_CREDENTIAL_KEY: env.TOKENCRAFT_PROVIDER_CREDENTIAL_KEY,
      }),
      ...(env.TOKENCRAFT_ARTCRAFT_CLIENT_SECRET && {
        TOKENCRAFT_ARTCRAFT_ISSUER: env.TOKENCRAFT_ARTCRAFT_ISSUER,
        TOKENCRAFT_ARTCRAFT_CLIENT_ID: env.TOKENCRAFT_ARTCRAFT_CLIENT_ID,
        TOKENCRAFT_ARTCRAFT_CLIENT_SECRET: env.TOKENCRAFT_ARTCRAFT_CLIENT_SECRET,
      }),
    },
  };
}

const deployments = new WeakMap();

export function gatewayDeployment(env) {
  // Bindings are immutable within a Worker version. Share cold computation within an isolate.
  if (!deployments.has(env)) deployments.set(env, deploymentForRuntime(env));
  return deployments.get(env);
}

export async function gatewayName(env) {
  return (await gatewayDeployment(env)).name;
}

function hex(bytes) {
  return Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
}

async function deploymentForRuntime(env) {
  const runtime = gatewayRuntime(env);
  if (!env.TOKENCRAFT_GATEWAY_IMAGE || !env.SOURCE_REVISION) {
    throw new Error("TokenCraft gateway release identity is missing");
  }
  // Keep secret values and unkeyed fingerprints out of the visible instance name.
  const encoder = new TextEncoder();
  const key = await crypto.subtle.importKey("raw", encoder.encode(env.SESSION_SECRET),
    { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
  if (runtime.usesConnectors || stagesStripeCheckout(env.TOKENCRAFT_STRIPE_CHECKOUT)) {
    const probe = encoder.encode(JSON.stringify(["tokencraft/cloudflare-capacity/v1", env.CONSOLE_ORIGIN]));
    const token = await crypto.subtle.sign("HMAC", key, probe);
    runtime.processEnv.TOKENCRAFT_CAPACITY_TOKEN = hex(new Uint8Array(token));
  }
  const identity = encoder.encode(JSON.stringify([
    "tokencraft/cloudflare-gateway/v1", env.SOURCE_REVISION, env.TOKENCRAFT_GATEWAY_IMAGE, runtime,
  ]));
  const signature = await crypto.subtle.sign("HMAC", key, identity);
  return { ...runtime, name: `gateway-${hex(new Uint8Array(signature, 0, 16))}` };
}
