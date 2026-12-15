import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { appendFileSync, readFileSync, writeFileSync } from "node:fs";
import { mkdtemp, rm } from "node:fs/promises";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { createSupervisor } from "./provider-supervisor.mjs";

const script = fileURLToPath(import.meta.url);
const [role, mode, directory] = process.argv.slice(2);

function record(event) {
  appendFileSync(join(directory, "events"), event + "\n");
}

function launchFixture(supervisor, component) {
  supervisor.launch(component, process.execPath, [script, component, mode, directory], process.env);
}

function launch() {
  const supervisor = createSupervisor(mode === "stuck" ? { gatewayDrainMs: 250, connectorDrainMs: 250 } : {});
  process.on("SIGTERM", () => {
    supervisor.stop("SIGTERM", 0);
    if (mode === "startup") {
      assert.throws(() => launchFixture(supervisor, "gateway"), /TokenCraft is stopping/);
      record("late launch refused");
    }
  });
  launchFixture(supervisor, "connector");
  if (mode === "missing-entrypoint") {
    process.on("SIGUSR2", () => supervisor.launch("gateway", join(directory, "missing-gateway"), [], process.env));
    return;
  }
  if (mode !== "startup") launchFixture(supervisor, "gateway");
  if (mode === "crash") launchFixture(supervisor, "failing-connector");
}

async function connector() {
  const server = createServer((_request, response) => response.end("fixture result"));
  process.on("SIGTERM", () => {
    record("connector stopping");
    if (mode !== "stuck") server.close();
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  writeFileSync(join(directory, "port"), String(server.address().port));
  record("connector ready");
}

function gateway() {
  const keepAlive = setInterval(() => {}, 60_000);
  process.on("SIGTERM", async () => {
    record("gateway draining");
    if (mode === "stuck") return;
    try {
      await delay(100);
      const port = readFileSync(join(directory, "port"), "utf8");
      const response = await fetch("http://127.0.0.1:" + port, { signal: AbortSignal.timeout(2000) });
      assert.equal(await response.text(), "fixture result");
      record("gateway finished with connector");
      process.exitCode = mode === "failed-drain" ? 7 : 0;
    } finally {
      clearInterval(keepAlive);
    }
  });
  record("gateway ready");
}

async function startFixture(context, behavior) {
  const folder = await mkdtemp(join(tmpdir(), "tokencraft-supervisor-test-"));
  const child = spawn(process.execPath, [script, "launcher", behavior, folder], {
    detached: true,
    stdio: ["ignore", "ignore", "pipe"],
  });
  let stderr = "";
  let closed = false;
  child.stderr.setEncoding("utf8").on("data", line => { stderr += line; });
  const completed = once(child, "close").then(([code, signal]) => {
    closed = true;
    return { code, signal, stderr };
  });
  context.after(async () => {
    try {
      if (!closed) {
        try { process.kill(-child.pid, "SIGKILL"); }
        catch (error) { if (error.code !== "ESRCH") throw error; }
      }
      await completed;
    } finally {
      await rm(folder, { recursive: true, force: true });
    }
  });

  function events() {
    try {
      return readFileSync(join(folder, "events"), "utf8").trim().split("\n");
    } catch (error) {
      if (error.code === "ENOENT") return [];
      throw error;
    }
  }

  const beforeGateway = behavior === "startup" || behavior === "missing-entrypoint";
  const deadline = Date.now() + 5000;
  while (!closed && Date.now() < deadline) {
    const seen = events();
    if (seen.includes("connector ready") && (beforeGateway || seen.includes("gateway ready"))
        && (behavior !== "crash" || seen.some(event => event.startsWith("failure pid ")))) {
      return { child, completed, events };
    }
    await delay(15);
  }
  assert.fail(`Container fixture did not start. ${stderr}`);
}

function assertDrainOrder(events) {
  assert.deepEqual(events.filter(event => !event.includes("ready") && !event.startsWith("failure pid ")), [
    "gateway draining", "gateway finished with connector", "connector stopping",
  ]);
}

if (role === "launcher") launch();
else if (role === "connector") await connector();
else if (role === "gateway") gateway();
else if (role === "failing-connector") {
  process.on("SIGUSR2", () => process.exit(9));
  setInterval(() => {}, 60_000);
  record(`failure pid ${process.pid}`);
} else {
  test("a planned stop keeps a connector available until the gateway has finished", { timeout: 8000 }, async context => {
    const { child, completed, events } = await startFixture(context, "normal");
    child.kill("SIGTERM");
    assert.equal((await completed).code, 0);
    assertDrainOrder(events());
  });

  test("a failed gateway drain is reported as a failed container stop", { timeout: 8000 }, async context => {
    const { child, completed, events } = await startFixture(context, "failed-drain");
    child.kill("SIGTERM");
    const result = await completed;
    assert.equal(result.code, 7);
    assert.match(result.stderr, /gateway did not finish draining/);
    assertDrainOrder(events());
  });

  test("connector failure preserves the surviving connector during the gateway drain", { timeout: 8000 }, async context => {
    const { completed, events } = await startFixture(context, "crash");
    const failing = events().find(event => event.startsWith("failure pid "));
    process.kill(Number(failing.split(" ").at(-1)), "SIGUSR2");
    const result = await completed;
    assert.equal(result.code, 9);
    assert.match(result.stderr, /component: 'failing-connector'/);
    assertDrainOrder(events());
  });

  test("a stuck gateway and connector are reaped after their deadlines", { timeout: 8000 }, async context => {
    const { child, completed, events } = await startFixture(context, "stuck");
    child.kill("SIGTERM");
    const result = await completed;
    assert.equal(result.code, 1);
    assert.match(result.stderr, /gateway did not finish draining/);
    assert.match(result.stderr, /connector did not stop/);
    assert.deepEqual(events().filter(event => !event.includes("ready")), ["gateway draining", "connector stopping"]);
  });

  test("a planned stop during startup refuses a late gateway launch", { timeout: 8000 }, async context => {
    const { child, completed, events } = await startFixture(context, "startup");
    child.kill("SIGTERM");
    assert.equal((await completed).code, 0);
    assert.ok(events().includes("late launch refused"));
    assert.ok(events().includes("connector stopping"));
    assert.ok(!events().includes("gateway ready"));
  });

  test("a failed spawn stops connectors that already started", { timeout: 8000 }, async context => {
    const { child, completed, events } = await startFixture(context, "missing-entrypoint");
    child.kill("SIGUSR2");
    const result = await completed;
    assert.equal(result.code, 1);
    assert.match(result.stderr, /component failed to start/);
    assert.ok(events().includes("connector stopping"));
  });
}
