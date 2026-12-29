import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { readFile } from "node:fs/promises";
import { createServer } from "node:http";
import { once } from "node:events";
import { test } from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import vm from "node:vm";
import { journalHost } from "./gateway-runtime.mjs";
import { hostedQueueState } from "../../plugins/providers/inference/queue-state.mjs";
import { rehearsalJournal, startRehearsal } from "../container/rehearsal-provider.mjs";

async function journalListener(scope) {
  const context = vm.createContext({ Request, Response, URL, crypto });
  const code = await readFile(new URL("./provider-job-state.mjs", import.meta.url), "utf8");
  const module = new vm.SourceTextModule(code, { context });
  const bindings = new vm.SyntheticModule(["DurableObject", "WorkerEntrypoint"], function () {
    class Binding {
      constructor(ctx, env) { this.ctx = ctx; this.env = env; }
    }
    this.setExport("DurableObject", Binding);
    this.setExport("WorkerEntrypoint", Binding);
  }, { context });
  const runtime = new vm.SyntheticModule(["journalHost"], function () {
    this.setExport("journalHost", journalHost);
  }, { context });
  await module.link((specifier) => specifier === "cloudflare:workers" ? bindings : runtime);
  await module.evaluate();

  const { ProviderStateOutbound, ProviderJobState } = module.namespace;
  const journals = new Map();
  const namespace = {
    getByName(name) {
      if (!journals.has(name)) {
        const rows = new Map();
        let tail = Promise.resolve();
        const storage = {
          get: (id) => rows.get(id),
          put: (id, row) => rows.set(id, row),
          deleteAll: () => rows.clear(),
          list: ({ limit, startAfter }) => new Map([...rows].sort(([a], [b]) => a.localeCompare(b))
            .filter(([id]) => startAfter === undefined || id > startAfter).slice(0, limit)),
          transaction: (work) => {
            const next = tail.then(() => work(storage));
            tail = next.catch(() => {});
            return next;
          },
        };
        journals.set(name, new ProviderJobState({ storage }));
      }
      return journals.get(name);
    },
  };
  const outbound = new ProviderStateOutbound({}, {
    PROVIDER_JOB_STATE: namespace, TOKENCRAFT_REHEARSAL_SCOPE: scope,
  });
  const listener = createServer(async (incoming, outgoing) => {
    const chunks = [];
    for await (const chunk of incoming) chunks.push(chunk);
    const response = await outbound.fetch(new Request(`http://${journalHost}${incoming.url}`, {
      method: incoming.method,
      headers: incoming.headers,
      ...(incoming.method === "PUT" && { body: Buffer.concat(chunks) }),
    }));
    outgoing.writeHead(response.status, Object.fromEntries(response.headers));
    outgoing.end(await response.text());
  }).listen(0, "127.0.0.1");
  await once(listener, "listening");
  return {
    origin: `http://127.0.0.1:${listener.address().port}`, outbound,
    close: () => {
      listener.closeAllConnections();
      return new Promise((done) => listener.close(done));
    },
  };
}

test("the hosted queue journal survives a new client and fences competing writes", async () => {
  const { origin, outbound, close } = await journalListener();
  try {
    const one = hostedQueueState(origin, "fal");
    const two = hostedQueueState(origin, "fal");
    const request = "test_request";
    assert.equal(await one.load(request), undefined);
    const attempts = await Promise.allSettled([
      one.save(request, { fingerprint: "fixture" }, { create: true }),
      two.save(request, { fingerprint: "fixture" }, { create: true }),
    ]);
    assert.equal(attempts.filter(({ status }) => status === "fulfilled").length, 1);
    assert.equal(attempts.find(({ status }) => status === "rejected").reason.code, "EEXIST");
    const previous = await one.load(request);
    const stale = await two.load(request);
    const accepted = { ...previous, outcome: { status: "accepted", handle: "synthetic-job" } };
    await one.save(request, accepted, { previous });
    await assert.rejects(two.save(request, stale, { previous: stale }), { code: "ESTALE" });
    const restarted = hostedQueueState(origin, "fal");
    assert.deepEqual(await restarted.load(request), accepted);
    assert.equal(await hostedQueueState(origin, "kinovi").load(request), undefined);
    const allowance = () => fetch(new URL("/fal/budget/reserve", origin), { method: "POST" });
    let granted = 0;
    for (let index = 0; index < 1005; index += 16) {
      const responses = await Promise.all(Array.from({ length: Math.min(16, 1005 - index) }, allowance));
      assert(responses.every((response) => [204, 402].includes(response.status)));
      granted += responses.filter((response) => response.status === 204).length;
    }
    assert.equal(granted, 1000);
    assert.equal((await allowance()).status, 402);
    const chatAllowance = () => fetch(new URL("/fal-chat/budget/reserve", origin), { method: "POST" });
    const chatAttempts = await Promise.all(Array.from({ length: 101 }, chatAllowance));
    assert.equal(chatAttempts.filter(({ status }) => status === 204).length, 100);
    assert.equal(chatAttempts.filter(({ status }) => status === 402).length, 1);
    assert.equal((await chatAllowance()).status, 402);
    const foreign = new Request(`http://${journalHost}/openrouter/${request}`);
    assert.equal((await outbound.fetch(foreign)).status, 404);
  } finally {
    await close();
  }
});

test("the synthetic provider preserves its journal and receipt lookup across restart", async () => {
  const account = "acct_" + "a".repeat(26);
  const project = "proj_" + "p".repeat(26);
  const raw = JSON.stringify({ account_id: account, project_id: project,
    expires_at: new Date(Date.now() + 60_000).toISOString() });
  const { origin, close } = await journalListener(raw);
  const journal = rehearsalJournal(origin, account, project);
  const token = "test-token";
  const requestId = "req_" + "a".repeat(26);
  const intent = "rehearsal-" + "a".repeat(24) + "-1";
  const start = () => startRehearsal(raw, { origin, token, port: 0 });
  const stop = async (fixture) => {
    if (!fixture) return;
    fixture.server.closeAllConnections();
    await new Promise((done) => fixture.server.close(done));
  };
  const records = async () => {
    const result = [];
    for await (const row of journal.records()) result.push(row);
    return result;
  };
  const submit = (fixture, id = requestId, attempt = "1") => fetch(new URL("/v1/jobs", fixture.origin), {
    method: "POST",
    headers: { Authorization: `Bearer ${token}`, "Idempotency-Key": id, "X-TokenCraft-Connector-Attempt": attempt },
    body: JSON.stringify({ request_id: id, model: "rehearsal-media", input: { prompt: intent } }),
  });
  const closeAttempt = (fixture, id, attempt) => fetch(
    new URL(`/v1/jobs/by-request/${id}/attempts/${attempt}/close-if-unaccepted`, fixture.origin),
    { method: "POST", headers: { Authorization: `Bearer ${token}` } },
  );
  const fencedId = "req_" + "b".repeat(26);
  let fixture;
  try {
    fixture = await start();
    const before = await records();
    const header = before.find((row) => row.kind === "journal");
    assert(header?.id);
    assert.equal((await submit(fixture)).status, 200);
    assert.equal((await closeAttempt(fixture, requestId, "1")).status, 409);
    assert.equal((await submit(fixture, fencedId, "2")).status, 409);
    const fenced = await closeAttempt(fixture, fencedId, "1");
    assert.equal(fenced.status, 204);
    assert.equal(fenced.headers.get("X-TokenCraft-Connector-Request"), fencedId);
    assert.equal(fenced.headers.get("X-TokenCraft-Connector-Attempt"), "1");
    await stop(fixture);
    fixture = undefined;

    fixture = await start();
    const lookup = await fetch(new URL(`/v1/jobs/by-request/${requestId}`, fixture.origin), {
      headers: { Authorization: `Bearer ${token}` },
    });
    assert.equal(lookup.status, 200);
    assert.equal((await lookup.json()).handle, requestId);
    assert.equal((await submit(fixture)).status, 200);
    for (let index = 0; index < 129; index++) {
      await journal.create(`fixture-${String(index).padStart(3, "0")}`, { kind: "page-fixture" });
    }
    const after = await records();
    assert.deepEqual(after.find((row) => row.kind === "journal"), header);
    assert.equal(after.filter((row) => row.kind === "start").length, 2);
    assert.equal(after.filter((row) => row.kind === "media").length, 1);
    assert.equal(after.filter((row) => row.kind === "media_replay").length, 1);
    assert.equal(after.filter((row) => row.kind === "page-fixture").length, 129);
    const foreign = await fetch(`${origin}/rehearsal/${account}/proj_${"x".repeat(26)}/journal`);
    assert.equal(foreign.status, 404);
    await journal.clear();
    assert.deepEqual(await records(), []);
  } finally {
    await stop(fixture);
    await close();
  }
});

test("a chat attempt remains readable after the submitting process and provider exit", { timeout: 12_000 }, async () => {
  const account = "acct_" + "a".repeat(26);
  const project = "proj_" + "p".repeat(26);
  const raw = JSON.stringify({ account_id: account, project_id: project,
    expires_at: new Date(Date.now() + 60_000).toISOString() });
  const { origin, close } = await journalListener(raw);
  const journal = rehearsalJournal(origin, account, project);
  const token = "fixture-chat-token";
  const attempt = "b".repeat(32);
  const body = JSON.stringify({ model: "rehearsal-chat", stream: true,
    messages: [{ role: "user", content: "rehearsal-" + "b".repeat(24) + "-1" }] });
  const auth = { Authorization: `Bearer ${token}` };
  const start = () => startRehearsal(raw, { origin, token, port: 0 });
  const stop = async (fixture) => {
    fixture.server.closeAllConnections();
    await new Promise((done) => fixture.server.close(done));
  };
  const lookup = (fixture, headers = auth, key = attempt) =>
    fetch(new URL(`/v1/chat/completions/by-attempt/${key}`, fixture.origin), { headers });

  let fixture;
  let client;
  let exited;
  try {
    fixture = await start();
    assert.equal((await lookup(fixture)).status, 404);
    client = spawn(process.execPath, ["--input-type=module", "-e", `
      let request = "";
      for await (const chunk of process.stdin) request += chunk;
      const { url, attempt, body, auth } = JSON.parse(request);
      const response = await fetch(url, { method: "POST", headers: { ...auth, "Idempotency-Key": attempt }, body });
      if (!response.ok || response.headers.get("X-TokenCraft-Chat-Attempt") !== attempt) process.exit(1);
      const { value } = await response.body.getReader().read();
      process.stdout.write(value);
      setInterval(() => {}, 1000);
    `], { stdio: ["pipe", "pipe", "inherit"] });
    exited = once(client, "exit");
    client.stdin.end(JSON.stringify({ url: new URL("v1/chat/completions", fixture.origin), attempt, body, auth }));
    const prefix = await Promise.race([
      once(client.stdout, "data").then(([data]) => data.toString()),
      exited.then(([code]) => { throw new Error(`Chat submitter exited before streaming (${code})`); }),
    ]);
    assert(prefix.startsWith("data: "));
    assert.equal(client.kill("SIGKILL"), true);
    assert.deepEqual(await exited, [null, "SIGKILL"]);

    let expected;
    for (let index = 0; index < 60; index++) {
      const response = await lookup(fixture);
      if (response.status === 200) {
        expected = await response.text();
        break;
      }
      assert.equal(response.status, 202);
      await response.body?.cancel();
      await delay(25);
    }
    assert(expected?.startsWith(prefix));
    assert(expected.endsWith("data: [DONE]\n\n"));
    await stop(fixture);
    fixture = undefined;

    fixture = await start();
    const replay = await lookup(fixture);
    assert.equal(replay.headers.get("X-TokenCraft-Chat-Attempt"), attempt);
    assert.equal(await replay.text(), expected);
    assert.equal((await lookup(fixture, {})).status, 404);
    const closeAttempt = (key) => fetch(new URL(`v1/chat/completions/by-attempt/${key}/close-if-unaccepted`,
      fixture.origin), { method: "POST", headers: auth });
    assert.equal((await closeAttempt(attempt)).status, 409);
    const duplicate = await fetch(new URL("v1/chat/completions", fixture.origin), {
      method: "POST", headers: { ...auth, "Idempotency-Key": attempt }, body,
    });
    assert.equal(duplicate.status, 409);
    const unused = "c".repeat(32);
    const delayedSubmit = fetch(new URL("v1/chat/completions", fixture.origin), {
      method: "POST", headers: { ...auth, "Idempotency-Key": unused }, body: body.replace("-1", "-preaccept"),
    });
    const closed = await closeAttempt(unused);
    assert.equal(closed.status, 204);
    assert.equal(closed.headers.get("X-TokenCraft-Chat-Attempt"), unused);
    assert.equal((await closeAttempt(unused)).status, 204);
    const absent = await lookup(fixture, auth, unused);
    assert.equal(absent.status, 410);
    assert.equal(absent.headers.get("X-TokenCraft-Chat-Attempt"), unused);
    assert.equal((await delayedSubmit).status, 409);
    const rows = [];
    for await (const row of journal.records()) rows.push(row);
    assert.equal(rows.filter((row) => row.kind === "chat").length, 1);
    assert.equal(rows.filter((row) => row.kind === "chat_result").length, 1);
    assert.equal(rows.filter((row) => row.kind === "chat_lookup").length, 2);
    assert.equal(rows.filter((row) => row.kind === "chat_post_replay").length, 1);
    assert.equal(rows.filter((row) => row.kind === "chat_closed").length, 1);
  } finally {
    if (client) {
      client.kill("SIGKILL");
      await exited;
    }
    if (fixture) await stop(fixture);
    await close();
  }
});

test("terminal chat records survive a missing write or acknowledgment without reissuing work", async () => {
  const account = "acct_" + "a".repeat(26);
  const project = "proj_" + "p".repeat(26);
  const raw = JSON.stringify({ account_id: account, project_id: project,
    expires_at: new Date(Date.now() + 60_000).toISOString() });
  const { outbound, close } = await journalListener(raw);
  try {
    const namespace = outbound.env.PROVIDER_JOB_STATE;
    const base = `http://${journalHost}/rehearsal/${account}/${project}/`;
    const put = (key) => outbound.fetch(new Request(base + key, {
      method: "PUT", headers: { "If-None-Match": "*" }, body: '{"kind":"chat_result","id":"one"}',
    }));
    for (const mode of ["before", "after", "conflict", "down"]) {
      let writes = 0;
      let stored;
      namespace.getByName = () => ({ async record(_key, req) {
        if (req.method === "GET") return new Response(stored);
        assert.equal(req.headers.get("if-none-match"), "*");
        ++writes;
        if (mode === "down" || (mode === "before" && writes === 1)) throw Error("unavailable");
        if (stored) return new Response(null, { status: 412 });
        stored = mode === "conflict" ? "other" : await req.text();
        if (writes === 1) throw Error("lost reply");
        return new Response(null, { status: 204 });
      } });
      const result = await put("chat-result-" + "a".repeat(32));
      assert.equal(result.status, mode === "down" ? 503 : mode === "conflict" ? 412 : 204);
      assert.equal(writes, mode === "down" ? 3 : 2);
    }
    let attempted = 0;
    namespace.getByName = () => ({ async record() { attempted++; throw Error("lost submit reply"); } });
    await assert.rejects(put("chat-" + "a".repeat(32)), /lost submit reply/);
    assert.equal(attempted, 1);
  } finally {
    await close();
  }
});
