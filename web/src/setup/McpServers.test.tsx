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
import type { McpServer } from "../api/types";
import { PlatformContext } from "../platform/context";
import type { Platform } from "../platform/platform";
import { json, stubFetch } from "../testing/fakeFetch";
import { testAccount, testPlatform } from "../testing/fixtures";
import { McpServers } from "./McpServers";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

function server(name: string, fields: Partial<McpServer> = {}): McpServer {
  return {
    name,
    url: `https://${name}.test/mcp`,
    enabled: true,
    auth: "none",
    oauth_authorized: false,
    added_at_secs: 0,
    ...fields,
  };
}

function renderServers(
  servers: McpServer[],
  platform: Platform = testPlatform,
  reload = vi.fn(),
) {
  render(
    <PlatformContext value={platform}>
      <AccountContext value={testAccount}>
        <McpServers servers={servers} reload={reload} />
      </AccountContext>
    </PlatformContext>,
  );
  return reload;
}

function press(name: string | RegExp) {
  fireEvent.click(screen.getByRole("button", { name }));
}

function type(label: string, value: string) {
  fireEvent.change(screen.getByLabelText(label), { target: { value } });
}

const noContent = () => new Response(null, { status: 204 });

describe("McpServers", () => {
  it("lists each server with its sign-in state and error", () => {
    renderServers([
      server("github", { auth: "oauth", oauth_authorized: true }),
      server("linear", { auth: "bearer" }),
      server("sentry", { auth: "oauth" }),
      server("docs", { enabled: false, last_error: "connection refused" }),
    ]);

    const rows = screen.getAllByRole("listitem").map((row) => row.textContent);
    expect(rows).toEqual([
      "githubOAuth · signed in⋯",
      "linearToken⋯",
      "sentryOAuth · not signed inSign in⋯",
      "docsNo sign-in · off⋯connection refused",
    ]);
  });

  it("adds a server with a token and reloads", async () => {
    const calls = stubFetch((call) =>
      call.method === "POST" ? json(server("linear")) : undefined,
    );
    const reload = renderServers([]);

    press("Add server");
    type("Name", "linear");
    type("Server URL", "https://mcp.linear.app/mcp");
    press("Token");
    type("Token", "secret-token");
    press("Add");

    await waitFor(() => expect(reload).toHaveBeenCalled());
    expect(calls).toEqual([
      {
        method: "POST",
        path: "/mcp/servers",
        body: {
          name: "linear",
          url: "https://mcp.linear.app/mcp",
          auth: "bearer",
          bearer_token: "secret-token",
        },
      },
    ]);
  });

  it("signs in through the URL the control plane returns", async () => {
    const calls = stubFetch(() =>
      json({ authorize_url: "https://auth.test/authorize?x=1" }),
    );
    const openUrl = vi.fn();
    renderServers([server("sentry", { auth: "oauth" })], {
      ...testPlatform,
      openUrl,
    });

    press("Sign in");

    await waitFor(() =>
      expect(openUrl).toHaveBeenCalledWith("https://auth.test/authorize?x=1"),
    );
    expect(calls).toEqual([
      { method: "POST", path: "/mcp/servers/sentry/authorize" },
    ]);
  });

  it("finishes a waiting sign-in without starting another", () => {
    const calls = stubFetch(noContent);
    const openUrl = vi.fn();
    renderServers(
      [
        server("sentry", {
          auth: "oauth",
          oauth_authorized: true,
          reauthorize_url: "https://auth.test/step-up",
        }),
      ],
      { ...testPlatform, openUrl },
    );

    press("Sign in again");

    expect(openUrl).toHaveBeenCalledWith("https://auth.test/step-up");
    expect(calls).toEqual([]);
  });

  it("retries, turns off and removes a server", async () => {
    const calls = stubFetch(noContent);
    const reload = renderServers([server("my docs")]);

    for (const [done, action] of ["Retry", "Turn off", "Remove"].entries()) {
      press("More for my docs");
      press(action);
      await waitFor(() => expect(reload).toHaveBeenCalledTimes(done + 1));
    }

    expect(calls).toEqual([
      { method: "POST", path: "/mcp/servers/my%20docs/retry" },
      {
        method: "PATCH",
        path: "/mcp/servers/my%20docs",
        body: { enabled: false },
      },
      { method: "DELETE", path: "/mcp/servers/my%20docs" },
    ]);
  });

  it("removes nothing when the reader does not confirm", () => {
    const calls = stubFetch(noContent);
    const confirm = vi.fn(() => false);
    renderServers([server("github")], { ...testPlatform, confirm });

    press("More for github");
    press("Remove");

    expect(confirm).toHaveBeenCalledWith("Remove MCP server github?");
    expect(calls).toEqual([]);
  });

  it("shows the server's message when an action fails", async () => {
    stubFetch(() =>
      json(
        {
          error: {
            code: "mcp_server_unavailable",
            message: "github is turned off",
          },
        },
        400,
      ),
    );
    renderServers([server("github")]);

    press("More for github");
    press("Retry");

    expect((await screen.findByRole("alert")).textContent).toBe(
      "Retry github failed: github is turned off",
    );
  });
});
