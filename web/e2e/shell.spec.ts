import { expect, test } from "@playwright/test";

for (const [path, title] of [
  ["/", "Work"],
  ["/work", "Work"],
  ["/work/s/chain-session", "the chain session"],
  ["/work/s/chain-session/decisions", "the chain session"],
  ["/work/s/chain-session/edits", "the chain session"],
  ["/setup", "Setup"],
]) {
  test(`${path} loads directly`, async ({ page }) => {
    await page.goto(path);
    await expect(page.getByRole("heading", { level: 1 })).toHaveText(title);
  });
}

test("a laptop shows every tree in the sidebar", async ({ page, isMobile }) => {
  test.skip(isMobile, "the sidebar is for a laptop");
  await page.goto("/work");

  const sidebar = page.getByRole("navigation", { name: "Sessions" });
  await expect(
    sidebar.getByRole("link", { name: /the long session/ }),
  ).toBeVisible();
  await expect(
    sidebar.getByRole("link", { name: /the chain session/ }),
  ).toBeVisible();
  await expect(page.getByRole("navigation", { name: "Main" })).toBeHidden();

  await sidebar
    .getByRole("button", { name: "Show agents and edits of the chain session" })
    .click();
  await expect(sidebar.getByRole("button", { name: /Agents/ })).toBeVisible();

  await sidebar.getByRole("link", { name: /Setup/ }).click();
  await expect(page).toHaveURL(/\/setup$/);
});

test("a phone shows the tab bar and no sidebar", async ({ page, isMobile }) => {
  test.skip(!isMobile, "the tab bar is for a phone");
  await page.goto("/setup");

  const tabs = page.getByRole("navigation", { name: "Main" });
  await expect(tabs).toBeVisible();
  await expect(page.getByRole("navigation", { name: "Sessions" })).toBeHidden();

  await tabs.getByRole("link", { name: /Work/ }).click();
  await expect(page.getByRole("heading", { level: 1 })).toHaveText("Work");
});
