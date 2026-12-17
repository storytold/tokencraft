export const gatewayPort = 4000;
export const journalHost = "tokencraft-provider-state.invalid";
export const walletHost = "tokencraft-wallet.invalid";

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

const legacyProofSettings = [
  "GITHUB_CLIENT_ID",
  "GITHUB_CLIENT_SECRET",
  "TOKENCRAFT_LEGACY_GOOGLE_CLIENT_ID",
  "TOKENCRAFT_LEGACY_GOOGLE_CLIENT_SECRET",
  "TOKENCRAFT_ARTCRAFT_PORTAL_URL",
];

function craftAuthPrivateOrigin(origin) {
  const target = new URL(origin);
  if (target.protocol !== "https:" || target.username || target.password ||
      target.pathname !== "/" || target.search || target.hash) {
    throw new Error("The Craft Auth VPC target must be an exact HTTPS origin");
  }
  return target;
}

function identityRuntime(env) {
  const {
    TOKENCRAFT_CRAFT_IDENTITY_ORIGIN: origin, TOKENCRAFT_CRAFT_IDENTITY_ISSUER: issuer,
    TOKENCRAFT_CRAFT_IDENTITY_SECRET: secret, TOKENCRAFT_CRAFT_IDENTITY_SERVICE: service,
    TOKENCRAFT_CRAFT_IDENTITY_VPC_SERVICE_ID: serviceId,
  } = env;
  if (!origin || !issuer || !/^[A-Za-z0-9_-]{43}$/.test(secret ?? "") || !service?.fetch || !serviceId) {
    throw new Error("TokenCraft Craft Auth VPC binding and identity settings are incomplete");
  }
  const target = craftAuthPrivateOrigin(origin);
  return {
    // The container uses the intercepted HTTPS hostname on the standard port.
    // The Worker addresses the private service using its configured origin and port.
    TOKENCRAFT_CRAFT_IDENTITY_ORIGIN: `https://${target.hostname}`,
    TOKENCRAFT_CRAFT_IDENTITY_ISSUER: issuer,
    TOKENCRAFT_CRAFT_IDENTITY_SECRET: secret,
    TOKENCRAFT_CRAFT_IDENTITY_CA_FILE: "/etc/cloudflare/certs/cloudflare-containers-ca.crt",
    ...Object.fromEntries(legacyProofSettings.flatMap((name) => env[name] ? [[name, env[name]]] : [])),
  };
}

const craftAuthRoutes = new Set([
  "browser/options", "browser/start", "browser/finish",
  "account-links", "account-links/status",
  "provisioning/begin", "provisioning/cancel", "provisioning/complete",
  "sessions/issue", "sessions/check", "sessions/revoke",
]);

export function forwardCraftAuth(env, request) {
  const target = craftAuthPrivateOrigin(env.TOKENCRAFT_CRAFT_IDENTITY_ORIGIN);
  const requested = new URL(request.url);
  const prefix = "/v1/products/tokencraft/";
  if (request.method !== "POST" || requested.origin !== `https://${target.hostname}`
      || requested.search || !requested.pathname.startsWith(prefix)
      || !craftAuthRoutes.has(requested.pathname.slice(prefix.length))) {
    return new Response(null, { status: 403, headers: { "Cache-Control": "no-store" } });
  }
  target.pathname = requested.pathname;
  return env.TOKENCRAFT_CRAFT_IDENTITY_SERVICE.fetch(target, {
    method: "POST",
    headers: {
      Authorization: request.headers.get("Authorization") ?? "",
      "Content-Type": "application/json",
    },
    body: request.body,
    signal: request.signal,
    redirect: "error",
    cache: "no-store",
  });
}

export function gatewayRuntime(env) {
  const { DATABASE_URL, SESSION_SECRET, TOKENCRAFT_DEMO_PAYLOAD_KEY, CONSOLE_ORIGIN } = env;
  const catalog = env.TOKENCRAFT_PROVIDER_CATALOG;
  const artcraft = env.TOKENCRAFT_ARTCRAFT_INFERENCE;
  const usesConnectors = Boolean(catalog || artcraft);
  const walletServiceId = env.TOKENCRAFT_CRAFT_WALLET_VPC_SERVICE_ID;
  if (walletServiceId && (!env.CRAFT_WALLET?.fetch ||
      !/^[A-Za-z0-9_-]{43}$/.test(env.TOKENCRAFT_CRAFT_WALLET_KEY ?? ""))) {
    throw new Error("Craft Wallet read-only billing requires the private binding and app key");
  }
  const staging = env.TOKENCRAFT_CLOUDFLARE_PROFILE === "staging";
  const brokered = staging || Boolean(env.TOKENCRAFT_CRAFT_IDENTITY_ORIGIN ||
    env.TOKENCRAFT_CRAFT_IDENTITY_ISSUER || env.TOKENCRAFT_CRAFT_IDENTITY_VPC_SERVICE_ID);
  if (!DATABASE_URL || !SESSION_SECRET || !TOKENCRAFT_DEMO_PAYLOAD_KEY || !CONSOLE_ORIGIN) {
    throw new Error("TokenCraft gateway settings are missing");
  }
  if (staging && (usesConnectors || walletServiceId || stagesStripeCheckout(env.TOKENCRAFT_STRIPE_CHECKOUT) ||
      env.TOKENCRAFT_STORAGE_CRAFT_ORIGIN || env.TOKENCRAFT_DISABLE_BYOK_AND_WORKFLOWS !== "true")) {
    throw new Error("Disable live provider, billing, Storage Craft, BYOK, and Workflows integrations for auth staging");
  }
  if (catalog && !env.FAL_KEY?.trim()) throw new Error("fal Worker secret is missing");
  if (artcraft && !env.TOKENCRAFT_PROVIDER_CREDENTIAL_KEY) {
    throw new Error("TokenCraft provider credential key is missing");
  }
  return {
    usesConnectors,
    walletServiceId,
    entrypoint: usesConnectors ? ["/usr/local/bin/node", "/opt/tokencraft/provider-pilot.mjs"] : [
      "/bin/sh", "-ec",
      'umask 077; printf \'%s\\n\' \'{"version":1,"offers":[]}\' > "$TOKENCRAFT_CORE_CATALOG"; exec /usr/local/bin/api-gateway',
    ],
    processEnv: {
      FOUNDATION_ENV: staging ? "staging" : "production",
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
      ...(walletServiceId && {
        TOKENCRAFT_CRAFT_WALLET_ORIGIN: `http://${walletHost}`,
        TOKENCRAFT_CRAFT_WALLET_KEY: env.TOKENCRAFT_CRAFT_WALLET_KEY,
        TOKENCRAFT_CRAFT_WALLET_READ_ONLY: "true",
      }),
      ...(brokered ? identityRuntime(env) : env.TOKENCRAFT_ARTCRAFT_CLIENT_SECRET ? {
        TOKENCRAFT_ARTCRAFT_ISSUER: env.TOKENCRAFT_ARTCRAFT_ISSUER,
        TOKENCRAFT_ARTCRAFT_CLIENT_ID: env.TOKENCRAFT_ARTCRAFT_CLIENT_ID,
        TOKENCRAFT_ARTCRAFT_CLIENT_SECRET: env.TOKENCRAFT_ARTCRAFT_CLIENT_SECRET,
      } : {}),
      ...(env.TOKENCRAFT_DISABLE_BYOK_AND_WORKFLOWS === "true" && {
        TOKENCRAFT_DISABLE_BYOK_AND_WORKFLOWS: "true",
      }),
      ...(usesConnectors && { TOKENCRAFT_QUEUE_STATE_ORIGIN: `http://${journalHost}` }),
      ...(catalog && { FAL_KEY: env.FAL_KEY, TOKENCRAFT_PROVIDER_CATALOG: catalog }),
      ...(artcraft && {
        TOKENCRAFT_ARTCRAFT_INFERENCE: artcraft,
        TOKENCRAFT_PROVIDER_CREDENTIAL_KEY: env.TOKENCRAFT_PROVIDER_CREDENTIAL_KEY,
      }),
    },
  };
}

const names = new WeakMap();

export function gatewayName(env) {
  // Bindings are immutable within a Worker version. Share cold computation within an isolate.
  if (!names.has(env)) names.set(env, nameForRuntime(env));
  return names.get(env);
}

async function nameForRuntime(env) {
  const runtime = gatewayRuntime(env);
  if (!env.TOKENCRAFT_GATEWAY_IMAGE || !env.SOURCE_REVISION) {
    throw new Error("TokenCraft gateway release identity is missing");
  }
  // Keep secret values and unkeyed fingerprints out of the visible instance name.
  const encoder = new TextEncoder();
  const key = await crypto.subtle.importKey("raw", encoder.encode(env.SESSION_SECRET),
    { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
  const identity = encoder.encode(JSON.stringify([
    "tokencraft/cloudflare-gateway/v1", env.SOURCE_REVISION, env.TOKENCRAFT_GATEWAY_IMAGE,
    env.TOKENCRAFT_CRAFT_IDENTITY_VPC_SERVICE_ID, env.TOKENCRAFT_CRAFT_IDENTITY_ORIGIN, runtime,
  ]));
  const signature = await crypto.subtle.sign("HMAC", key, identity);
  const digest = Array.from(new Uint8Array(signature, 0, 16), (byte) => byte.toString(16).padStart(2, "0")).join("");
  return `gateway-${digest}`;
}
