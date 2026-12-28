// @vitest-environment happy-dom
import { AccountContext } from "../account/account";
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import { MemoryRouter, Route, Routes, useParams } from "react-router";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { McpServer, PersonaSummary } from "../api/types";
import { PlatformContext } from "../platform/context";
import type { Platform } from "../platform/platform";
import { testAccount, memoryPlatform } from "../testing/fixtures";
import { StartBox } from "./StartBox";

const personas: PersonaSummary[] = [
  {
    name: "coder",
    description: "Writes code",
    model: "test-model",
    permission: "read_write",
    default: true,
    state: "team_model",
  },
  {
    name: "reviewer",
    description: "Reviews code",
    model: "test-model",
    permission: "read_only",
    default: false,
    state: "team_model",
  },
];

function server(name: string, enabled: boolean): McpServer {
  return {
    name,
    enabled,
    url: `https://${name}.test/mcp`,
    auth: "none",
    added_at_secs: 0,
    oauth_authorized: false,
  };
}

const servers = [server("github", true), server("linear", false)];

let posted: unknown[];
let answer: () => Response;
let personaList: PersonaSummary[];
/** Whether the persona and MCP server lists never answer. */
let holdLists: boolean;

function json(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), { status });
}

beforeEach(() => {
  posted = [];
  answer = () => json({ id: "new-session" });
  personaList = personas;
  holdLists = false;
  vi.stubGlobal(
    "fetch",
    vi.fn(async (url: string, init?: RequestInit) => {
      const { pathname } = new URL(url);
      if (
        init?.method === "POST" &&
        pathname === "/api/v1/teams/team-1/sessions"
      ) {
        posted.push(JSON.parse(String(init.body)));
        return answer();
      }
      if (
        holdLists &&
        (pathname === "/api/v1/teams/team-1/personas" ||
          pathname === "/api/v1/teams/team-1/mcp/servers")
      ) {
        return new Promise<Response>(() => {});
      }
      if (pathname === "/api/v1/teams/team-1/personas")
        return json(personaList);
      if (pathname === "/api/v1/teams/team-1/mcp/servers") return json(servers);
      return json({ error: { code: "not_found", message: url } }, 404);
    }),
  );
});

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

function SessionPage() {
  return <p>session {useParams().id}</p>;
}

function renderBox(platform: Platform) {
  return render(
    <PlatformContext value={platform}>
      <AccountContext value={testAccount}>
        <MemoryRouter initialEntries={["/t/team-1/work"]}>
          <Routes>
            <Route path="/t/team-1/work" element={<StartBox />} />
            <Route path="/t/team-1/work/s/:id" element={<SessionPage />} />
          </Routes>
        </MemoryRouter>
      </AccountContext>
    </PlatformContext>,
  );
}

function press(name: string | RegExp) {
  fireEvent.click(screen.getByRole("button", { name }));
}

function type(name: string | RegExp, value: string) {
  fireEvent.change(screen.getByRole("textbox", { name }), {
    target: { value },
  });
}

async function start() {
  press("Start");
  await screen.findByText(/^session /);
}

describe("StartBox", () => {
  it("sends only the goal, the agent and the MCP servers", async () => {
    renderBox(memoryPlatform());
    await screen.findByRole("button", { name: /Agent: coder/ });
    expect(screen.queryByRole("button", { name: /^Source/ })).toBeNull();
    expect(screen.queryByRole("button", { name: /^Machine/ })).toBeNull();

    type("What should get done?", "Fix the flaky test");
    press(/^MCP/);
    press("github");
    expect(screen.queryByRole("button", { name: "linear" })).toBeNull();
    await start();

    expect(posted).toEqual([
      {
        persona: "coder",
        prompt: "Fix the flaky test",
        mcp_servers: ["github"],
      },
    ]);
    expect(screen.getByText("session new-session")).toBeTruthy();
  });

  it("waits for a goal", async () => {
    renderBox(memoryPlatform());
    await screen.findByRole("button", { name: /Agent: coder/ });
    const startButton = screen.getByRole<HTMLButtonElement>("button", {
      name: "Start",
    });
    expect(startButton.disabled).toBe(true);

    type("What should get done?", "Fix it");
    expect(startButton.disabled).toBe(false);
  });

  it("waits for the agents and MCP servers before it can start", async () => {
    holdLists = true;
    const platform = memoryPlatform();
    platform.storage.set(
      "start.choices.team-1",
      JSON.stringify({ persona: "reviewer", mcp: ["github"] }),
    );
    renderBox(platform);

    type("What should get done?", "Fix it");

    expect(
      screen.getByRole<HTMLButtonElement>("button", { name: "Start" }).disabled,
    ).toBe(true);
    expect(
      JSON.parse(platform.storage.get("start.choices.team-1") ?? ""),
    ).toMatchObject({ persona: "reviewer", mcp: ["github"] });
  });

  it("says when no agent is configured", async () => {
    personaList = [];
    renderBox(memoryPlatform());
    await waitFor(() => expect(fetch).toHaveBeenCalledTimes(2));

    press(/^Agent/);
    expect(await screen.findByText("No agents configured")).toBeTruthy();
  });

  it("moves the focus into a panel and back to its chip when it closes", async () => {
    renderBox(memoryPlatform());
    const agent = await screen.findByRole("button", { name: /^Agent/ });

    fireEvent.click(agent);
    const panel = screen.getByRole("group", { name: "Agent" });
    expect(document.activeElement).toBe(panel);
    expect(agent.getAttribute("aria-controls")).toBe(panel.id);

    fireEvent.keyDown(screen.getByRole("button", { name: /reviewer/ }), {
      key: "Escape",
    });
    expect(screen.queryByRole("group", { name: "Agent" })).toBeNull();
    expect(document.activeElement).toBe(agent);

    fireEvent.click(agent);
    press(/reviewer/);
    expect(screen.queryByRole("group", { name: "Agent" })).toBeNull();
    expect(document.activeElement).toBe(
      screen.getByRole("button", { name: /^Agent: reviewer/ }),
    );
  });

  it("remembers the agent and the servers after a remount", async () => {
    const platform = memoryPlatform();
    const first = renderBox(platform);
    await screen.findByRole("button", { name: /Agent: coder/ });
    type("What should get done?", "First");
    press(/^Agent/);
    press(/reviewer/);
    press(/^MCP/);
    press("github");
    await start();
    first.unmount();

    renderBox(platform);
    await screen.findByRole("button", { name: /Agent: reviewer/ });
    type("What should get done?", "Second");
    await start();
    expect(posted[1]).toEqual({
      persona: "reviewer",
      prompt: "Second",
      mcp_servers: ["github"],
    });
  });

  it("shows why the control plane refused to start", async () => {
    answer = () =>
      json(
        {
          error: {
            code: "no_node_available",
            message: "no node is up to run the session",
          },
        },
        409,
      );
    renderBox(memoryPlatform());
    await screen.findByRole("button", { name: /Agent: coder/ });

    type("What should get done?", "Fix it");
    press("Start");

    await waitFor(() =>
      expect(screen.getByRole("alert").textContent).toContain(
        "no node is up to run the session",
      ),
    );
    expect(screen.queryByText(/^session /)).toBeNull();
  });

  it("links to Setup, Models when the agent's model is not set up", async () => {
    answer = () =>
      json(
        {
          error: {
            code: "model_not_set_up",
            message: "model test-model is not set up for this team",
          },
        },
        400,
      );
    renderBox(memoryPlatform());
    await screen.findByRole("button", { name: /Agent: coder/ });

    type("What should get done?", "Fix it");
    press("Start");

    const link = await screen.findByRole("link", {
      name: "Open Setup, Models",
    });
    expect(link.getAttribute("href")).toBe("/t/team-1/setup#setup-models");
    expect(screen.getByRole("alert").textContent).toContain(
      "model test-model is not set up",
    );
  });

  it("shows no Setup link for other refusals", async () => {
    answer = () =>
      json(
        {
          error: {
            code: "no_node_available",
            message: "no node is up to run the session",
          },
        },
        409,
      );
    renderBox(memoryPlatform());
    await screen.findByRole("button", { name: /Agent: coder/ });

    type("What should get done?", "Fix it");
    press("Start");

    await screen.findByRole("alert");
    expect(screen.queryByRole("link", { name: /Open Setup/ })).toBeNull();
  });
});
