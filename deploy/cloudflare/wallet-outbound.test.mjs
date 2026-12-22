import assert from "node:assert/strict";
import test from "node:test";
import { walletHost } from "./gateway-runtime.mjs";
import { forwardWalletRead } from "./wallet-outbound.mjs";

test("the Wallet binding forwards only scoped billing reads to the private service", async () => {
  const forwarded = [];
  const service = { fetch: async request => {
    forwarded.push(request);
    return new Response("ok");
  } };
  const origin = `http://${walletHost}`;
  const headers = {
    "X-Craft-Linked-Subject": "https://id.example/realms/artcraft#fixture",
    "X-Craft-Local-User": "user_fixture",
    "X-Craft-Client": "other",
    "Cookie": "other-session",
    "Authorization": "untrusted",
  };
  for (const [method, url] of [
    ["POST", origin + "/v1/topups"],
    ["GET", origin + "/metrics"],
    ["GET", origin + "/readyz"],
    ["GET", "http://another-host.invalid/v2/wallet"],
    ["GET", origin + "/v2/wallet?owner=another"],
  ]) {
    assert.equal((await forwardWalletRead(new Request(url, { method, headers }), service, "key")).status, 404);
  }
  assert.equal((await forwardWalletRead(new Request(origin + "/v2/wallet"), service, "key")).status, 401);
  for (const path of ["/v2/wallet", "/v2/wallet/history?limit=2", "/v1/topups?limit=25", "/v1/topups/topup_fixture"]) {
    const response = await forwardWalletRead(new Request(origin + path, { headers }), service, "key");
    assert.equal(response.status, 200);
    const request = forwarded.at(-1);
    assert.equal(request.url, "https://craft-wallet.craft-wallet.svc.cluster.local" + path);
    assert.equal(request.redirect, "manual");
    assert.equal(request.headers.get("x-craft-client"), "tokencraft");
    assert.equal(request.headers.get("x-craft-local-user"), "user_fixture");
    assert.equal(request.headers.get("authorization"), "Bearer key");
    assert.equal(request.headers.get("cookie"), null);
  }
  assert.equal(forwarded.length, 4);
});
