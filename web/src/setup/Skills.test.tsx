// @vitest-environment happy-dom
import { AccountContext } from "../account/account";
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { SkillRepo } from "../api/types";
import { PlatformContext } from "../platform/context";
import type { Platform } from "../platform/platform";
import { json, stubFetch } from "../testing/fakeFetch";
import { testAccount, testPlatform } from "../testing/fixtures";
import { Skills } from "./Skills";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

function repo(name: string, fields: Partial<SkillRepo> = {}): SkillRepo {
  return {
    repo: name,
    host: "github.com",
    enabled: true,
    package_count: 4,
    added_at_secs: 0,
    ...fields,
  };
}

function renderSkills(
  repos: SkillRepo[],
  platform: Platform = testPlatform,
  reload = vi.fn(),
) {
  render(
    <PlatformContext value={platform}>
      <AccountContext value={testAccount}>
        <Skills repos={repos} reload={reload} />
      </AccountContext>
    </PlatformContext>,
  );
  return reload;
}

function press(name: string | RegExp) {
  fireEvent.click(screen.getByRole("button", { name }));
}

const accepted = () => new Response(null, { status: 204 });

describe("Skills", () => {
  it("lists each repository with its ref, skills and errors", () => {
    renderSkills([
      repo("acme/skills", { ref: "main" }),
      repo("acme/rust", { enabled: false, package_count: 1 }),
      repo("acme/broken", { last_error: "not found on GitHub" }),
    ]);

    const rows = screen.getAllByRole("listitem").map((row) => row.textContent);
    expect(rows).toEqual([
      "acme/skills@main4 skills⋯",
      "acme/rust1 skill · off⋯",
      "acme/broken4 skills⋯not found on GitHub",
    ]);
  });

  it("adds a repository with its ref and reloads", async () => {
    const calls = stubFetch((call) =>
      call.method === "POST" ? json(repo("acme/skills")) : undefined,
    );
    const reload = renderSkills([]);

    press("Add from GitHub");
    fireEvent.change(
      screen.getByRole("textbox", { name: "Repository (owner/name)" }),
      { target: { value: " acme/skills " } },
    );
    fireEvent.change(
      screen.getByRole("textbox", { name: "Branch or tag (optional)" }),
      { target: { value: "v1.2" } },
    );
    press("Add");

    await waitFor(() => expect(reload).toHaveBeenCalled());
    expect(calls).toEqual([
      {
        method: "POST",
        path: "/skills/repos",
        body: { repo: "acme/skills", ref: "v1.2" },
      },
    ]);
    expect(screen.queryByRole("form")).toBeNull();
  });

  it("updates, turns off and removes a repository by its encoded name", async () => {
    const calls = stubFetch(accepted);
    const reload = renderSkills([repo("acme/skills")]);

    for (const [done, action] of ["Update", "Turn off", "Remove"].entries()) {
      press("More for acme/skills");
      press(action);
      await waitFor(() => expect(reload).toHaveBeenCalledTimes(done + 1));
    }

    expect(calls).toEqual([
      { method: "POST", path: "/skills/repos/acme%2Fskills/update" },
      {
        method: "PATCH",
        path: "/skills/repos/acme%2Fskills",
        body: { enabled: false },
      },
      { method: "DELETE", path: "/skills/repos/acme%2Fskills" },
    ]);
  });

  it("removes nothing when the reader does not confirm", () => {
    const calls = stubFetch(accepted);
    const confirm = vi.fn(() => false);
    renderSkills([repo("acme/skills")], { ...testPlatform, confirm });

    press("More for acme/skills");
    press("Remove");

    expect(confirm).toHaveBeenCalledWith("Remove acme/skills and its skills?");
    expect(calls).toEqual([]);
  });

  it("shows the server's message when an add fails", async () => {
    stubFetch(() =>
      json(
        { error: { code: "skills_fetch_failed", message: "GitHub said 404" } },
        502,
      ),
    );
    renderSkills([]);

    press("Add from GitHub");
    fireEvent.change(
      screen.getByRole("textbox", { name: "Repository (owner/name)" }),
      { target: { value: "acme/gone" } },
    );
    press("Add");

    expect((await screen.findByRole("alert")).textContent).toBe(
      "Add acme/gone failed: GitHub said 404",
    );
  });
});
