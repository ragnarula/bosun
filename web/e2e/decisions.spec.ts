import { expect, test, type Page } from "@playwright/test";

/** Answers the `method` requests to paths that match `glob` below a team's path
 * with `status`, and records the bodies sent. Each check runs on a phone and
 * on a laptop against one seeded router, so a check that kept or changed the
 * seeded decision would change what the other one sees. */
async function intercept(page: Page, method: string, glob: string) {
  const sent: unknown[] = [];
  await page.route(`**/api/v1/teams/*${glob}`, async (route) => {
    if (route.request().method() !== method) return route.fallback();
    sent.push(route.request().postDataJSON());
    await route.fulfill({ status: 204 });
  });
  return sent;
}

const OPEN = "Exponential backoff with jitter, from 1 s up to 30 s";

test("the Decisions view lists the open question on its own, the open decision and the settled ones", async ({
  page,
}) => {
  await page.goto("/work/s/decisions-session");
  await page
    .getByRole("link", { name: "1 decision needs you", exact: true })
    .click();
  await expect(page).toHaveURL(/\/work\/s\/decisions-session\/decisions$/);

  const view = page.getByRole("region", { name: "Decisions" });
  await expect(view.getByText("3 decisions", { exact: true })).toBeVisible();
  await expect(view.getByText("1 need you")).toBeVisible();
  await expect(view.getByText(/2 made without you/)).toBeVisible();

  const question = view.getByRole("article", { name: "Open question" });
  await expect(
    question.getByText("Which log level for a missed beat?"),
  ).toBeVisible();

  const open = view.getByRole("article", { name: OPEN });
  await expect(
    open
      .getByRole("list", { name: "Other options looked at" })
      .getByRole("listitem"),
  ).toHaveText(["a fixed 5 s delay", "linear backoff"]);
  await expect(
    open.getByRole("link", { name: "node/health.rs" }),
  ).toBeVisible();

  await expect(view.getByRole("heading", { name: "Settled" })).toBeVisible();
  await expect(
    view.getByText("You answered: “config, so ops can tune it”"),
  ).toBeVisible();

  await view.getByRole("button", { name: "With you" }).click();
  await expect(view.getByRole("article")).toHaveCount(1);
});

test("Keep and Change send the bodies the routes take", async ({ page }) => {
  const kept = await intercept(page, "PATCH", "/decisions/*");
  const changed = await intercept(page, "POST", "/decisions/*/change");
  await page.goto("/work/s/decisions-session/decisions");

  const open = page.getByRole("article", { name: OPEN });
  await open.getByRole("button", { name: "Keep" }).click();
  await expect.poll(() => kept).toEqual([{ state: "kept" }]);

  await open.getByRole("button", { name: "Change…" }).click();
  await open
    .getByRole("textbox", { name: "What should change?" })
    .fill("Cap it at 10 s");
  await open.getByRole("button", { name: "Send change" }).click();
  await expect.poll(() => changed).toEqual([{ instruction: "Cap it at 10 s" }]);
});

test("the thread shows the open decision with Keep and Change", async ({
  page,
}) => {
  await page.goto("/work/s/decisions-session");
  const chat = page.getByRole("region", { name: "Chat with the lead" });
  const card = chat.getByRole("article", { name: OPEN });

  await expect(card.getByRole("button", { name: "Keep" })).toBeVisible();
  await expect(card.getByRole("button", { name: "Change…" })).toBeVisible();
});
