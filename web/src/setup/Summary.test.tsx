// @vitest-environment happy-dom
import { cleanup, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import { Summary } from "./Summary";

afterEach(cleanup);

describe("Summary", () => {
  it("counts the default agent and what is turned on", () => {
    render(
      <Summary
        personas={[
          {
            name: "coordinator",
            description: "",
            model: "opus",
            permission: "read_write",
            default: true,
            state: "team_model",
          },
        ]}
        repos={[
          repo("acme/skills", true, 4),
          repo("acme/rust", true, 2),
          repo("acme/old", false, 9),
        ]}
        servers={[
          server("github", true),
          server("linear", true),
          server("sentry", false),
        ]}
        secrets={[secret("GITHUB_TOKEN"), secret("CRATES_IO_TOKEN")]}
      />,
    );

    const figures = screen
      .getAllByRole("definition")
      .map((value) => value.textContent);
    expect(figures).toEqual(["coordinator", "6", "2", "2"]);
  });
});

function repo(name: string, enabled: boolean, package_count: number) {
  return {
    repo: name,
    host: "github.com",
    enabled,
    package_count,
    added_at_secs: 0,
  };
}

function server(name: string, enabled: boolean) {
  return {
    name,
    url: `https://${name}.test`,
    enabled,
    auth: "none" as const,
    oauth_authorized: false,
    added_at_secs: 0,
  };
}

function secret(name: string) {
  return { name, created_at_secs: 0, updated_at_secs: 0, uses: 0 };
}
