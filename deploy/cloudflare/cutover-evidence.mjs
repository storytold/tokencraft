import { readFileSync } from "node:fs";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { checks } from "../../scripts/smoke_craft_auth.mjs";
import { isStagingOrigin, stagingConsole } from "./production-config.mjs";

const pinnedImage = /^registry\.cloudflare\.com\/[a-f0-9]{32}\/tokencraft-gateway@sha256:[a-f0-9]{64}$/;

export function verifyCutoverEvidence(staging, authenticated, { revision, image, origin }) {
  const expectedOrigin = stagingConsole(origin).origin;
  const issuer = URL.parse(staging?.issuer ?? "");
  if (!/^[a-f0-9]{40}$/.test(revision ?? "") || !pinnedImage.test(image ?? "") ||
      staging?.source_revision !== revision || staging.image !== image || staging.staging_origin !== expectedOrigin ||
      !isStagingOrigin(issuer?.origin) || issuer.origin === expectedOrigin ||
      !/^\/realms\/[^/]+$/.test(issuer.pathname) || issuer.href !== issuer.origin + issuer.pathname) {
    throw new Error("The authenticated staging release must match the gateway image, revision, and staging origin");
  }
  if (!Array.isArray(authenticated?.checks) || authenticated.checks.length !== checks.length ||
      !checks.every(check => authenticated.checks.includes(check))) {
    throw new Error("The staging run must verify Craft Auth sign-in, existing access, and issuer revocation");
  }
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href === import.meta.url) {
  try {
    const directory = process.argv[2];
    verifyCutoverEvidence(
      JSON.parse(readFileSync(join(directory, "staging-release.json"), "utf8")),
      JSON.parse(readFileSync(join(directory, "authenticated.json"), "utf8")),
      { revision: process.env.RELEASE_REVISION, image: process.env.GATEWAY_IMAGE, origin: process.env.STAGING_ORIGIN },
    );
    console.log("The gateway and authenticated staging checks match this release.");
  } catch (error) {
    console.error(error instanceof SyntaxError || error instanceof TypeError || error.code
      ? "Could not read the authenticated staging release" : error.message);
    process.exitCode = 1;
  }
}
