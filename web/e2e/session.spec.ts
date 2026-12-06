import { expect, test, type Page } from "@playwright/test";

/** Answers the next request to `path` with `body`, and records what was
 * sent. The seeded router runs no loop and no node, so the routes that need
 * one are answered in the browser. */
async function intercept(page: Page, path: string, body?: unknown) {
  const sent: unknown[] = [];
  await page.route(`**/api/v1/teams/*${path}`, async (route) => {
    if (route.request().method() !== "POST") return route.fallback();
    sent.push(route.request().postData());
    await route.fulfill(body === undefined ? { status: 204 } : { json: body });
  });
  return sent;
}

test("a seeded session shows its lead's thread with its work folded", async ({
  page,
}) => {
  await page.goto("/work/s/chain-session");
  const chat = page.getByRole("region", { name: "Chat with the lead" });

  await expect(chat.getByText("Build the Windows service")).toBeVisible();
  await expect(chat.getByText("I split the work two ways.")).toBeVisible();

  const work = chat.getByRole("button", { name: /2 subagents/ });
  await expect(work).toHaveAttribute("aria-expanded", "false");
  await work.click();
  await chat.getByRole("button", { name: /^Reviewer done$/ }).click();
  await expect(chat.getByText("Review task 2 when it lands")).toBeVisible();
});

test("a mermaid fence shows as a diagram", async ({ page }) => {
  await page.goto("/work/s/diagram-session");
  const chat = page.getByRole("region", { name: "Chat with the lead" });

  await expect(chat.getByRole("img", { name: "Diagram" })).toBeVisible();
  await expect(chat.locator("svg")).toBeVisible();
});

test("a message to the lead reaches its thread", async ({ page }, info) => {
  const words = `Carry on from the ${info.project.name}`;
  await page.goto("/work/s/empty-session");

  await page.getByRole("textbox", { name: "Message the lead" }).fill(words);
  const request = page.waitForRequest("**/sessions/empty-session/messages");
  await page.getByRole("button", { name: "Send" }).click();

  expect((await request).postDataJSON()).toEqual({
    content: words,
    redirect: false,
  });
  const chat = page.getByRole("region", { name: "Chat with the lead" });
  await expect(chat.getByText(words)).toBeVisible();
  await expect(
    page.getByRole("textbox", { name: "Message the lead" }),
  ).toHaveValue("");
});

test("the reader answers the seeded question", async ({ page }) => {
  const sent = await intercept(page, "/sessions/chain-session/messages");
  await page.goto("/work/s/chain-session");

  const card = page.getByRole("form", { name: /^Question from/ });
  await expect(card.getByText("Pin WinSW 2.12, or move to 3?")).toBeVisible();
  await card.getByText("Move to 3", { exact: true }).click();
  await card.getByRole("button", { name: "Send answer" }).click();

  await expect
    .poll(() => sent)
    .toEqual([JSON.stringify({ answers: [{ question: 0, option: 1 }] })]);
});

test("the reader answers both parts of a question", async ({ page }) => {
  const sent = await intercept(page, "/sessions/questions-session/messages");
  await page.goto("/work/s/questions-session");

  const card = page.getByRole("form", { name: /^Question from/ });
  await expect(card.getByText("Question 1 of 2")).toBeVisible();
  await expect(card.getByText("Recommended")).toBeVisible();
  const reasons = card.getByText("Rides out most network blips.");
  await expect(reasons).toBeHidden();
  await card.getByText("More context").nth(1).click();
  await expect(reasons).toBeVisible();

  const send = card.getByRole("button", { name: "Send answers" });
  await expect(card.getByText("0 of 2 answered")).toBeVisible();
  await expect(send).toBeDisabled();
  await card.getByText(/^5 beats/).click();
  await card
    .getByRole("textbox", { name: /Other: answer in your own words/ })
    .nth(1)
    .fill("After 3 good beats");
  await expect(card.getByText("2 of 2 answered")).toBeVisible();
  await send.click();

  await expect
    .poll(() => sent)
    .toEqual([
      JSON.stringify({
        answers: [
          { question: 0, option: 1 },
          { question: 1, text: "After 3 good beats" },
        ],
      }),
    ]);
});

test("forking opens the fork", async ({ page }) => {
  const sent = await intercept(page, "/sessions/chain-session/fork", {
    id: "diagram-session",
  });
  await page.goto("/work/s/chain-session");

  await page.getByRole("button", { name: "Session actions" }).click();
  await page.getByRole("button", { name: "Fork" }).click();

  await expect(page).toHaveURL(/\/work\/s\/diagram-session$/);
  expect(sent).toEqual([null]);
});

test("clearing the context asks first", async ({ page }) => {
  const sent = await intercept(page, "/sessions/chain-session/clear");
  await page.goto("/work/s/chain-session");
  page.once("dialog", (dialog) => void dialog.accept());

  await page.getByRole("button", { name: "Session actions" }).click();
  await page.getByRole("button", { name: "Clear context" }).click();

  await expect.poll(() => sent).toEqual([null]);
  await expect(
    page.getByRole("button", { name: "Clear context" }),
  ).toBeHidden();
});

test("an agent's screen shows its own thread and links to the lead", async ({
  page,
}) => {
  await page.goto("/work/s/chain-reviewer");

  await expect(
    page.getByText("Task 2 passes. One P2 on the log line.").first(),
  ).toBeVisible();
  await expect(page.getByRole("textbox")).toHaveCount(0);
  await page.getByRole("button", { name: "Log", exact: true }).click();
  await expect(page.getByRole("region", { name: "Log" })).toContainText(
    "assistant text",
  );
  await page.getByRole("link", { name: /^‹/ }).click();
  await expect(page).toHaveURL(/\/work\/s\/chain-session$/);
});
