import { readFileSync } from "node:fs";
import { pathToFileURL } from "node:url";
import { stagesStripeCheckout } from "./gateway-runtime.mjs";
import { stagingConsole } from "./production-config.mjs";

export function activeVersion(deployments) {
  const active = [...deployments].sort((a, b) => Date.parse(b.created_on) - Date.parse(a.created_on))[0];
  const version = active?.versions?.[0];
  if (active?.versions?.length !== 1 || version?.percentage !== 100 ||
      !/^[\da-f]{8}(?:-[\da-f]{4}){3}-[\da-f]{12}$/i.test(version.version_id)) {
    throw new Error("Production must have a single active Worker version to plan the release");
  }
  return version.version_id;
}

function plainBinding(version, name) {
  const bindings = version?.resources?.bindings;
  if (!Array.isArray(bindings)) throw new Error("The active Worker configuration is unavailable");
  const matches = bindings.filter((binding) => binding.name === name);
  if (matches.length > 1 ||
      (matches.length === 1 && (matches[0].type !== "plain_text" || typeof matches[0].text !== "string"))) {
    throw new Error(`The active Worker has an unsupported ${name} binding`);
  }
  return matches[0]?.text;
}

export function activeGateway(version, accountId) {
  const revision = plainBinding(version, "SOURCE_REVISION");
  const image = plainBinding(version, "TOKENCRAFT_GATEWAY_IMAGE");
  const disabled = plainBinding(version, "TOKENCRAFT_DISABLE_BYOK_AND_WORKFLOWS");
  const prefix = `registry.cloudflare.com/${accountId}/tokencraft-gateway@sha256:`;
  if (!/^[a-f0-9]{32}$/.test(accountId ?? "") || !/^[a-f0-9]{40}$/.test(revision ?? "") ||
      !image?.startsWith(prefix) || !/^[a-f0-9]{64}$/.test(image.slice(prefix.length))) {
    throw new Error("The active Worker does not identify a verified gateway image and revision");
  }
  if (disabled !== undefined && disabled !== "true" && disabled !== "false") {
    throw new Error("The active Worker has an unsupported BYOK and Workflows setting");
  }
  return { revision, image, disabled: disabled === "true" };
}

export function cutoverStagingOrigin(version, { enabled, event, confirmed, withoutStaging, releaseRevision, gatewayRevision, origin }) {
  const activeOrigin = plainBinding(version, "TOKENCRAFT_CRAFT_IDENTITY_ORIGIN");
  const activeIssuer = plainBinding(version, "TOKENCRAFT_CRAFT_IDENTITY_ISSUER");
  const activeService = plainBinding(version, "TOKENCRAFT_CRAFT_IDENTITY_VPC_SERVICE_ID");
  if (activeOrigin && activeIssuer && activeService) {
    if (!enabled) throw new Error("Keep Craft Auth enabled for releases after the cutover");
    return undefined;
  }
  if (!enabled && !activeOrigin && !activeIssuer && !activeService) return undefined;
  if (event !== "workflow_dispatch" || (confirmed !== "true" && !withoutStaging)) {
    throw new Error("Dispatch the first Craft Auth cutover manually and select the verification path");
  }
  if (!/^[a-f0-9]{40}$/.test(releaseRevision ?? "") || gatewayRevision !== releaseRevision) {
    throw new Error("The first Craft Auth cutover must use the same source revision for the console and gateway");
  }
  return withoutStaging ? undefined : stagingConsole(origin).origin;
}

export function productionProfile(mode, version) {
  if (mode === "none") return { fal: false, artcraft: false };
  if (mode === "fal") return { fal: true, artcraft: false };
  if (mode === "artcraft") return { fal: false, artcraft: true };
  if (mode === "both") return { fal: true, artcraft: true };
  if (mode !== "preserve") throw new Error("Unknown Cloudflare inference profile");
  const bindings = version?.resources?.bindings;
  if (!Array.isArray(bindings)) throw new Error("The active Worker configuration is unavailable");
  const binding = (name) => {
    const matches = bindings.filter((item) => item.name === name);
    if (matches.length > 1 || (matches.length &&
        (matches[0].type !== "plain_text" || typeof matches[0].text !== "string"))) {
      throw new Error("The active Worker has an unsupported inference configuration");
    }
    return matches[0]?.text;
  };
  const artcraft = binding("TOKENCRAFT_ARTCRAFT_INFERENCE");
  const catalog = binding("TOKENCRAFT_PROVIDER_CATALOG");
  if (artcraft !== undefined && artcraft !== "true") {
    throw new Error("The active Worker has an unsupported ArtCraft inference setting");
  }
  if (catalog !== undefined) {
    let managed;
    try {
      managed = JSON.parse(catalog);
    } catch {
      throw new Error("The active Worker has an invalid managed catalog");
    }
    const offers = Array.isArray(managed?.offers) ? managed.offers.map((offer) => offer?.id).sort() : [];
    if (managed?.version !== 1 || offers[0] !== "fal_flux_schnell" ||
        (offers.length !== 1 && !(offers.length === 2 && offers[1] === "fal_gpt_41_mini"))) {
      throw new Error("The active Worker has an unsupported managed catalog");
    }
  }
  return { fal: catalog !== undefined, artcraft: artcraft === "true" };
}

export function stripeProfile(mode, version) {
  if (mode !== "preserve") return stagesStripeCheckout(mode) ? "paused" : "off";
  const bindings = version?.resources?.bindings;
  if (!Array.isArray(bindings)) throw new Error("The active Worker configuration is unavailable");
  const stripe = bindings.filter((item) => item.name === "TOKENCRAFT_STRIPE_CHECKOUT");
  if (!stripe.length) return "off";
  if (stripe.length !== 1 || stripe[0].type !== "plain_text" ||
      !["paused", "off"].includes(stripe[0].text)) {
    throw new Error("The active Worker has an unsupported Stripe checkout setting");
  }
  return stripe[0].text;
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href === import.meta.url) {
  const [, , mode, stripeMode = "off"] = process.argv;
  try {
    if (mode === "active-version") {
      console.log(activeVersion(JSON.parse(readFileSync(0, "utf8"))));
    } else if (mode === "active-gateway") {
      console.log(JSON.stringify(activeGateway(JSON.parse(readFileSync(0, "utf8")), process.env.CLOUDFLARE_ACCOUNT_ID)));
    } else if (mode === "identity-cutover") {
      const origin = cutoverStagingOrigin(JSON.parse(readFileSync(0, "utf8")), {
        enabled: process.env.TOKENCRAFT_CRAFT_IDENTITY_ENABLED === "true",
        event: process.env.GITHUB_EVENT_NAME,
        confirmed: process.env.TOKENCRAFT_IDENTITY_REHEARSAL_CONFIRMED,
        withoutStaging: process.env.TOKENCRAFT_IDENTITY_CUTOVER_WITHOUT_STAGING === "true",
        releaseRevision: process.env.RELEASE_REVISION,
        gatewayRevision: process.argv[3],
        origin: process.env.TOKENCRAFT_STAGING_CONSOLE_ORIGIN,
      });
      if (origin) console.log(origin);
    } else {
      const version = mode === "preserve" || stripeMode === "preserve"
        ? JSON.parse(readFileSync(0, "utf8"))
        : undefined;
      const profile = productionProfile(mode, version);
      const stripe = stripeProfile(stripeMode, version);
      console.log(`TOKENCRAFT_PROVIDER_PILOT=${profile.fal}`);
      console.log(`TOKENCRAFT_ARTCRAFT_INFERENCE=${profile.artcraft}`);
      console.log(`TOKENCRAFT_STRIPE_CHECKOUT=${stripe}`);
    }
  } catch (error) {
    if (error instanceof SyntaxError) console.error("Cloudflare did not return valid release metadata");
    else console.error(error.message);
    process.exitCode = 1;
  }
}
