import { expect, test, type Page } from "@playwright/test";

// Both projects run against one control plane, so each adds its own names.

async function removeRow(page: Page, list: string, name: string) {
  page.once("dialog", (dialog) => void dialog.accept());
  const rows = page.getByRole("list", { name: list });
  await rows.getByRole("button", { name: `More for ${name}` }).click();
  const deleted = page.waitForRequest(
    (request) =>
      request.method() === "DELETE" &&
      request.url().endsWith(encodeURIComponent(name)),
  );
  await rows
    .getByRole("group", { name: `Actions for ${name}` })
    .getByRole("button", { name: "Remove" })
    .click();
  await deleted;
  await expect(rows.getByText(name, { exact: false })).toHaveCount(0);
}

test("Setup shows the machine and the agents", async ({ page }) => {
  await page.goto("/setup");

  const machines = page.getByRole("list", { name: "Machines" });
  await expect(machines.getByRole("listitem")).toHaveCount(1);
  await expect(machines.getByRole("listitem")).toContainText(/^node-1Up/);
  const agents = page.getByRole("list", { name: "Agents" });
  await expect(agents.getByRole("listitem")).toHaveText([
    /^Ccoderthe codertest-model · can edit · default$/,
    /^Rreviewerthe reviewertest-model · can edit$/,
  ]);
});

// The seeded control plane reaches no GitHub, so the add stores the repo
// with the fetch's error and answers with it.
test("adds and removes a skill repo", async ({ page }, testInfo) => {
  const repo = `acme/skills-${testInfo.project.name}`;
  await page.goto("/setup");

  await page.getByRole("button", { name: "Add from GitHub" }).click();
  await page
    .getByRole("textbox", { name: "Repository (owner/name)" })
    .fill(repo);
  await page
    .getByRole("textbox", { name: "Branch or tag (optional)" })
    .fill("main");
  const added = page.waitForRequest(
    (request) =>
      request.method() === "POST" && request.url().endsWith("/skills/repos"),
  );
  await page
    .getByRole("form", { name: "Add a skill repository" })
    .getByRole("button", { name: "Add" })
    .click();

  expect((await added).postDataJSON()).toEqual({ repo, ref: "main" });
  await expect(page.getByRole("alert")).toContainText(`Add ${repo} failed`);
  await expect(
    page
      .getByRole("list", { name: "Skill repositories" })
      .getByText(`${repo}@main`),
  ).toBeVisible();

  await removeRow(page, "Skill repositories", repo);
});

test("adds and removes an MCP server", async ({ page }, testInfo) => {
  const name = `docs-${testInfo.project.name}`;
  await page.goto("/setup");

  await page.getByRole("button", { name: "Add server" }).click();
  await page.getByRole("textbox", { name: "Name" }).fill(name);
  await page
    .getByRole("textbox", { name: "Server URL" })
    .fill("http://127.0.0.1:1/mcp");
  await page.getByRole("button", { name: "Token" }).click();
  await page.getByLabel("Token", { exact: true }).fill("secret-token");
  const added = page.waitForRequest(
    (request) =>
      request.method() === "POST" && request.url().endsWith("/mcp/servers"),
  );
  await page
    .getByRole("form", { name: "Add an MCP server" })
    .getByRole("button", { name: "Add" })
    .click();

  expect((await added).postDataJSON()).toEqual({
    name,
    url: "http://127.0.0.1:1/mcp",
    auth: "bearer",
    bearer_token: "secret-token",
  });
  const servers = page.getByRole("list", { name: "MCP servers" });
  await expect(servers.getByText(name, { exact: true })).toBeVisible();
  await expect(
    page.getByRole("form", { name: "Add an MCP server" }),
  ).toHaveCount(0);

  await removeRow(page, "MCP servers", name);
});

test("adds, lists and removes a secret", async ({ page }, testInfo) => {
  const name = `TOKEN_${testInfo.project.name.toUpperCase().replace(/[^A-Z0-9]/g, "_")}`;
  await page.goto("/setup");

  await page.getByRole("button", { name: "Add secret" }).click();
  await page.getByRole("textbox", { name: "Name" }).fill(name);
  await page.getByLabel("Value", { exact: true }).fill("ghp_browser_value");
  const added = page.waitForRequest(
    (request) =>
      request.method() === "PUT" && request.url().endsWith(`/secrets/${name}`),
  );
  await page
    .getByRole("form", { name: "Add a secret" })
    .getByRole("button", { name: "Add" })
    .click();

  expect((await added).postDataJSON()).toEqual({ value: "ghp_browser_value" });
  const secrets = page.getByRole("list", { name: "Secrets" });
  await expect(
    secrets.getByRole("listitem").filter({ hasText: name }),
  ).toHaveText(`${name}Not used yet⋯`);
  await expect(page.getByText("ghp_browser_value")).toHaveCount(0);

  await removeRow(page, "Secrets", name);
});
