import { expect, test } from "@playwright/test";

const prismScene = /\/PrismScene[-.][^/]+\.js$/;
const heroStill = /\/brand\/tokencraft-hero-centered-prism(?:-light)?\.webp$/;

test.beforeEach(async ({ page }) => {
  await page.addInitScript(() => {
    const getContext = HTMLCanvasElement.prototype.getContext;
    Object.defineProperty(HTMLCanvasElement.prototype, "getContext", {
      value(this: HTMLCanvasElement, ...args: unknown[]) {
        if (args[0] === "webgl2") {
          sessionStorage.setItem("webgl-probed", "true");
          return {};
        }
        return Reflect.apply(getContext, this, args);
      },
    });
  });
});

for (const scenario of [
  { name: "narrow viewport", viewport: { width: 320, height: 720 }, reducedMotion: "no-preference" },
  { name: "reduced motion", viewport: { width: 1280, height: 800 }, reducedMotion: "reduce" },
] as const) {
  test(`landing uses static art with ${scenario.name}`, async ({ page }) => {
    await page.setViewportSize(scenario.viewport);
    await page.emulateMedia({ reducedMotion: scenario.reducedMotion });
    const sceneRequests: string[] = [];
    page.on("request", request => {
      if (prismScene.test(new URL(request.url()).pathname)) sceneRequests.push(request.url());
    });

    await page.goto("/");
    const hero = page.getByRole("img", { name: /centered diamond prism/ });
    await expect(hero).toBeVisible();
    await expect.poll(() => hero.evaluate((image: HTMLImageElement) => image.naturalWidth)).toBeGreaterThan(0);
    await page.getByRole("heading", { name: "The best part? It’s open source." }).scrollIntoViewIfNeeded();
    await expect(page.getByRole("button", { name: /prism animation/ })).toHaveCount(0);
    expect(await page.evaluate(() => sessionStorage.getItem("webgl-probed"))).toBeNull();
    expect(sceneRequests).toEqual([]);
  });
}

test("landing stays navigable when the desktop scene fails to load", async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.emulateMedia({ reducedMotion: "no-preference" });
  const isScene = (url: URL) => prismScene.test(url.pathname);
  await page.route(isScene, (route) => route.abort());

  await Promise.all([
    page.waitForEvent("requestfailed", (request) => isScene(new URL(request.url()))),
    page.goto("/"),
  ]);
  await expect(page.getByRole("img", { name: /centered diamond prism/ })).toBeVisible();
  await expect(page.getByRole("button", { name: /prism animation/ })).toHaveCount(0);
  await page.getByRole("link", { name: "Explore models", exact: true }).click();
  await expect(page).toHaveURL(/\/models$/);
});

test("landing skips the WebGL probe and scene download with data saving enabled", async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.emulateMedia({ reducedMotion: "no-preference" });
  await page.addInitScript(() => {
    Object.defineProperty(navigator, "connection", { value: Object.assign(new EventTarget(), { saveData: true }) });
  });
  const requests: string[] = [];
  page.on("request", request => {
    if (prismScene.test(new URL(request.url()).pathname)) requests.push(request.url());
  });
  await page.goto("/");
  await expect(page.getByRole("img", { name: /centered diamond prism/ })).toBeVisible();
  await page.getByRole("heading", { name: "The best part? It’s open source." }).scrollIntoViewIfNeeded();
  await expect(page.getByRole("button", { name: /prism animation/ })).toHaveCount(0);
  expect(await page.evaluate(() => sessionStorage.getItem("webgl-probed"))).toBeNull();
  expect(requests).toEqual([]);
});

test("landing waits for the static art and idle after load before requesting the desktop scene", async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.emulateMedia({ reducedMotion: "no-preference" });
  await page.addInitScript(() => {
    let nextId = 0;
    const idleCallbacks = new Map<number, IdleRequestCallback>();
    window.requestIdleCallback = (callback) => {
      idleCallbacks.set(++nextId, callback);
      document.documentElement.dataset.idleQueued = String(nextId);
      return nextId;
    };
    window.cancelIdleCallback = (id) => {
      idleCallbacks.delete(id);
      document.documentElement.dataset.idleCancelled = String(id);
    };
    window.addEventListener("fixture-idle", () => {
      const queued = [...idleCallbacks.values()];
      idleCallbacks.clear();
      for (const callback of queued) callback({ didTimeout: false, timeRemaining: () => 50 });
    });
  });
  let releaseArt!: () => void;
  const stillHeld = new Promise<void>(resolve => { releaseArt = resolve; });
  const isScene = (url: URL) => prismScene.test(url.pathname);
  await page.route(url => heroStill.test(url.pathname), async route => {
    await stillHeld;
    await route.continue();
  });
  await page.route(isScene, route => route.abort());

  await page.goto("/", { waitUntil: "domcontentloaded" });
  const hero = page.getByRole("img", { name: /centered diamond prism/ });
  try {
    await expect(hero).toBeVisible();
    expect(await page.evaluate(() => sessionStorage.getItem("webgl-probed"))).toBeNull();
  } finally {
    releaseArt();
  }
  await page.waitForLoadState("load");
  await expect(page.locator("html")).toHaveAttribute("data-idle-queued", "1");
  await page.emulateMedia({ reducedMotion: "reduce" });
  await expect(page.locator("html")).toHaveAttribute("data-idle-cancelled", "1");
  await page.evaluate(() => window.dispatchEvent(new Event("fixture-idle")));
  expect(await page.evaluate(() => sessionStorage.getItem("webgl-probed"))).toBeNull();

  await page.emulateMedia({ reducedMotion: "no-preference" });
  await expect(page.locator("html")).toHaveAttribute("data-idle-queued", "2");
  await Promise.all([
    page.waitForEvent("requestfailed", request => isScene(new URL(request.url()))),
    page.evaluate(() => window.dispatchEvent(new Event("fixture-idle"))),
  ]);
  await expect(hero).toBeVisible();
});
