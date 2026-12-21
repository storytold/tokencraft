import { writeFileSync } from "node:fs";
import { pathToFileURL } from "node:url";

const legacyProviders = [
  ["GITHUB_CLIENT_ID", "GITHUB_CLIENT_SECRET"],
  ["TOKENCRAFT_LEGACY_GOOGLE_CLIENT_ID", "TOKENCRAFT_LEGACY_GOOGLE_CLIENT_SECRET"],
];

export function stagingWorkerSecrets(env) {
  const { DATABASE_URL, SESSION_SECRET, TOKENCRAFT_DEMO_PAYLOAD_KEY, TOKENCRAFT_CRAFT_IDENTITY_SECRET } = env;
  const database = URL.parse(DATABASE_URL ?? "");
  const [sslmode, repeatedSslMode] = database?.searchParams.getAll("sslmode") ?? [];
  if (!database?.hostname || !["postgres:", "postgresql:"].includes(database.protocol)
      || sslmode !== "verify-full" || repeatedSslMode !== undefined || database.searchParams.has("host")) {
    throw new Error("Configure the staging PostgreSQL writer with a hostname and sslmode=verify-full");
  }
  for (const [name, value] of Object.entries({ SESSION_SECRET, TOKENCRAFT_DEMO_PAYLOAD_KEY })) {
    if (!/^[0-9a-f]{64}$/i.test(value ?? "") || /^(..)(?:\1){31}$/i.test(value)) {
      throw new Error(`Configure ${name} as a generated 32-byte hex key in auth-staging`);
    }
  }
  if (SESSION_SECRET.toLowerCase() === TOKENCRAFT_DEMO_PAYLOAD_KEY.toLowerCase()) {
    throw new Error("Use independent staging session and payload keys");
  }
  if (!/^[A-Za-z0-9_-]{43}$/.test(TOKENCRAFT_CRAFT_IDENTITY_SECRET ?? "")) {
    throw new Error("Configure the staging Craft Auth product credential");
  }
  const secrets = { DATABASE_URL, SESSION_SECRET, TOKENCRAFT_DEMO_PAYLOAD_KEY, TOKENCRAFT_CRAFT_IDENTITY_SECRET };
  for (const [clientId, clientSecret] of legacyProviders) {
    const id = env[clientId];
    const secret = env[clientSecret];
    if (Boolean(id?.trim()) !== Boolean(secret?.trim())) {
      throw new Error(`Configure both ${clientId} and ${clientSecret} for the staging legacy provider`);
    }
    if (id?.trim()) {
      secrets[clientId] = id;
      secrets[clientSecret] = secret;
    }
  }
  return secrets;
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href === import.meta.url) {
  try {
    const [output, ...extra] = process.argv.slice(2);
    if (!output || extra.length) throw new Error("Pass the output path for the staging Worker secrets");
    const secrets = stagingWorkerSecrets(process.env);
    try {
      writeFileSync(output, JSON.stringify(secrets), { flag: "wx", mode: 0o600 });
    } catch {
      throw new Error("Could not create the staging Worker secrets file");
    }
  } catch (error) {
    console.error(error.message);
    process.exitCode = 1;
  }
}
