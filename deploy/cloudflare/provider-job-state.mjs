import { DurableObject, WorkerEntrypoint } from "cloudflare:workers";

export const journalHost = "tokencraft-provider-state.invalid";

export class ProviderStateOutbound extends WorkerEntrypoint {
  fetch(request) {
    const url = new URL(request.url);
    const match = /^\/(fal|kinovi)\/([A-Za-z0-9_-]{1,128})$/.exec(url.pathname);
    if (url.origin !== `http://${journalHost}` || url.search || !match) {
      return new Response(null, { status: 404 });
    }
    const [, provider, id] = match;
    return this.env.PROVIDER_JOB_STATE.getByName(provider).record(id, request);
  }
}

const reply = (status, etag, body = null) => new Response(body, {
  status,
  headers: { "cache-control": "no-store", "content-type": "application/json", ...(etag && { etag }) },
});

export class ProviderJobState extends DurableObject {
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
