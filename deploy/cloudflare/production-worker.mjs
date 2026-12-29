import { DurableObject, WorkerEntrypoint } from "cloudflare:workers";
import { gatewayRoutes, releaseManifest, releaseManifestRoute } from "./production-routes.mjs";
import { craftAuthHost, forwardCraftAuth, gatewayName, gatewayPort, gatewayRuntime, journalHost, stagesStripeCheckout, walletHost } from "./gateway-runtime.mjs";
import { gatewayReplicaProcess, gatewayReplicaPool, replicaProbePath, replicaWarmPath } from "./gateway-replicas.mjs";
import { forwardWalletRead } from "./wallet-outbound.mjs";

export { ProviderJobState, ProviderStateOutbound } from "./provider-job-state.mjs";

export class WalletOutbound extends WorkerEntrypoint {
  fetch(request) {
    return forwardWalletRead(request, this.env.CRAFT_WALLET, this.env.TOKENCRAFT_CRAFT_WALLET_KEY);
  }
}

async function gatewayInstance(env) {
  return env.GATEWAY.getByName(await gatewayName(env), { locationHint: "enam" });
}

const idleTimeoutMs = 60_000;

function gatewayUnavailable() {
  return Response.json(
    { error: { code: "gateway_unavailable", message: "The gateway is starting or temporarily unavailable." } },
    { status: 503, headers: { "Cache-Control": "private, no-store", "Retry-After": "5" } },
  );
}

export class CraftAuthOutbound extends WorkerEntrypoint {
  async fetch(request) {
    try {
      const response = await forwardCraftAuth(this.env, request);
      if (response.status >= 500) console.error("Craft Auth VPC service returned an error", { status: response.status });
      return response;
    } catch {
      console.error("Craft Auth VPC service request failed");
      return new Response(null, { status: 503, headers: { "Cache-Control": "no-store" } });
    }
  }
}

export class Gateway extends DurableObject {
  startup;
  ready = false;
  nextWorkerRefresh = 0;

  // A worker that is busy polling PostgreSQL can still look inactive to its
  // Durable Object. Cover delayed cron ticks while this API is serving traffic.
  // Rate-limit per API object, never per request or edge isolate.
  refreshWorkers() {
    const now = Date.now();
    if (now < this.nextWorkerRefresh) return;
    const pool = gatewayReplicaPool(this.env);
    if (!pool) return;
    this.nextWorkerRefresh = now + 30_000;
    this.ctx.waitUntil(pool.warmWorkers().catch(() => {
      console.warn("TokenCraft worker readiness refresh failed");
    }));
  }

  async start(container) {
    const { role, workerLanes } = gatewayReplicaProcess(this.ctx.id.name);
    const { usesConnectors, walletServiceId, entrypoint, processEnv } = gatewayRuntime(this.env, role, workerLanes);
    if (usesConnectors) {
      await container.interceptOutboundHttp(journalHost, this.ctx.exports.ProviderStateOutbound);
    }
    if (walletServiceId) {
      await container.interceptOutboundHttp(walletHost, this.ctx.exports.WalletOutbound);
    }
    if (!container.running) {
      if (processEnv.TOKENCRAFT_CRAFT_IDENTITY_ORIGIN) {
        await container.interceptOutboundHttp(craftAuthHost, this.ctx.exports.CraftAuthOutbound);
      }
      container.start({
        image: container.images.gateway,
        instance: "basic",
        enableInternet: true,
        env: processEnv,
        entrypoint,
      });
    }
    const keepWarm = usesConnectors || stagesStripeCheckout(this.env.TOKENCRAFT_STRIPE_CHECKOUT);
    await container.setInactivityTimeout(role === "combined" ? (keepWarm ? 90_000 : idleTimeoutMs) : 120_000);
    const deadline = Date.now() + 45_000;
    while (Date.now() < deadline) {
      if (await this.checkReady(container)) return;
      await scheduler.wait(300);
    }
    throw new Error("TokenCraft container did not report release readiness");
  }

  async checkReady(container, timeout = 1_500) {
    try {
      const response = await container.getTcpPort(gatewayPort).fetch("http://container/ready", {
        signal: AbortSignal.timeout(timeout),
      });
      const ready = response.ok && response.headers.get("TokenCraft-Source-Revision") === this.env.SOURCE_REVISION;
      await response.body?.cancel();
      return ready;
    } catch {
      return false;
    }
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
      const container = this.ctx.container;
      const { pathname, search } = new URL(request.url);
      if (pathname === replicaWarmPath) await this.warm();
      if (pathname === replicaProbePath || pathname === replicaWarmPath) {
        const ready = container.running && await this.checkReady(container, 800);
        return new Response(null, { status: ready ? 204 : 503 });
      }
      const { role } = gatewayReplicaProcess(this.ctx.id.name);
      if (role === "worker") return new Response(null, { status: 404 });
      if (role === "combined") await this.warm();
      if (role === "api") this.refreshWorkers();
      if (!container.running) return gatewayUnavailable();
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
    const pool = gatewayReplicaPool(env);
    if (pool) {
      const { apisReady, workersReady, workflowsReady } = await pool.warm();
      if (!apisReady || !workersReady || workflowsReady === 0) {
        throw new Error("A TokenCraft cell role has no ready replicas");
      }
      return;
    }
    if (!env.TOKENCRAFT_PROVIDER_CATALOG && !env.TOKENCRAFT_ARTCRAFT_INFERENCE && !env.TOKENCRAFT_REHEARSAL_SCOPE &&
        !stagesStripeCheckout(env.TOKENCRAFT_STRIPE_CHECKOUT)) return;
    const instance = await gatewayInstance(env);
    const response = await instance.fetch(new Request(`${env.CONSOLE_ORIGIN}/ready`));
    await response.body?.cancel();
    if (!response.ok) throw new Error("TokenCraft gateway is unavailable");
  },

  async fetch(request, env, ctx) {
    const url = new URL(request.url);
    if (url.pathname === releaseManifestRoute) return releaseManifest(env.ASSETS, request);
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
    try {
      const pool = gatewayReplicaPool(env);
      if (pool) return await pool.forward(forwarded, ctx) ?? gatewayUnavailable();
      const instance = await gatewayInstance(env);
      return await instance.fetch(forwarded);
    } catch {
      return gatewayUnavailable();
    }
  },
};
