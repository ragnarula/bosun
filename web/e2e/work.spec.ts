import { expect, test, type Page } from "@playwright/test";

async function chooseRepository(page: Page, url: string) {
  await page.getByRole("button", { name: /^Source/ }).click();
  await page.getByRole("textbox", { name: "Repository URL" }).fill(url);
  await page.getByRole("button", { name: "Use repository" }).click();
}

// The seeded node answers no commands, so the real route would wait for it.
// The check takes the request in the browser and answers it.
test("starting work on any free machine posts no node and opens the session", async ({
  page,
}) => {
  const posted: unknown[] = [];
  await page.route("**/api/v1/teams/*/sessions", async (route) => {
    if (route.request().method() !== "POST") return route.fallback();
    posted.push(route.request().postDataJSON());
    await route.fulfill({ json: { id: "started-session" } });
  });
  await page.goto("/work");

  await expect(
    page.getByRole("button", { name: /Agent: coder/ }),
  ).toBeVisible();
  await expect(
    page.getByRole("button", { name: /^Machine: Any free machine/ }),
  ).toBeVisible();
  await page
    .getByRole("textbox", { name: "What should get done?" })
    .fill("Fix the flaky test");
  await chooseRepository(page, "https://github.com/acme/bosun.git");
  await page.getByRole("button", { name: "Start" }).click();

  await expect(page).toHaveURL(/\/work\/s\/started-session$/);
  expect(posted).toEqual([
    {
      source: { clone: { repo_url: "https://github.com/acme/bosun.git" } },
      persona: "coder",
      prompt: "Fix the flaky test",
      mcp_servers: [],
    },
  ]);
  expect(posted[0]).not.toHaveProperty("node");
});

test("the groups match the seeded trees", async ({ page }) => {
  await page.goto("/work");
  const main = page.getByRole("main");

  await expect(main.getByRole("region")).toHaveText([
    /^Since you left/,
    /^Needs you/,
    /^Running/,
    /^To review/,
    /^Parked/,
  ]);
  await expect(
    main
      .getByRole("region", { name: "Needs you" })
      .getByRole("link", { name: /the chain session/ }),
  ).toBeVisible();
  await expect(
    main
      .getByRole("region", { name: "Running" })
      .getByRole("link", { name: /the running session/ }),
  ).toBeVisible();
  await expect(
    main
      .getByRole("region", { name: "To review" })
      .getByRole("link", { name: /the long session/ }),
  ).toBeVisible();
  const parked = main
    .getByRole("region", { name: "Parked" })
    .getByRole("link", { name: "the parked session, Pick up" });
  await expect(parked).toBeVisible();
  await expect(parked).toContainText("Stopped 6 days ago");
  await expect(
    main.getByRole("heading", {
      name: /^Parked · \d+ · untouched for 3 days or more$/,
    }),
  ).toBeVisible();
});

test("a chip shows one group", async ({ page }) => {
  await page.goto("/work");
  const main = page.getByRole("main");

  await main.getByRole("button", { name: /^Parked \d+$/ }).click();

  await expect(main.getByRole("region")).toHaveText([
    /^Since you left/,
    /^Parked/,
  ]);
});

test("the search finds a tree by its summary", async ({ page }) => {
  await page.goto("/work");
  const main = page.getByRole("main");
  await expect(
    main.getByRole("link", { name: /the running session/ }),
  ).toBeVisible();

  await main
    .getByRole("searchbox", { name: "Search all work" })
    .fill("THE PARKED");

  await expect(main.getByRole("button", { name: "All 1" })).toBeVisible();
  await expect(
    main.getByRole("link", { name: /the parked session/ }),
  ).toBeVisible();
  await expect(
    main.getByRole("link", { name: /the running session/ }),
  ).toHaveCount(0);
});

// Other checks leave Work, which moves the time the reader last saw it, so
// this check reads the count of trees that need the reader now.
test("the Since you left card counts what needs the reader", async ({
  page,
}) => {
  await page.goto("/work");

  const card = page.getByRole("region", { name: "Since you left" });
  await expect(card).toContainText(/\d+ need you/);
  await card.getByRole("link", { name: "Review in order" }).click();

  await expect(page).toHaveURL(/\/work\/s\//);
});

test("the chosen agent and source survive a reload", async ({ page }) => {
  await page.goto("/work");

  await page.getByRole("button", { name: /^Agent/ }).click();
  await page.getByRole("button", { name: /reviewer/ }).click();
  await chooseRepository(page, "https://github.com/acme/bosun.git");
  await page.reload();

  await expect(
    page.getByRole("button", { name: /Agent: reviewer/ }),
  ).toBeVisible();
  await expect(
    page.getByRole("button", { name: /Source: bosun/ }),
  ).toBeVisible();
});
