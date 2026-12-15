import { fileURLToPath } from "node:url";
import { expect, test } from "@playwright/test";

const operationsAssets = new URL("../../deploy/monitoring/web/", import.meta.url);
const files = new Map([
  ["/", "index.html"], ["/console.js", "console.js"], ["/logs.js", "logs.js"],
  ["/console.css", "console.css"], ["/tokencraft-mark.svg", "tokencraft-mark.svg"],
]);

test("Operations expires paused observations and recovers on manual refresh", async ({ page }) => {
  const now = new Date("2026-12-13T12:00:00Z");
  let observedAt = now.getTime() / 1000;
  let overviewCalls = 0;
  let overviewStatus = 200;
  let overviewStalled = false;
  await page.clock.install({ time: now });
  await page.addInitScript(() => {
    const timeout = AbortSignal.timeout;
    AbortSignal.timeout = milliseconds => timeout.call(AbortSignal, Math.min(milliseconds, 500));
  });
  await page.route("http://operations.test/**", async route => {
    const path = new URL(route.request().url()).pathname;
    const asset = files.get(path);
    if (asset) return route.fulfill({ path: fileURLToPath(new URL(asset, operationsAssets)) });
    if (path === "/api/preflight") return route.fulfill({ json: { enabled: false, jobs: [] } });
    if (path !== "/api/overview") return route.fulfill({ status: 404 });
    overviewCalls++;
    if (overviewStalled) return;
    if (overviewStatus !== 200) return route.fulfill({ status: overviewStatus });
    return route.fulfill({ json: {
      snapshot: {
        observed_at: observedAt,
        cells: { hosted: { status: "not_configured", scopes: {}, providers: [] } },
        targets: {
          gateway: {
            id: "gateway", cell: "hosted", kind: "gateway", status: "up", latency_ms: 10,
            signals: {
              export_snapshot_write_active: 1, export_snapshot_write_capacity: 2,
              export_snapshot_write_account_capacity: 1, export_snapshot_write_rejected_total: 7,
            },
          },
        },
      },
      incidents: [], interval_seconds: 30, fresh_for_seconds: 8, stale: false,
    } });
  });

  await page.goto("http://operations.test/");
  await expect(page.getByText("Collector live", { exact: true })).toBeVisible();
  const gateway = page.locator("#targets").getByRole("row").filter({ hasText: "gateway" });
  await expect(gateway).toContainText("snapshot writes 1 / 2");
  await expect(gateway).toContainText("snapshot write rejections 7");
  await page.getByRole("button", { name: "Auto-refresh" }).click();
  await page.clock.fastForward(31_000);
  await expect(page.getByText("Stale sample", { exact: true })).toBeVisible();
  expect(overviewCalls).toBe(1);

  const refresh = page.getByRole("button", { name: "Refresh", exact: true });
  overviewStalled = true;
  const failedRequest = page.waitForEvent("requestfailed", request => new URL(request.url()).pathname === "/api/overview");
  await refresh.click();
  await failedRequest;
  await expect(page.getByText("Refresh failed", { exact: true })).toBeVisible();
  await expect(refresh).toBeEnabled();

  overviewStalled = false;
  overviewStatus = 503;
  await refresh.click();
  await expect.poll(() => overviewCalls).toBe(3);
  await expect(refresh).toBeEnabled();

  overviewStatus = 200;
  observedAt += 31;
  await refresh.click();
  await expect(page.getByText("Collector live", { exact: true })).toBeVisible();
  await expect(page.locator("#sample-time")).toHaveAttribute("datetime", "2026-12-13T12:00:31.000Z");
  expect(overviewCalls).toBe(4);
});

test("Operations can page through more than 200 open incidents on mobile", async ({ page }) => {
  const observedAt = Math.floor(Date.now() / 1000);
  const incidents = Array.from({ length: 201 }, (_, index) => ({
    key: `provider/east/fixture-${index + 1}`, title: `Provider incident ${index + 1}`,
    opened_at: observedAt - 10, resolved_at: null,
  }));
  await page.setViewportSize({ width: 390, height: 844 });
  await page.route("http://operations.test/**", async route => {
    const path = new URL(route.request().url()).pathname;
    const asset = files.get(path);
    if (asset) return route.fulfill({ path: fileURLToPath(new URL(asset, operationsAssets)) });
    if (path === "/api/preflight") return route.fulfill({ json: { enabled: false, jobs: [] } });
    if (path !== "/api/overview") return route.fulfill({ status: 404 });
    return route.fulfill({ json: {
      snapshot: {
        observed_at: observedAt,
        cells: { east: { status: "not_configured", scopes: {}, providers: [] } },
        targets: {},
      },
      incidents: [...incidents, { key: "probe/recovered", title: "Recovered probe",
        opened_at: observedAt - 60, resolved_at: observedAt - 30 }],
      interval_seconds: 30, fresh_for_seconds: 90, stale: false,
    } });
  });

  await page.goto("http://operations.test/#incidents");
  const table = page.getByRole("table", { name: "incident table" });
  const next = page.getByRole("button", { name: "Next", exact: true });
  const previous = page.getByRole("button", { name: "Previous", exact: true });
  const range = page.locator("#incident-range");
  await expect(page.locator("#nav-incidents")).toHaveText("201");
  await expect(range).toHaveText("1–50 of 202");
  await expect(table.getByRole("row")).toHaveCount(51);
  await expect(previous).toBeDisabled();
  for (let pageNumber = 2; pageNumber <= 5; pageNumber++) await next.press("Enter");
  await expect(range).toHaveText("201–202 of 202");
  await expect(table.getByRole("cell", { name: "Provider incident 201" })).toBeVisible();
  await expect(next).toBeDisabled();
  await previous.click();
  await expect(range).toHaveText("151–200 of 202");

  const filter = page.getByRole("combobox", { name: "Show" });
  await filter.selectOption("resolved");
  await expect(next).toBeHidden();
  await expect(table.getByRole("row")).toHaveCount(2);
  await expect(table.getByRole("cell", { name: "Recovered probe" })).toBeVisible();
  await filter.selectOption("open");
  await expect(range).toHaveText("1–50 of 201");
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(390);
});
