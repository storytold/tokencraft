export const gatewayRoutes = [
  "/health",
  "/ready",
  "/openapi.json",
  "/v1",
  "/v1/*",
  "/mcp",
  "/mcp/*",
  "/.well-known/oauth-authorization-server",
  "/.well-known/oauth-protected-resource/mcp",
];

export const releaseManifestRoute = "/release.json";

// The static asset binding can supply its default revalidation policy during a rollout.
export async function releaseManifest(assets, request) {
  const asset = await assets.fetch(request);
  const response = new Response(asset.body, asset);
  response.headers.set("Cache-Control", "no-store");
  return response;
}
