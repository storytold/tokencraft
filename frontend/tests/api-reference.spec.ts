import { expect, test } from "@playwright/test";

test("API reference links follow the console release revision", async ({ page, request }) => {
  const manifest = await request.get("/release.json");
  const release = manifest.headers()["content-type"]?.startsWith("application/json") ? await manifest.json() : null;
  const source = `https://github.com/storytold/tokencraft/blob/${release?.source_revision ?? "main"}/`;

  await page.goto("/docs/api/get/v1/catalog/models");
  await expect(page.getByRole("link", { name: /^OpenAPI .* snapshot$/ }))
    .toHaveAttribute("href", source + "contracts/openapi.json");

  await page.goto("/docs/api/post/v1/model-requests");
  await expect(page.getByRole("link", { name: "Handler source" }))
    .toHaveAttribute("href", source + "crates/bin/api-gateway/src/gateway_demo/handlers.rs");
});
