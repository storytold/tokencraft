import { randomUUID, timingSafeEqual } from "node:crypto";
import { createServer } from "node:http";
import { once } from "node:events";
import { setTimeout as delay } from "node:timers/promises";

const media = "rehearsal-media";
const chat = "rehearsal-chat";
const pixels = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAABAAAAAQCAIAAACQkWg2AAAAFklEQVR4nGNQjr9EEmIY1TCqYfhqAAASiFQQU/5dBgAAAABJRU5ErkJggg==", "base64");
const intentPattern = /^rehearsal-[a-f0-9]{24}-(?:\d{1,7}|boundary|preaccept)$/;
const receiptPattern = /^req_[a-z0-9]{26}$/;
const attemptPattern = /^[a-f0-9]{32}$/;
const mediaClosePath = /^\/v1\/jobs\/by-request\/(req_[a-z0-9]{26})\/attempts\/([12])\/close-if-unaccepted$/;
const mediaRecordKey = (id, attempt) => attempt === "1" ? `media-${id}` : `media-${id}-2`;
const chatLookupPath = /^\/v1\/chat\/completions\/by-attempt\/([a-f0-9]{32})$/;
const chatClosePath = /^\/v1\/chat\/completions\/by-attempt\/([a-f0-9]{32})\/close-if-unaccepted$/;
const chatUsage = { prompt_tokens: 16, completion_tokens: 12, total_tokens: 28 };

function chatFrame(id, fields) {
  return "data: " + JSON.stringify({ id, model: chat, ...fields }) + "\n\n";
}

function chatDelta(id) {
  return chatFrame(id, { choices: [{ index: 0, delta: { content: "sample " }, finish_reason: null }] });
}

function chatEnd(id) {
  return chatFrame(id, { choices: [{ index: 0, delta: {}, finish_reason: "stop" }] })
    + chatFrame(id, { choices: [], usage: chatUsage }) + "data: [DONE]\n\n";
}

function startStream(response, attempt) {
  response.writeHead(200, { "Content-Type": "text/event-stream", "Cache-Control": "no-store",
    ...(attempt && { "X-TokenCraft-Chat-Attempt": attempt }) });
}

export function rehearsalJournal(origin, account, project) {
  const base = new URL(`/rehearsal/${account}/${project}/`, origin);
  const request = (key, options) => fetch(new URL(key, base), {
    ...options, redirect: "error", signal: AbortSignal.timeout(3_000),
  });
  return {
    async create(key, record) {
      const response = await request(key, {
        method: "PUT", headers: { "If-None-Match": "*", "Content-Type": "application/json" },
        body: JSON.stringify(record),
      });
      if (response.status === 412) return false;
      if (response.status !== 204) throw new Error("Synthetic provider journal write failed");
      return true;
    },
    async finishChat(attempt, id) {
      // Only retry an immutable terminal marker after the final delta.
      // An interrupted acknowledgment may hide a committed PUT.
      if (!attemptPattern.test(attempt)) throw new Error("Invalid synthetic attempt");
      const key = 'chat-result-' + attempt;
      const body = JSON.stringify({ kind: "chat_result", id });
      for (let n = 0; n < 3; n++) {
        if (n) await delay(100 * n);
        let response;
        try {
          response = await request(key, {
            method: "PUT", headers: { "If-None-Match": "*", "Content-Type": "application/json" }, body,
          });
          if (response.status === 204) return;
          if (response.status === 412 && n > 0) {
            await response.body?.cancel();
            const previous = await request(key);
            if (previous.status === 200) {
              if (await previous.text() === body) return;
              break;
            }
            response = previous;
          }
          await response.body?.cancel();
        } catch (error) {
          if (n === 2) throw error;
          continue;
        }
        if (response.status < 500 || n === 2) break;
      }
      throw new Error("Could not confirm the synthetic chat result");
    },
    async get(key) {
      const response = await request(key);
      if (response.status === 404) return undefined;
      if (!response.ok) throw new Error("Synthetic provider journal read failed");
      return response.json();
    },
    async *records() {
      let after = null;
      do {
        const suffix = after === null ? "" : `?after=${encodeURIComponent(after)}`;
        const response = await request(`journal${suffix}`);
        if (!response.ok) throw new Error("Synthetic provider journal export failed");
        const page = await response.json();
        yield* page.rows;
        after = page.next;
      } while (after !== null);
    },
    async clear() {
      const response = await request("journal", { method: "DELETE" });
      if (response.status !== 204) throw new Error("Synthetic provider journal cleanup failed");
    },
  };
}

export async function startRehearsal(raw, { origin: journalOrigin, token, port = 4025 }) {
  const scope = JSON.parse(raw);
  const { account_id: account, project_id: project, expires_at: expires } = scope;
  const deadline = Date.parse(expires);
  if (!/^acct_[a-z0-9]{26}$/.test(account) || !/^proj_[a-z0-9]{26}$/.test(project)
      || !Number.isFinite(deadline) || deadline > Date.now() + 4 * 60 * 60 * 1000
      || Object.keys(scope).length !== 3) {
    throw new Error("Invalid synthetic rehearsal scope");
  }
  const store = rehearsalJournal(journalOrigin, account, project);
  const journal = async (event) => {
    if (!await store.create(`event-${randomUUID()}`, { ...event, at: new Date().toISOString() })) {
      throw new Error("Synthetic provider journal event already exists");
    }
  };
  await store.create("journal-header", { kind: "journal", id: randomUUID(), account, project });
  await journal({ kind: "start", instance: randomUUID(), account, project });
  const authorization = Buffer.from("Bearer " + token);

  const server = createServer(async (request, response) => {
    const supplied = Buffer.from(request.headers.authorization ?? "");
    if (supplied.length !== authorization.length || !timingSafeEqual(supplied, authorization)) {
      return reply(response, 404, {});
    }
    try {
      if (request.url === "/_rehearsal/journal" && request.method === "GET") {
        response.writeHead(200, { "Content-Type": "application/x-ndjson", "Cache-Control": "no-store" });
        for await (const row of store.records()) {
          if (!response.write(JSON.stringify(row) + "\n")) await once(response, "drain");
        }
        return response.end();
      }
      if (request.url === "/_rehearsal/journal" && request.method === "DELETE") {
        await store.clear();
        for await (const row of store.records()) throw new Error("Synthetic provider journal still contains rows");
        return reply(response, 200, { cleared: true });
      }
      const chatLookup = request.method === "GET" && chatLookupPath.exec(request.url);
      if (chatLookup) {
        const [, attempt] = chatLookup;
        const completion = await store.get(`chat-result-${attempt}`);
        if (!completion) {
          const started = await store.get(`chat-${attempt}`);
          if (started?.kind === "chat_closed") {
            response.writeHead(410, { "X-TokenCraft-Chat-Attempt": attempt, "Cache-Control": "no-store" });
            return response.end();
          }
          return reply(response, started ? 202 : 404, {});
        }
        await journal({ kind: "chat_lookup", id: completion.id, attempt });
        startStream(response, attempt);
        return response.end(chatDelta(completion.id).repeat(12) + chatEnd(completion.id));
      }
      const chatClose = request.method === "POST" && chatClosePath.exec(request.url);
      if (chatClose) {
        const [, attempt] = chatClose;
        const key = `chat-${attempt}`;
        const closed = await store.create(key, { kind: "chat_closed", attempt, at: new Date().toISOString() });
        if (!closed && (await store.get(key))?.kind !== "chat_closed") return reply(response, 409, {});
        response.writeHead(204, { "X-TokenCraft-Chat-Attempt": attempt, "Cache-Control": "no-store" });
        return response.end();
      }
      const mediaClose = request.method === "POST" && mediaClosePath.exec(request.url);
      if (mediaClose) {
        if (Date.now() >= deadline) return reply(response, 410, {});
        const [, id, attempt] = mediaClose;
        if (attempt === "2" && (await store.get(mediaRecordKey(id, "1")))?.kind !== "media_closed") {
          return reply(response, 409, {});
        }
        const key = mediaRecordKey(id, attempt);
        const closed = await store.create(key, { kind: "media_closed", id, attempt, at: new Date().toISOString() });
        if (!closed && (await store.get(key))?.kind !== "media_closed") return reply(response, 409, {});
        response.writeHead(204, { "X-TokenCraft-Connector-Request": id,
          "X-TokenCraft-Connector-Attempt": attempt, "Cache-Control": "no-store" });
        return response.end();
      }
      if (request.method === "POST" && request.url === "/v1/jobs") {
        if (Date.now() >= deadline) return reply(response, 410, {});
        const job = await body(request);
        const id = job.request_id;
        const intent = job.input?.prompt;
        if (!receiptPattern.test(id) || !intentPattern.test(intent) || job.model !== media
            || request.headers["idempotency-key"] !== id) {
          return reply(response, 400, {});
        }
        const attempt = request.headers["x-tokencraft-connector-attempt"] ?? "1";
        if (attempt !== "1" && attempt !== "2") return reply(response, 400, {});
        if (attempt === "2" && (await store.get(mediaRecordKey(id, "1")))?.kind !== "media_closed") {
          return reply(response, 409, {});
        }
        if (attempt === "1" && intent.endsWith("-preaccept")) {
          response.destroy();
          return;
        }
        const key = mediaRecordKey(id, attempt);
        const created = await store.create(key, { kind: "media", intent, id, attempt, at: new Date().toISOString() });
        if (!created) {
          const previous = await store.get(key);
          if (previous?.kind !== "media" || previous.intent !== intent) return reply(response, 409, {});
          await journal({ kind: "media_replay", intent, id });
        }
        if (created && intent.endsWith("-boundary")) {
          await delay(12_000);
          response.destroy();
          return;
        }
        return reply(response, 200, { version: 1, request_id: id, outcome: { status: "accepted", handle: id } });
      }
      if (request.method === "GET") {
        const parts = request.url.split("/");
        const lookup = parts.length === 5 && parts[3] === "by-request";
        const id = lookup ? parts[4] : parts[3];
        if (parts[1] !== "v1" || parts[2] !== "jobs" || !receiptPattern.test(id ?? "")) {
          return reply(response, 404, {});
        }
        const first = await store.get(mediaRecordKey(id, "1"));
        const accepted = first?.kind === "media_closed" ? await store.get(mediaRecordKey(id, "2")) : first;
        if (accepted?.kind !== "media") return reply(response, 404, {});
        if (lookup) return reply(response, 200, { version: 1, request_id: id, handle: id });
        if (parts.length === 4) return reply(response, 200, { version: 1, status: "succeeded", handle: id });
        if (parts.length === 6 && parts[4] === "artifacts" && parts[5] === "0") {
          response.writeHead(200, { "Content-Type": "image/png", "Content-Length": pixels.length });
          return response.end(pixels);
        }
      }
      if (request.method === "POST" && request.url === "/v1/chat/completions") {
        if (Date.now() >= deadline) return reply(response, 410, {});
        const input = await body(request);
        const message = input.messages?.at(-1);
        const intent = typeof message?.content === "string" ? message.content : message?.content?.[0]?.text;
        if (input.model !== chat || message?.role !== "user" || !intentPattern.test(intent)) {
          return reply(response, 400, {});
        }
        const attempt = request.headers["idempotency-key"];
        if (attempt !== undefined && (!input.stream || !attemptPattern.test(attempt))) {
          return reply(response, 400, {});
        }
        const id = randomUUID();
        if (attempt) {
          if (intent.endsWith("-preaccept")) {
            // Let the rehearsal stop a worker while its POST is still arriving.
            // A close fence can win this race without starting an inference.
            await delay(5_000);
            if (request.socket.destroyed || response.destroyed) return;
          }
          const created = await store.create(`chat-${attempt}`, { kind: "chat", intent, id, attempt, at: new Date().toISOString() });
          if (!created) {
            if ((await store.get(`chat-${attempt}`))?.kind !== "chat_closed") {
              await journal({ kind: "chat_post_replay", intent, id, attempt });
            }
            return reply(response, 409, {});
          }
        } else {
          await journal({ kind: "chat", intent, id });
        }
        if (!input.stream) {
          return reply(response, 200, { id, model: chat, usage: chatUsage, choices: [
            { index: 0, message: { role: "assistant", content: "Synthetic workload" }, finish_reason: "stop" },
          ] });
        }
        if (!response.destroyed) startStream(response, attempt);
        for (let step = 0; step < 12 && (attempt || !response.destroyed); step++) {
          if (!response.destroyed) response.write(chatDelta(id));
          await delay(attempt && step === 1 && intent.endsWith("-boundary") ? 5_000 : 22);
        }
        if (attempt) {
          // The supplier completes independently of the worker's HTTP socket.
          // The fixture can recreate the exact stream from this terminal marker.
          await store.finishChat(attempt, id);
        }
        if (!response.destroyed) response.end(chatEnd(id));
        return;
      }
      reply(response, 404, {});
    } catch (error) {
      if (response.headersSent) response.destroy();
      else reply(response, error instanceof SyntaxError ? 400 : 503, {});
    }
  });
  server.listen(port, "127.0.0.1");
  await once(server, "listening");
  const origin = "http://127.0.0.1:" + server.address().port + "/";
  const offers = [
    { id: media, provider: "rehearsal", model: media, adapter: "connector_queue",
      local_binding: media, upstream_model: media,
      pricing: { kind: "image", usd_nanos_per_image: 0, aspect_ratios: ["1:1", "4:3"] } },
    { id: chat, provider: "rehearsal", model: chat, adapter: "openai_compatible_chat",
      local_binding: chat, upstream_model: chat, zero_rated: true,
      pricing: { kind: "text", usd_nanos_per_1000_input_tokens: 0, usd_nanos_per_1000_output_tokens: 0 } },
  ];
  const access = Object.fromEntries(offers.map((offer) => [
    "rehearsal/" + offer.adapter + "/" + offer.local_binding, { account, projects: [project] },
  ]));
  return { server, offers, access, origin };
}

function reply(response, status, body) {
  response.writeHead(status, { "Content-Type": "application/json", "Cache-Control": "no-store" });
  response.end(JSON.stringify(body));
}

async function body(request) {
  const chunks = [];
  let total = 0;
  for await (const chunk of request) {
    total += chunk.length;
    if (total > 8192) throw new SyntaxError("Synthetic fixture body exceeds limit");
    chunks.push(chunk);
  }
  return JSON.parse(Buffer.concat(chunks));
}
