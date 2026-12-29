// Container-side fixtures for an isolated TokenCraft scale cell.
import { randomBytes } from "node:crypto";
import { writeFile } from "node:fs/promises";
import path from "node:path";

export async function startScaleProviders(profile, { journalOrigin, startRehearsal }) {
  const providers = [];
  const catalog = { version: 1, offers: [], connection_access: {} };
  const connectors = { version: 1, bindings: [] };
  const chat = { version: 1, bindings: [] };
  const tokens = {};
  async function stop() {
    await Promise.all(providers.map(({ server }) => {
      server.closeAllConnections();
      return new Promise((done) => server.close(done));
    }));
  }
  try {
    // Each replica uses its own loopback listeners and each scope keeps its
    // journal identity across all replicas and deployments of the test cell.
    for (const [index, scope] of profile.scopes.entries()) {
      const name = `tenant-${String.fromCharCode(97 + index)}`;
      const tokenName = name.toUpperCase().replace("-", "_");
      const connectorKey = `TOKENCRAFT_CONNECTOR_TOKEN_${tokenName}`;
      const chatKey = `TOKENCRAFT_LOCAL_CHAT_KEY_${tokenName}`;
      const token = randomBytes(32).toString("hex");
      tokens[connectorKey] = tokens[chatKey] = token;
      // The gateway includes the local endpoint in the binding identity used for durable claims.
      // All containers share this port map, but each has its own loopback and credentials.
      const port = 4025 + index;
      const fixture = await startRehearsal(JSON.stringify(scope), { origin: journalOrigin, token, port });
      const host = new URL(fixture.origin);
      providers.push({ ...fixture, ...scope, name, connectorKey });
      if (host.protocol !== "http:" || host.hostname !== "127.0.0.1" ||
          host.port !== String(port) || host.pathname !== "/" || host.search || host.hash) {
        throw new Error("The synthetic provider must listen on loopback");
      }
      if (fixture.offers.length !== 2 ||
          !fixture.offers.some(({ adapter }) => adapter === "connector_queue") ||
          !fixture.offers.some(({ adapter }) => adapter === "openai_compatible_chat")) {
        throw new Error("Expected one fixture chat offer and one connector offer");
      }
      for (const offer of fixture.offers) {
        const binding = `${offer.local_binding}-${name}`;
        const isChat = offer.adapter === "openai_compatible_chat";
        catalog.offers.push({ ...offer, provider: "self_hosted", id: binding, local_binding: binding,
          ...(isChat && {
            data_handling: { retention_purpose: "general_purpose", retention_seconds: 1800 },
          }),
        });
        catalog.connection_access[`self_hosted/${offer.adapter}/${binding}`] = {
          account: scope.account_id, projects: [scope.project_id],
        };
        if (isChat) {
          chat.bindings.push({ name: binding, endpoint: new URL("v1/chat/completions", host).href,
            key_env: chatKey, receipt_lookup: true, receipt_lookup_window_seconds: 1800 });
        } else {
          connectors.bindings.push({ name: binding, revision: "v1", origin: host.href,
            token_env: connectorKey, receipt_lookup: true, fenced_submissions: true });
        }
      }
    }
    return { providers, catalog, connectors, chat, tokens, stop };
  } catch (error) {
    await stop();
    throw error;
  }
}

export async function writeScaleBindings(directory, fixture) {
  const configuration = [
    ["TOKENCRAFT_CORE_CATALOG", "catalog.json", fixture.catalog],
    ["TOKENCRAFT_CONNECTORS", "connectors.json", fixture.connectors],
    ["TOKENCRAFT_LOCAL_CHAT_BINDINGS", "chat.json", fixture.chat],
  ];
  const settings = { ...fixture.tokens };
  for (const [variable, filename, contents] of configuration) {
    const file = path.join(directory, filename);
    await writeFile(file, JSON.stringify(contents) + "\n", { flag: "wx", mode: 0o600 });
    settings[variable] = file;
  }
  return settings;
}
