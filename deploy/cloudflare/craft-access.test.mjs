import test from "node:test";
import assert from "node:assert/strict";
import { createHmac } from "node:crypto";
import { craftRequest, bridgeKey, proofHeader } from "./craft-access.mjs";

const env = {CONSOLE_ORIGIN:"https://token.example", SESSION_SECRET:"local fixture only"};
const user = "usr_2n1t201rmv87aae5j4csam8000";
const project = "proj_2n1t201rmv87aae5j4csam8000";
const req = (path, extra = {}, options = {}) => new Request("https://tokencraft.internal" + path,
  {headers: {"x-craft-user":user, "authorization":"Bearer unrelated", "cookie":"private", ...extra}, ...options});

test("Craft ID maps to its exact issuer subject and proof with no public credentials", async () => {
  const request = await craftRequest(env, req("/v1/usage?group_by=day"));
  assert.equal(request.url, env.CONSOLE_ORIGIN + "/v1/usage?group_by=day");
  assert.equal(request.redirect, "manual");
  assert.deepEqual([...request.headers.keys()], [proofHeader]);
  const value = request.headers.get(proofHeader);
  assert.match(value, /^550e8400-e29b-41d4-a716-446655440000\.\.usage\.\d+\./);
  const claim = value.slice(0, value.lastIndexOf("."));
  assert.equal(value.split(".").pop(), createHmac("sha256", await bridgeKey(env)).update(claim).digest("base64"));
  assert.equal(await craftRequest(env, req("/v1/usage?group_by=day",{"x-craft-user":user.toUpperCase()})),null);
});

test("private transport denies other origins, unpinned requests, billing and arbitrary filters", async () => {
  for (const path of ["/v1/images/job", "/v1/usage?project_id=other","/v1/billing/craft-wallet","/mcp","/v1/key"]) {
    assert.equal(await craftRequest(env,req(path)),null);
  }
  assert.equal(await craftRequest(env,new Request("https://example.org/v1/usage?group_by=day",{headers:{"x-craft-user":user}})),null);
  assert.equal(await craftRequest(env,req("/v1/images",{"x-craft-project":project},{method:"POST"})),null);
  const status = await craftRequest(env,req("/v1/images/job",{"x-craft-project":project}));
  assert.ok(status.headers.get(proofHeader).includes("." + project + ".read."));
});

test("private generation requires a capped quote, pinned project and deliberate spend enablement", async () => {
  const spending = { ...env, TOKENCRAFT_CRAFT_MCP_SPEND: "true" };
  const post = (input, idempotency) => req("/v1/images", {
    "x-craft-project": project, ...(idempotency && { "idempotency-key": idempotency }),
  }, { method: "POST", body: JSON.stringify(input) });
  const preview = { model: "consumer_image", prompt: "Test", max_total_usd_nanos: 25000000, dry_run: true };
  assert.equal(await craftRequest(env, post(preview)), null);
  assert.equal(await craftRequest(spending, post({ ...preview, max_total_usd_nanos: 0 })), null);
  const quote = await craftRequest(spending, post(preview));
  assert.match(quote.headers.get(proofHeader), /\.submit\./);
  assert.equal(quote.headers.has("authorization"), false);
  const submit = { ...preview, dry_run: false, quote_id: "signed" };
  assert.equal(await craftRequest(spending, post(submit)), null);
  const replay = crypto.randomUUID();
  assert.equal((await craftRequest(spending, post(submit, replay))).headers.get("idempotency-key"), replay);
});
