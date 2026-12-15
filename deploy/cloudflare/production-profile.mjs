import { readFileSync } from "node:fs";
import { pathToFileURL } from "node:url";
import { stagesStripeCheckout, stripeCheckoutSecrets } from "./gateway-runtime.mjs";
import { isGatewayImageReference } from "./production-release.mjs";

export function activeVersion(deployments) {
  const active = [...deployments].sort((a, b) => Date.parse(b.created_on) - Date.parse(a.created_on))[0];
  const version = active?.versions?.[0];
  if (active?.versions?.length !== 1 || version?.percentage !== 100 ||
      !/^[\da-f]{8}(?:-[\da-f]{4}){3}-[\da-f]{12}$/i.test(version.version_id)) {
    throw new Error("Production must have a single active Worker version to preserve its inference profile");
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
  if (!/^[a-f0-9]{40}$/.test(revision ?? "") || !isGatewayImageReference(image, accountId)) {
    throw new Error("The active Worker does not identify a verified gateway image and revision");
  }
  if (disabled !== undefined && disabled !== "true" && disabled !== "false") {
    throw new Error("The active Worker has an unsupported BYOK and Workflows setting");
  }
  return { revision, image, disabled: disabled === "true" };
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

export function verifyProductionSecrets(vars, inventory, retainedVersion) {
  if (!Array.isArray(inventory)) throw new Error("Cloudflare did not return a Worker secret inventory");
  const activeBindings = retainedVersion?.resources?.bindings ?? [];
  const configured = (name) => vars[name] ?? (retainedVersion && plainBinding(retainedVersion, name));
  const encrypted = new Set(inventory.filter((binding) => binding.type === "secret_text").map((binding) => binding.name));
  const required = ["DATABASE_URL", "SESSION_SECRET", "TOKENCRAFT_DEMO_PAYLOAD_KEY", "TOKENCRAFT_ARTCRAFT_CLIENT_SECRET"];
  const fal = configured("TOKENCRAFT_PROVIDER_CATALOG");
  const artcraft = configured("TOKENCRAFT_ARTCRAFT_INFERENCE");
  if (fal) required.push("FAL_KEY");
  if (artcraft) required.push("TOKENCRAFT_PROVIDER_CREDENTIAL_KEY");
  if (stagesStripeCheckout(configured("TOKENCRAFT_STRIPE_CHECKOUT"))) required.push(...stripeCheckoutSecrets);

  const imports = configured("TOKENCRAFT_STORAGE_CRAFT_ORIGIN");
  const managed = configured("TOKENCRAFT_MANAGED_STORAGE_ORIGIN");
  if ((imports || managed) && !(fal || artcraft)) {
    throw new Error("Enable fal or ArtCraft inference before configuring Storage Craft import or managed storage");
  }
  if (imports) {
    required.push("TOKENCRAFT_STORAGE_CRAFT_APP_SECRET");
    const access = ["TOKENCRAFT_STORAGE_CRAFT_ACCESS_CLIENT_ID", "TOKENCRAFT_STORAGE_CRAFT_ACCESS_CLIENT_SECRET"];
    const present = new Set([...Object.keys(vars), ...activeBindings.map(({ name }) => name), ...inventory.map(({ name }) => name)]);
    if (access.some((name) => present.has(name))) required.push(...access);
  }
  if (managed) required.push("TOKENCRAFT_MANAGED_STORAGE_SECRET");

  const missing = required.filter((name) => !encrypted.has(name));
  if (missing.length) throw new Error(`Missing encrypted Worker secrets: ${missing.join(", ")}`);
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href === import.meta.url) {
  const [, , mode, parameter, retainedFile] = process.argv;
  try {
    if (mode === "active-version") {
      console.log(activeVersion(JSON.parse(readFileSync(0, "utf8"))));
    } else if (mode === "active-gateway") {
      console.log(JSON.stringify(activeGateway(JSON.parse(readFileSync(0, "utf8")), process.env.CLOUDFLARE_ACCOUNT_ID)));
    } else if (mode === "verify-secrets") {
      const { vars } = JSON.parse(readFileSync(parameter, "utf8"));
      const inventory = JSON.parse(readFileSync(0, "utf8"));
      const retained = retainedFile ? JSON.parse(readFileSync(retainedFile, "utf8")) : undefined;
      verifyProductionSecrets(vars, inventory, retained);
    } else {
      const stripeMode = parameter ?? "off";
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
