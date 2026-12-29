import { DurableObject, WorkerEntrypoint } from "cloudflare:workers";
import { journalHost } from "./gateway-runtime.mjs";
// At one 512 px square per attempt, fal's listed $0.003/MP is at most $3 here.
// Charge every attempt to the allowance before I/O, including known rejections and retries.
const maxFalAttempts = 1000;
const maxFalChatAttempts = 100;
const budgetKey = "fal:submission-attempts";

export class ProviderStateOutbound extends WorkerEntrypoint {
  async fetch(request) {
    const url = new URL(request.url);
    if (url.origin !== `http://${journalHost}`) return reply(404);
    const rehearsal = /^\/rehearsal\/(acct_[a-z0-9]{26})\/(proj_[a-z0-9]{26})\/([a-z0-9_-]{1,80})$/.exec(url.pathname);
    if (rehearsal) {
      const [, account, project, key] = rehearsal;
      const scope = JSON.parse(this.env.TOKENCRAFT_REHEARSAL_SCOPE ?? "null");
      if (scope?.account_id !== account || scope.project_id !== project) return reply(404);
      const journal = this.env.PROVIDER_JOB_STATE.getByName(`rehearsal:${account}:${project}`);
      if (key === "journal" && request.method === "GET") {
        const after = url.searchParams.get("after");
        if ([...url.searchParams.keys()].some((field) => field !== "after") ||
            (after !== null && !/^[a-z0-9_-]{1,80}$/.test(after))) return reply(400);
        return journal.rehearsalPage(after);
      }
      if (key === "journal" && request.method === "DELETE" && !url.search) return journal.clearRehearsal();
      if (key === "journal" || url.search) return reply(404);
      if (request.method === "PUT" && !(Date.now() < Date.parse(scope.expires_at))) return reply(410);
      if (/^chat-result-[0-9a-f]{32}$/.test(key) && request.method === "PUT" &&
          request.headers.get("if-none-match") === "*" && !request.headers.has("if-match")) {
        // Retry only the terminal fixture record. Never retry a provider submission.
        const body = await request.text();
        if (!body || body.length > 8192) return reply(400);
        for (let n = 0; n < 3; n++) {
          if (!(Date.now() < Date.parse(scope.expires_at))) return reply(410);
          const fresh = () => this.env.PROVIDER_JOB_STATE.getByName(`rehearsal:${account}:${project}`);
          try {
            const saved = await fresh().record(key, new Request(url, {
              method: "PUT", headers: { "If-None-Match": "*" }, body,
            }));
            if (n > 0 && saved.status === 412) {
              // A reply may have been lost after storage committed the first write.
              const previous = await fresh().record(key, new Request(url));
              if (previous.ok && await previous.text() === body) return reply(204);
              return reply(412);
            }
            if (saved.status < 500 || n === 2) return saved;
            await saved.body?.cancel();
          } catch {
            if (n === 2) return reply(503);
          }
        }
      }
      return journal.record(key, request);
    }
    if (url.search) return reply(404);
    if (url.pathname === "/fal/budget/reserve" && request.method === "POST") {
      return this.env.PROVIDER_JOB_STATE.getByName("fal").reserve();
    }
    if (url.pathname === "/fal-chat/budget/reserve" && request.method === "POST") {
      return this.env.PROVIDER_JOB_STATE.getByName("fal-chat").reserve(maxFalChatAttempts);
    }
    const match = /^\/(fal|fal-artcraft|kinovi)\/([A-Za-z0-9_-]{1,128})$/.exec(url.pathname);
    if (!match) return reply(404);
    return this.env.PROVIDER_JOB_STATE.getByName(match[1]).record(match[2], request);
  }
}

const reply = (status, etag, body = null) => new Response(body, {
  status,
  headers: { "cache-control": "no-store", "content-type": "application/json", ...(etag && { etag }) },
});

export class ProviderJobState extends DurableObject {
  async reserve(maxAttempts = maxFalAttempts) {
    const reserved = await this.ctx.storage.transaction(async (txn) => {
      const attempts = (await txn.get(budgetKey)) ?? 0;
      if (attempts >= maxAttempts) return false;
      await txn.put(budgetKey, attempts + 1);
      return true;
    });
    return reply(reserved ? 204 : 402);
  }

  async rehearsalPage(after) {
    const limit = 128;
    const entries = [...await this.ctx.storage.list({
      limit: limit + 1, ...(after !== null && { startAfter: after }),
    })];
    const next = entries.length > limit ? entries[limit - 1][0] : null;
    const rows = entries.slice(0, limit).map(([, row]) => JSON.parse(row.body));
    return reply(200, undefined, JSON.stringify({ rows, next }));
  }

  async clearRehearsal() {
    await this.ctx.storage.deleteAll();
    return reply(204);
  }

  async record(id, request) {
    if (request.method === "GET") {
      const current = await this.ctx.storage.get(id);
      return current ? reply(200, current.etag, current.body) : reply(404);
    }
    if (request.method !== "PUT") return reply(405);
    const create = request.headers.get("if-none-match") === "*";
    const previous = request.headers.get("if-match");
    if (create === Boolean(previous)) return reply(428);
    // Job records contain a fingerprint and supplier handle, never request media or credentials.
    const body = await request.text();
    if (!body || body.length > 8192) return reply(400);
    const etag = `"${crypto.randomUUID()}"`;
    const saved = await this.ctx.storage.transaction(async (txn) => {
      const current = await txn.get(id);
      if (create ? current : previous !== current?.etag) return false;
      await txn.put(id, { etag, body });
      return true;
    });
    return saved ? reply(204, etag) : reply(412);
  }
}
