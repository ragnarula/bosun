/// <reference lib="dom" />
// The callbacks of `page.evaluate` and `addInitScript` run in the browser.
import { expect, test, type Page } from "@playwright/test";

test.use({ serviceWorkers: "allow" });

test("the manifest names the icons, and they load", async ({
  page,
  request,
}) => {
  await page.goto("/work");
  const href = await page.locator('link[rel="manifest"]').getAttribute("href");
  expect(href).toBe("/manifest.webmanifest");

  const manifest = (await (await request.get(href ?? "")).json()) as {
    name: string;
    start_url: string;
    display: string;
    icons: { src: string; sizes: string }[];
  };
  expect(manifest.name).toBe("Bosun");
  expect(manifest.start_url).toBe("/");
  expect(manifest.display).toBe("standalone");
  expect(manifest.icons.map((icon) => icon.sizes)).toContain("512x512");
  for (const icon of manifest.icons) {
    const response = await request.get(icon.src);
    expect(response.status(), icon.src).toBe(200);
    expect(response.headers()["content-type"]).toBe("image/png");
  }
});

/** Waits until the service worker controls the page. */
async function controlled(page: Page) {
  await page.evaluate(() => navigator.serviceWorker.ready);
  await page.waitForFunction(() => navigator.serviceWorker.controller !== null);
}

test("the worker answers the page offline after one load", async ({
  page,
  context,
}) => {
  await page.goto("/work");
  // The page keeps the signed-in account once `/me` answers.
  await expect(page.getByRole("heading", { level: 1 })).toHaveText("Work");
  await controlled(page);

  await context.setOffline(true);
  const answer = await page.goto("/");
  expect(answer?.fromServiceWorker()).toBe(true);
  await expect(page.getByRole("heading", { level: 1 })).toHaveText("Work");
  const api = await page.evaluate(() =>
    fetch("/api/v1/teams/team-a/trees").then(
      () => "answered",
      () => "failed",
    ),
  );
  expect(api).toBe("failed");
  await page.goto("/work/s/chain-session");
  await expect(page.getByRole("heading", { level: 1 })).toBeVisible();
  await context.setOffline(false);
});

test("turning notifications on subscribes with the control plane's key", async ({
  page,
  request,
}) => {
  // Headless Chromium has no push service and denies notifications, so the
  // permission and the push manager are fakes, and the push manager records
  // the key it is given.
  await page.addInitScript(() => {
    let permission: NotificationPermission = "default";
    Object.defineProperty(Notification, "permission", {
      get: () => permission,
    });
    Notification.requestPermission = async () => {
      permission = "granted";
      return permission;
    };
    const recorded = window as unknown as { subscribedKey?: number[] };
    let held: object | null = null;
    PushManager.prototype.getSubscription = async () =>
      held as PushSubscription | null;
    PushManager.prototype.subscribe = async (options) => {
      const key = options?.applicationServerKey as Uint8Array;
      recorded.subscribedKey = [...key];
      held = {
        endpoint: "https://push.test/e1",
        options: { applicationServerKey: key.buffer },
        toJSON: () => ({
          endpoint: "https://push.test/e1",
          keys: { p256dh: "p", auth: "a" },
        }),
        unsubscribe: async () => true,
      };
      return held as PushSubscription;
    };
  });
  const posted: unknown[] = [];
  await page.route("**/api/v1/teams/*/push/subscriptions", async (route) => {
    posted.push(route.request().postDataJSON());
    await route.fulfill({ status: 204 });
  });

  await page.goto("/setup");
  await page.getByRole("button", { name: "Turn on" }).click();
  await expect(page.getByRole("button", { name: "Turn off" })).toBeVisible();

  const { public_key } = (await (
    await request.get("/api/v1/push/key")
  ).json()) as { public_key: string };
  const subscribed = await page.evaluate(
    () => (window as unknown as { subscribedKey?: number[] }).subscribedKey,
  );
  expect(subscribed).toEqual([
    ...Buffer.from(public_key, "base64url").values(),
  ]);
  expect(posted).toEqual([
    { endpoint: "https://push.test/e1", keys: { p256dh: "p", auth: "a" } },
  ]);
});
