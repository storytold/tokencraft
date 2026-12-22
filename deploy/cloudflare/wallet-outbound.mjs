import { walletHost } from "./gateway-runtime.mjs";

const origin = "https://craft-wallet.craft-wallet.svc.cluster.local";
const receipts = /^\/v1\/topups\/[A-Za-z0-9][A-Za-z0-9_-]{0,127}$/;

export async function forwardWalletRead(request, service, credential) {
  const url = new URL(request.url);
  const paginated = url.pathname === "/v2/wallet/history" || url.pathname === "/v1/topups";
  if (url.origin !== `http://${walletHost}` || url.username || url.password ||
      request.method !== "GET" ||
      !(paginated || url.pathname === "/v2/wallet" || receipts.test(url.pathname)) ||
      (!paginated && url.search)) {
    return new Response(null, { status: 404 });
  }

  const subject = request.headers.get("X-Craft-Linked-Subject");
  const localUser = request.headers.get("X-Craft-Local-User");
  if (!subject || !localUser) return new Response(null, { status: 401 });
  const target = new URL(url.pathname + url.search, origin);
  return service.fetch(new Request(target, {
    method: "GET",
    redirect: "manual",
    headers: {
      Authorization: "Bearer " + credential,
      "X-Craft-Client": "tokencraft",
      "X-Craft-Linked-Subject": subject,
      "X-Craft-Local-User": localUser,
    },
  }));
}
