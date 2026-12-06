import { expect, test, type Page } from "@playwright/test";

const SESSION = "files-session";

const changes = {
  branch: "fix/notes",
  main_ref: "origin/main",
  added: 8,
  removed: 0,
  files: [
    {
      path: "notes.md",
      op: "created",
      added: 8,
      removed: 0,
      uncommitted: true,
    },
  ],
  commits: [
    {
      sha: "c1",
      subject: "Start the notes",
      author: "Ann",
      time_secs: 1,
      pushed: false,
    },
  ],
  not_pushed: 1,
  uncommitted: 1,
  can_push: true,
  read_at_ms: Date.now(),
};

const pullRequest = {
  number: 7,
  title: "Write the notes",
  url: "https://github.com/o/r/pull/7",
  state: "open",
  checks: [],
  checks_state: null,
  review: null,
};

/** The seeded router has no node to run git on, so the Edits routes of the
 * files session are answered here, and each request is recorded. */
async function interceptEdits(page: Page) {
  const sent: { method: string; path: string; body: unknown }[] = [];
  const prefix = `/api/v1/teams/team-a/sessions/${SESSION}/`;
  await page.route(
    (url) =>
      url.pathname.startsWith(prefix) &&
      /^(changes|pull-request|push)/.test(url.pathname.slice(prefix.length)),
    async (route) => {
      const request = route.request();
      const path = new URL(request.url()).pathname.slice(prefix.length);
      const method = request.method();
      sent.push({ method, path, body: request.postDataJSON() });
      if (path === "changes") return route.fulfill({ json: changes });
      if (path === "changes/diff") {
        return route.fulfill({
          json: {
            path: "notes.md",
            lines: [
              {
                kind: "hunk",
                old_line: null,
                new_line: null,
                text: "@@ -0,0 +1,8 @@",
              },
              {
                kind: "added",
                old_line: null,
                new_line: 1,
                text: "note line 1",
              },
            ],
            truncated: false,
            binary: false,
          },
        });
      }
      if (path === "changes/messages") return route.fulfill({ status: 204 });
      if (path === "push") {
        return route.fulfill({ json: { output: "To github.com:o/r.git" } });
      }
      if (method === "POST") return route.fulfill({ json: pullRequest });
      return route.fulfill({
        json: { unavailable: null, pull_request: null, can_open: true },
      });
    },
  );
  return sent;
}

test("the Edits view shows the changes, a file's diff and a chat about it", async ({
  page,
}) => {
  const sent = await interceptEdits(page);
  await page.goto(`/work/s/${SESSION}`);
  await page.getByRole("link", { name: /in 1 file/ }).click();
  await expect(page).toHaveURL(new RegExp(`/work/s/${SESSION}/edits$`));

  const view = page.getByRole("region", { name: "Edits" });
  await expect(
    view.getByText(/in 1 file · 1 commit, 1 not pushed · 1 file not committed/),
  ).toBeVisible();
  await expect(view.getByText("fix/notes")).toBeVisible();

  await view.getByText("notes.md", { exact: true }).click();
  await expect(view.getByText("note line 1")).toBeVisible();
  await view
    .getByRole("textbox", { name: "Chat about the edit to notes.md" })
    .fill("Why a new file?");
  await view.getByRole("button", { name: "Send" }).click();
  await expect
    .poll(() => sent.filter((each) => each.path === "changes/messages"))
    .toEqual([
      {
        method: "POST",
        path: "changes/messages",
        body: { path: "notes.md", content: "Why a new file?" },
      },
    ]);
});

test("Push and Open PR send the bodies the routes take", async ({ page }) => {
  const sent = await interceptEdits(page);
  await page.goto(`/work/s/${SESSION}/edits`);
  const view = page.getByRole("region", { name: "Edits" });

  await view.getByRole("button", { name: "Push" }).click();
  await expect(view.getByText("To github.com:o/r.git")).toBeVisible();

  await view.getByRole("button", { name: "Open PR" }).click();
  const form = view.getByRole("form", { name: "Open a pull request" });
  await form.getByRole("textbox", { name: "Title" }).fill("Write the notes");
  await form.getByRole("button", { name: "Open pull request" }).click();

  await expect
    .poll(() => sent.filter((each) => each.method === "POST"))
    .toEqual([
      { method: "POST", path: "push", body: null },
      {
        method: "POST",
        path: "pull-request",
        body: { title: "Write the notes", body: "- Start the notes" },
      },
    ]);
});
