import { spawn } from "node:child_process";
import { setTimeout as delay } from "node:timers/promises";

export function createSupervisor({ gatewayDrainMs = 19_000, connectorDrainMs = 1_000 } = {}) {
  const children = new Set();
  let gateway;
  let stopping;

  async function drain(signal) {
    if (children.has(gateway) && gateway.child.pid !== undefined) {
      gateway.child.kill(signal);
      const result = await Promise.race([gateway.closed, delay(gatewayDrainMs, null, { ref: false })]);
      if (result?.code !== 0) {
        process.exitCode ||= result?.code || 1;
        console.error("TokenCraft gateway did not finish draining", { code: result?.code, signal: result?.signal });
      }
      if (result === null) gateway.child.kill("SIGKILL");
    }

    const connectors = [...children].filter(member => member !== gateway);
    for (const { child } of connectors) child.kill(signal);
    const closed = Promise.all(connectors.map(member => member.closed)).then(() => true);
    if (!await Promise.race([closed, delay(connectorDrainMs, false, { ref: false })])) {
      for (const member of connectors) {
        if (!children.has(member)) continue;
        process.exitCode ||= 1;
        console.error("TokenCraft connector did not stop", { component: member.name });
        member.child.kill("SIGKILL");
      }
    }
    await Promise.all([...children].map(member => member.closed));
  }

  function stop(signal, code) {
    if (stopping) return stopping;
    process.exitCode = code;
    stopping = Promise.resolve().then(() => drain(signal));
    return stopping;
  }

  function launch(name, command, args, env) {
    if (stopping) throw new Error("TokenCraft is stopping");
    const child = spawn(command, args, { stdio: "inherit", env });
    const member = { name, child };
    member.closed = new Promise(resolve => child.once("close", (code, signal) => {
      children.delete(member);
      resolve({ code, signal });
      if (!stopping) {
        console.error("TokenCraft component exited unexpectedly", { component: name, code, signal });
        stop("SIGTERM", code || 1);
      }
    }));
    child.on("error", () => {
      if (!stopping) {
        console.error("TokenCraft component failed to start", { component: name });
        stop("SIGTERM", 1);
      }
    });
    children.add(member);
    if (name === "gateway") gateway = member;
  }

  return { launch, stop, get stopping() { return stopping !== undefined; } };
}
