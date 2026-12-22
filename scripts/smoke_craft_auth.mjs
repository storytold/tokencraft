import assert from "node:assert/strict";
import { pathToFileURL } from "node:url";

export const checks = [
  "brokered_sign_in",
  "browser_session_reuse",
  "existing_user_and_roles",
  "non_admin_remains_restricted",
  "issuer_revocation",
  "fresh_sign_in",
];

function cookieJar(origins) {
  const cookies = new Map(origins.map(origin => [origin, new Map()]));
  return async (url, options = {}) => {
    const jar = cookies.get(url.origin);
    assert.ok(jar, "unexpected sign-in origin");
    const headers = new Headers(options.headers);
    if (jar.size) headers.set("Cookie", [...jar].map(([key, value]) => `${key}=${value}`).join("; "));
    const response = await fetch(url, {
      ...options, headers, redirect: "manual", cache: "no-store", signal: AbortSignal.timeout(10_000),
    });
    for (const cookie of response.headers.getSetCookie()) {
      const pair = cookie.split(";", 1)[0];
      const delimiter = pair.indexOf("=");
      const name = pair.slice(0, delimiter);
      const value = pair.slice(delimiter + 1);
      if (value) jar.set(name, value);
      else jar.delete(name);
    }
    return response;
  };
}

function location(response, base) {
  assert.ok([302, 303].includes(response.status), `expected sign-in redirect, got ${response.status} at ${base.pathname}`);
  const destination = response.headers.get("Location");
  assert.ok(destination, "missing sign-in redirect");
  return new URL(destination, base);
}

function post(origin, body) {
  return { method: "POST", headers: { Origin: origin, "Content-Type": "application/json" }, body: JSON.stringify(body) };
}

function endpoint(value, name) {
  const url = new URL(value);
  const local = url.hostname === "127.0.0.1" || url.hostname === "localhost";
  assert.ok((url.protocol === "https:" || (url.protocol === "http:" && local)) &&
    !url.username && !url.password && !url.search && !url.hash, `invalid ${name}`);
  return url;
}

async function startSignIn(request, app, id, clientId) {
  const start = await request(new URL("/v1/auth/craft/start", app), post(app.origin, { action: "sign_in" }));
  assert.equal(start.status, 200, "start the Craft Auth browser flow");
  const authorize = new URL((await start.json()).authorization_url);
  assert.ok(authorize.origin === id.origin && authorize.pathname === id.pathname + "/protocol/openid-connect/auth"
    && !authorize.username && !authorize.password && !authorize.hash, "unexpected Craft ID authorization endpoint");
  const expected = {
    redirect_uri: new URL("/v1/auth/craft/callback", app).href,
    response_type: "code", code_challenge_method: "S256",
    ...(clientId && { client_id: clientId }),
  };
  assert.ok(!authorize.searchParams.has("prompt") && !authorize.searchParams.has("max_age"),
    "ordinary sign-in must allow Craft ID session reuse");
  for (const [name, value] of Object.entries(expected)) {
    const values = authorize.searchParams.getAll(name);
    assert.ok(values.length === 1 && values[0] === value, `unexpected Craft ID ${name}`);
  }
  return authorize;
}

export async function smokeCraftAuth({ consoleOrigin, issuer, email, password, userId, memberships }) {
  const app = endpoint(consoleOrigin, "TokenCraft origin");
  const id = endpoint(issuer, "Craft ID issuer");
  assert.equal(app.pathname, "/");
  assert.match(id.pathname, /^\/realms\/[^/]+$/);
  assert.notEqual(id.origin, app.origin);
  assert.ok(email && password && userId, "configure the disposable sign-in fixture");
  assert.ok(Array.isArray(memberships) && memberships.some(item => item.role === "member"),
    "the fixture must include an existing non-admin workspace membership");
  const request = cookieJar([app.origin, id.origin]);
  const api = path => new URL(path, app);
  const availability = await request(api("/v1/auth/craft"));
  assert.equal(availability.status, 200, "Craft Auth availability");
  const settings = await availability.json();
  assert.equal(settings.enabled, true);
  assert.equal(settings.legacy_sign_in, false, "hosted sign-in must require Craft Auth");

  async function signIn(authorize) {
    let next = location(await request(authorize), authorize);
    assert.equal(next.origin, id.origin);
    assert.ok(next.pathname.startsWith(id.pathname + "/interaction/"), "unexpected password form");
    const form = (body) => ({ method: "POST", headers: { Origin: id.origin }, body: new URLSearchParams(body) });
    const page = await request(next);
    assert.equal(page.status, 200, "issuer sign-in page");
    await page.body?.cancel();
    next = location(await request(next, form({ method: "password", email, password })), next);
    for (let redirects = 0; next.origin === id.origin && redirects < 6; redirects++) {
      const method = next.pathname.startsWith(id.pathname + "/interaction/") && !next.pathname.endsWith("/resume")
        ? form({ consent: "yes" }) : undefined;
      next = location(await request(next, method), next);
    }
    await finishSignIn(next);
  }

  async function finishSignIn(next) {
    assert.equal(next.origin, app.origin);
    assert.equal(next.pathname, "/v1/auth/craft/callback");
    assert.ok(next.searchParams.has("code") && !next.searchParams.has("error"), "expected an authorization code");
    const returned = await request(next);
    const destination = location(returned, next);
    assert.equal(destination.origin, app.origin);
    if (destination.pathname === "/login" && destination.searchParams.get("craft") === "confirm") {
      const confirmed = await request(api("/v1/auth/craft/confirm"), post(app.origin, { confirmed: true }));
      assert.equal(confirmed.status, 204, "link the already-proven TokenCraft profile");
    } else {
      assert.equal(destination.pathname, "/dashboard", "expected an existing profile, not a new profile or retry");
    }
  }

  const workspaceRoles = (items) => items.map(({ account_id, role }) => [account_id, role])
    .sort(([left], [right]) => left.localeCompare(right));
  async function verifyExistingAccess() {
    const profile = await request(api("/v1/auth/me"));
    assert.equal(profile.status, 200, "read the existing TokenCraft profile");
    assert.ok((await profile.json()).user?.id === userId, "TokenCraft user ID changed");
    const accounts = await request(api("/v1/accounts"));
    assert.equal(accounts.status, 200, "read existing workspace memberships");
    const actual = workspaceRoles((await accounts.json()).accounts);
    assert.ok(JSON.stringify(actual) === JSON.stringify(workspaceRoles(memberships)), "workspace IDs or roles changed");
    for (const { account_id, role } of memberships) {
      if (role !== "member") continue;
      const invitations = api(`/v1/accounts/${encodeURIComponent(account_id)}/invitations`);
      const denied = await request(invitations);
      assert.equal(denied.status, 403, "an existing member must still lack admin access");
      await denied.body?.cancel();
    }
  }

  const firstAttempt = await startSignIn(request, app, id);
  const secondAttempt = await startSignIn(request, app, id);
  await signIn(firstAttempt);
  // The same browser should reach the app callback without a second interaction.
  await finishSignIn(location(await request(secondAttempt), secondAttempt));
  await verifyExistingAccess();
  const sessionEndpoint = path => new URL(id.href + "/account/credentials/sessions" + path);
  const sessions = await request(sessionEndpoint(""));
  assert.equal(sessions.status, 200, "list the current fixture issuer session");
  const current = (await sessions.json()).sessions.find(session => session.current);
  assert.ok(current?.id, "issuer did not return the current fixture session");
  const revoked = await request(sessionEndpoint("/revoke"), post(id.origin, { session: current.id }));
  assert.equal(revoked.status, 200, "revoke the fixture issuer session");
  const denied = await request(api("/v1/auth/me"));
  assert.equal(denied.status, 401, "the same TokenCraft session must be denied after issuer revocation");
  await signIn(await startSignIn(request, app, id));
  await verifyExistingAccess();
  return { checks };
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href === import.meta.url) {
  try {
    if (process.argv[2] === "--production-start") {
      const app = endpoint(process.env.PRODUCTION_ORIGIN, "TokenCraft origin");
      const id = new URL("https://auth.craft.ing/realms/artcraft");
      await startSignIn(cookieJar([app.origin]), app, id, "craft-tokencraft");
      console.log("PASS hosted Craft Auth SSO parameters, client, callback and PKCE");
    } else {
      const result = await smokeCraftAuth({
        consoleOrigin: process.env.TOKENCRAFT_STAGING_CONSOLE_ORIGIN,
        issuer: process.env.TOKENCRAFT_CRAFT_IDENTITY_ISSUER,
        email: process.env.TOKENCRAFT_STAGING_FIXTURE_EMAIL,
        password: process.env.TOKENCRAFT_STAGING_FIXTURE_PASSWORD,
        userId: process.env.TOKENCRAFT_STAGING_FIXTURE_USER_ID,
        memberships: JSON.parse(process.env.TOKENCRAFT_STAGING_FIXTURE_MEMBERSHIPS || "null"),
      });
      console.log(JSON.stringify(result));
    }
  } catch (error) {
    console.error(error instanceof assert.AssertionError ? error.message : "Craft Auth smoke could not reach or read the sign-in flow");
    process.exitCode = 1;
  }
}
