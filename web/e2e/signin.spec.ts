import { expect, test } from "@playwright/test";

// These checks send no sign-in cookie.
test.use({ storageState: { cookies: [], origins: [] } });

test("a path in the app shows the sign-in screen when nobody is signed in", async ({
  page,
}) => {
  await page.goto("/work");
  await expect(page.getByRole("heading", { level: 1 })).toHaveText(
    "Sign in to Bosun",
  );
  // The seeded control plane has no identity provider.
  await expect(page.getByText("no way to sign in")).toBeVisible();
});

test("the sign-in screen explains why a sign-in failed", async ({ page }) => {
  await page.goto("/signin?error=sign_in_failed");
  await expect(page.getByRole("alert")).toHaveText(
    "The sign-in did not finish. Try again.",
  );
});

test("an unknown invitation says it cannot be used", async ({ page }) => {
  await page.goto("/invite/unknown-code");
  await expect(page.getByRole("alert")).toContainText("used or has expired");
});
