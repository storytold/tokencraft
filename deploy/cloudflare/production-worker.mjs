import { DurableObject } from "cloudflare:workers";
import { gatewayRoutes } from "./production-routes.mjs";
import { gatewayDeployment, gatewayName, gatewayPort, journalHost, stagesStripeCheckout } from "./gateway-runtime.mjs";

export { ProviderJobState, ProviderStateOutbound } from "./provider-job-state.mjs";

async function gatewayInstance(env) {
  return env.GATEWAY.getByName(await gatewayName(env), { locationHint: "enam" });
}

const idleTimeoutMs = 60_000;
const retryAfterSeconds = 5;
const revisionHeader = "TokenCraft-Source-Revision";

function gatewayUnavailable() {
  return Response.json(
    { error: { code: "gateway_unavailable", message: "The gateway is starting or temporarily unavailable." } },
    { status: 503, headers: { "Cache-Control": "private, no-store", "Retry-After": String(retryAfterSeconds) } },
  );
}

export class Gateway extends DurableObject {
  startup;
  ready = false;
  revisionRetryAt = 0;

  rejectWrongRevision(response) {
    const revision = response.headers.get(revisionHeader);
    this.ready = false;
    this.revisionRetryAt = Date.now() + retryAfterSeconds * 1000;
    console.error({
      event: "tokencraft_gateway_revision_mismatch",
      release: this.env.SOURCE_REVISION,
      gateway_revision: /^[a-f0-9]{40}$/.test(revision ?? "") ? revision : null,
      http_status: response.status,
    });
    void response.body?.cancel().catch(() => {});
    throw new Error("TokenCraft gateway reported an unexpected source revision");
  }

  async start(container) {
    const { usesConnectors, entrypoint, processEnv } = await gatewayDeployment(this.env);
    if (usesConnectors) {
      await container.interceptOutboundHttp(journalHost, this.ctx.exports.ProviderStateOutbound);
    }
    if (!container.running) {
      container.start({
        image: container.images.gateway,
        instance: "basic",
        enableInternet: true,
        env: processEnv,
        entrypoint,
      });
    }
    const keepWarm = usesConnectors || stagesStripeCheckout(this.env.TOKENCRAFT_STRIPE_CHECKOUT);
    await container.setInactivityTimeout(keepWarm ? 90_000 : idleTimeoutMs);
    const port = container.getTcpPort(gatewayPort);
    const deadline = Date.now() + 45_000;
    while (container.running && Date.now() < deadline) {
      // A cold container may take time to bind its HTTP port.
      const probe = await port.fetch("http://container/ready", { signal: AbortSignal.timeout(1_500) }).catch(() => null);
      if (probe?.status === 200 && probe.headers.get(revisionHeader) !== this.env.SOURCE_REVISION) {
        this.rejectWrongRevision(probe);
      }
      void probe?.body?.cancel().catch(() => {});
      if (probe?.status === 200) return;
      await scheduler.wait(300);
    }
    throw new Error("TokenCraft container did not report release readiness");
  }

  async warm() {
    const container = this.ctx.container;
    if (container.running && Date.now() < this.revisionRetryAt) {
      throw new Error("TokenCraft gateway revision recheck is pending");
    }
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
      const response = await container.getTcpPort(gatewayPort).fetch(new Request(upstream, request));
      if (response.headers.get(revisionHeader) !== this.env.SOURCE_REVISION) {
        this.rejectWrongRevision(response);
      }
      return response;
    } catch {
      this.ready = false;
      return gatewayUnavailable();
    }
  }
}

export default {
  async scheduled(_event, env) {
    const usesConnectors = Boolean(env.TOKENCRAFT_PROVIDER_CATALOG || env.TOKENCRAFT_ARTCRAFT_INFERENCE);
    if (!usesConnectors && !stagesStripeCheckout(env.TOKENCRAFT_STRIPE_CHECKOUT)) return;
    const event = { event: "tokencraft_gateway_check", release: env.SOURCE_REVISION };
    const started = Date.now();
    let status = null;
    try {
      const { processEnv } = await gatewayDeployment(env);
      const instance = await gatewayInstance(env);
      const response = await instance.fetch(new Request(`${env.CONSOLE_ORIGIN}/internal/capacity`, {
        headers: { Authorization: `Bearer ${processEnv.TOKENCRAFT_CAPACITY_TOKEN}` },
        signal: AbortSignal.timeout(50_000),
      }));
      status = response.status;
      if (status !== 200 || response.headers.get(revisionHeader) !== env.SOURCE_REVISION) {
        void response.body?.cancel().catch(() => {});
        throw new Error("TokenCraft gateway is unavailable");
      }
      const capacity = await response.json().catch(() => null);
      if (capacity?.role !== "combined" || typeof capacity.ready !== "boolean" ||
          typeof capacity.checks?.ready !== "boolean") {
        throw new Error("TokenCraft gateway capacity response is invalid");
      }
      const checks = capacity.checks;
      const failed = ["database", "migrations", "worker", "artifact_storage"].filter(name => checks[name] !== "ready");
      if (!(checks.provider_worker === "ready" || (!usesConnectors && checks.provider_worker === "not_configured"))) {
        failed.push("provider_worker");
      }
      if (!capacity.ready || !checks.ready || failed.length) {
        event.failed_checks = failed;
        throw new Error("TokenCraft gateway dependencies are unavailable");
      }
      console.info({ ...event, outcome: "ready", http_status: status, elapsed_ms: Date.now() - started });
    } catch (error) {
      console.error({ ...event, outcome: "failed", http_status: status, elapsed_ms: Date.now() - started });
      throw error;
    }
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
    return gatewayInstance(env).then((instance) => instance.fetch(forwarded)).catch(gatewayUnavailable);
  },
};
