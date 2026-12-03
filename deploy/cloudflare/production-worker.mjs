import { DurableObject, WorkerEntrypoint } from "cloudflare:workers";
import { gatewayRoutes } from "./production-routes.mjs";
import { journalHost } from "./provider-job-state.mjs";

export { ProviderJobState, ProviderStateOutbound } from "./provider-job-state.mjs";

function gatewayInstance(env) {
  return env.GATEWAY.getByName(`gateway-${env.WORKER_VERSION.id}`, { locationHint: "enam" });
}

const gatewayPort = 4000;
const idleTimeoutMs = 60_000;

function gatewayUnavailable() {
  return Response.json(
    { error: { code: "gateway_unavailable", message: "The gateway is starting or temporarily unavailable." } },
    { status: 503, headers: { "Cache-Control": "private, no-store", "Retry-After": "5" } },
  );
}

const legacyProofSettings = [
  "GITHUB_CLIENT_ID",
  "GITHUB_CLIENT_SECRET",
  "TOKENCRAFT_LEGACY_GOOGLE_CLIENT_ID",
  "TOKENCRAFT_LEGACY_GOOGLE_CLIENT_SECRET",
  "TOKENCRAFT_ARTCRAFT_PORTAL_URL",
];

export class BingoOutbound extends WorkerEntrypoint {
  fetch(request) {
    const target = new URL(this.env.TOKENCRAFT_CRAFT_IDENTITY_ORIGIN);
    const requested = new URL(request.url);
    if (request.method !== "POST" || requested.origin !== `https://${target.hostname}` ||
        requested.search || !requested.pathname.startsWith("/v1/products/tokencraft/")) {
      return new Response(null, { status: 403, headers: { "Cache-Control": "no-store" } });
    }
    target.pathname = requested.pathname;
    return this.env.TOKENCRAFT_CRAFT_IDENTITY_SERVICE.fetch(target, {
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
}

export class Gateway extends DurableObject {
  startup;
  ready = false;

  async configureIdentity(container) {
    const {
      TOKENCRAFT_CRAFT_IDENTITY_ORIGIN: origin, TOKENCRAFT_CRAFT_IDENTITY_ISSUER: issuer,
      TOKENCRAFT_CRAFT_IDENTITY_SECRET: secret, TOKENCRAFT_CRAFT_IDENTITY_SERVICE: service,
    } = this.env;
    if (!origin || !issuer || !/^[A-Za-z0-9_-]{43}$/.test(secret ?? "") || !service) {
      throw new Error("TokenCraft Bingo VPC binding and identity settings are incomplete");
    }
    const bingo = new URL(origin);
    await container.interceptOutboundHttps(bingo.hostname, this.ctx.exports.BingoOutbound);
    return {
      TOKENCRAFT_CRAFT_IDENTITY_ORIGIN: `https://${bingo.hostname}`,
      TOKENCRAFT_CRAFT_IDENTITY_ISSUER: issuer,
      TOKENCRAFT_CRAFT_IDENTITY_SECRET: secret,
      TOKENCRAFT_CRAFT_IDENTITY_CA_FILE: "/etc/cloudflare/certs/cloudflare-containers-ca.crt",
      ...Object.fromEntries(legacyProofSettings.flatMap((name) => this.env[name] ? [[name, this.env[name]]] : [])),
    };
  }

  async start(container) {
    const catalog = this.env.TOKENCRAFT_PROVIDER_CATALOG;
    if (!container.running) {
      let pilotEnv = {};
      if (catalog) {
        if (!this.env.FAL_KEY?.trim()) throw new Error("fal Worker secret is missing");
        await container.interceptOutboundHttp(journalHost, this.ctx.exports.ProviderStateOutbound);
        pilotEnv = {
          FAL_KEY: this.env.FAL_KEY,
          TOKENCRAFT_PROVIDER_CATALOG: catalog,
          TOKENCRAFT_QUEUE_STATE_ORIGIN: `http://${journalHost}`,
        };
      }
      const { DATABASE_URL, SESSION_SECRET, TOKENCRAFT_DEMO_PAYLOAD_KEY, CONSOLE_ORIGIN } = this.env;
      if (!DATABASE_URL || !SESSION_SECRET || !TOKENCRAFT_DEMO_PAYLOAD_KEY) {
        throw new Error("TokenCraft gateway secrets are missing");
      }
      const identity = await this.configureIdentity(container);
      container.start({
        image: container.images.gateway,
        instance: "basic",
        enableInternet: true,
        env: {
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
          ...identity,
          ...pilotEnv,
        },
        entrypoint: catalog ? ["/usr/local/bin/node", "/opt/tokencraft/provider-pilot.mjs"] : [
          "/bin/sh", "-ec",
          'umask 077; printf \'%s\\n\' \'{"version":1,"offers":[]}\' > "$TOKENCRAFT_CORE_CATALOG"; exec /usr/local/bin/api-gateway',
        ],
      });
    }
    await container.setInactivityTimeout(catalog ? 90_000 : idleTimeoutMs);
    const port = container.getTcpPort(gatewayPort);
    const deadline = Date.now() + 45_000;
    while (Date.now() < deadline) {
      try {
        const ready = await port.fetch("http://container/ready", { signal: AbortSignal.timeout(1_500) });
        const healthy = ready.ok && ready.headers.get("TokenCraft-Source-Revision") === this.env.SOURCE_REVISION;
        await ready.body?.cancel();
        if (healthy) return;
      } catch {
        // A cold container may take time to bind its HTTP port.
      }
      await scheduler.wait(300);
    }
    throw new Error("TokenCraft container did not report release readiness");
  }

  async warm() {
    const container = this.ctx.container;
    if (!this.startup && (!container.running || !this.ready)) {
      this.ready = false;
      this.startup = this.start(container).then(() => {
        this.ready = true;
      }).catch((error) => {
        console.error("TokenCraft container startup failed", { release: this.env.SOURCE_REVISION });
        throw error;
      }).finally(() => {
        this.startup = undefined;
      });
    }
    await this.startup;
  }

  async fetch(request) {
    try {
      await this.warm();
      const container = this.ctx.container;
      const { pathname, search } = new URL(request.url);
      const upstream = new URL("http://container");
      upstream.pathname = pathname;
      upstream.search = search;
      return await container.getTcpPort(gatewayPort).fetch(new Request(upstream, request));
    } catch {
      return gatewayUnavailable();
    }
  }
}

export default {
  async scheduled(_event, env) {
    if (!env.TOKENCRAFT_PROVIDER_CATALOG) return;
    const response = await gatewayInstance(env).fetch(new Request(`${env.CONSOLE_ORIGIN}/ready`));
    await response.body?.cancel();
    if (!response.ok) throw new Error("TokenCraft fal gateway is unavailable");
  },

  fetch(request, env) {
    const url = new URL(request.url);
    // Static Assets uses the same route list for run_worker_first.
    const isGatewayRoute = gatewayRoutes.some((path) =>
      path.endsWith("*") ? url.pathname.startsWith(path.slice(0, -1)) : url.pathname === path);
    if (!isGatewayRoute) return env.ASSETS.fetch(request);

    const headers = new Headers(request.headers);
    const verifiedIp = headers.get("CF-Connecting-IP");
    headers.delete("Forwarded");
    headers.delete("X-Forwarded-For");
    if (verifiedIp && !verifiedIp.includes(",")) headers.set("X-Forwarded-For", verifiedIp);
    headers.set("X-Forwarded-Proto", "https");
    headers.set("X-Forwarded-Host", url.host);
    const forwarded = new Request(request, { headers, redirect: "manual" });
    return gatewayInstance(env).fetch(forwarded).catch(gatewayUnavailable);
  },
};
