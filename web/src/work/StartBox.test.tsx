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
import type {
  DirListing,
  McpServer,
  NodeHealth,
  PersonaSummary,
  SandboxTemplate,
} from "../api/types";
import { PlatformContext } from "../platform/context";
import type { Platform } from "../platform/platform";
import {
  testAccount,
  node as machine,
  memoryPlatform,
} from "../testing/fixtures";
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

const roots: DirListing = {
  entries: [{ name: "repos", path: "/home/u/repos", is_repo: false }],
};
const repos: DirListing = {
  path: "/home/u/repos",
  parent: null,
  entries: [{ name: "bosun", path: "/home/u/repos/bosun", is_repo: true }],
};

function node(name: string, up = true): NodeHealth {
  return machine(name, { up });
}

/** An up node that only provisions sandboxes. */
const provisioner = machine("builder", {
  provisioner: {
    only: true,
    labels: [],
    tofu_version: "1.9.0",
    platforms: ["docker"],
  },
});

/** An up node that is the sandbox of another session. */
const sandboxNode = machine("sandbox-0123", { sandbox_id: "0123" });

const dockerTemplate: SandboxTemplate = {
  name: "docker",
  version: 1,
  description: "A Docker container",
  isolation: "container",
  labels: [],
  main_tf: "",
  created_by: "user-1",
  created_at_secs: 0,
};

function machineOptions(): (string | null)[] {
  return [
    ...screen
      .getByRole("group", { name: "Machine" })
      .querySelectorAll("button"),
  ].map((option) => option.textContent);
}

let posted: unknown[];
let answer: () => Response;
let personaList: PersonaSummary[];
let templateList: SandboxTemplate[];
/** Whether the persona and MCP server lists never answer. */
let holdLists: boolean;

function json(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), { status });
}

beforeEach(() => {
  posted = [];
  answer = () => json({ id: "new-session" });
  personaList = personas;
  templateList = [];
  holdLists = false;
  vi.stubGlobal(
    "fetch",
    vi.fn(async (url: string, init?: RequestInit) => {
      const { pathname, searchParams } = new URL(url);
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
      if (pathname === "/api/v1/teams/team-1/templates") {
        return json(templateList);
      }
      if (pathname === "/api/v1/teams/team-1/nodes/dock-03/dirs") {
        return json(
          searchParams.get("path") === "/home/u/repos" ? repos : roots,
        );
      }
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

function box(platform: Platform, nodes: NodeHealth[]) {
  return (
    <PlatformContext value={platform}>
      <AccountContext value={testAccount}>
        <MemoryRouter initialEntries={["/t/team-1/work"]}>
          <Routes>
            <Route path="/t/team-1/work" element={<StartBox nodes={nodes} />} />
            <Route path="/t/team-1/work/s/:id" element={<SessionPage />} />
          </Routes>
        </MemoryRouter>
      </AccountContext>
    </PlatformContext>
  );
}

function renderBox(platform: Platform, nodes: NodeHealth[]) {
  return render(box(platform, nodes));
}

function press(name: string | RegExp) {
  fireEvent.click(screen.getByRole("button", { name }));
}

function type(name: string | RegExp, value: string) {
  fireEvent.change(screen.getByRole("textbox", { name }), {
    target: { value },
  });
}

async function chooseRepository(url: string, ref = "") {
  press(/^Source/);
  press("Repository");
  type("Repository URL", url);
  type("Branch or tag (optional)", ref);
  press("Use repository");
}

async function start() {
  press("Start");
  await screen.findByText(/^session /);
}

describe("StartBox", () => {
  it("starts a clone on any free machine with the default agent", async () => {
    const platform = memoryPlatform();
    renderBox(platform, [node("dock-02"), node("dock-03", false)]);
    await screen.findByRole("button", { name: /Agent: coder/ });
    expect(
      screen.getByRole("button", { name: /^Machine: Any free machine/ }),
    ).toBeTruthy();

    type("What should get done?", "Fix the flaky test");
    await chooseRepository("https://github.com/acme/bosun.git", "main");
    press(/^MCP/);
    press("github");
    expect(screen.queryByRole("button", { name: "linear" })).toBeNull();
    await start();

    expect(posted).toEqual([
      {
        source: {
          clone: { repo_url: "https://github.com/acme/bosun.git", ref: "main" },
        },
        persona: "coder",
        prompt: "Fix the flaky test",
        mcp_servers: ["github"],
      },
    ]);
    expect(posted[0]).not.toHaveProperty("node");
    expect(
      JSON.parse(platform.storage.get("start.choices.team-1") ?? ""),
    ).toMatchObject({ machine: { kind: "any" } });
    expect(screen.getByText("session new-session")).toBeTruthy();
  });

  it("offers any free machine first", async () => {
    renderBox(memoryPlatform(), [node("dock-02"), node("dock-03")]);
    press(/^Machine/);

    const options = screen
      .getByRole("group", { name: "Machine" })
      .querySelectorAll("button");
    expect([...options].map((option) => option.textContent)).toEqual([
      "Any free machine",
      "dock-02",
      "dock-03",
    ]);
    expect(options[0]?.getAttribute("aria-pressed")).toBe("true");
  });

  it("starts in a folder browsed on the chosen machine", async () => {
    renderBox(memoryPlatform(), [node("dock-02"), node("dock-03")]);
    await screen.findByRole("button", { name: /Agent: coder/ });

    type("What should get done?", "Tidy the docs");
    press(/^Machine/);
    press("dock-03");
    press(/^Source/);
    press("Folder");
    fireEvent.click(await screen.findByRole("button", { name: "repos" }));
    await screen.findByRole("button", { name: /bosun/ });
    press("Use this folder");
    await start();

    expect(posted).toEqual([
      {
        node: "dock-03",
        source: { dir: { path: "/home/u/repos" } },
        persona: "coder",
        prompt: "Tidy the docs",
        mcp_servers: [],
      },
    ]);
  });

  it("waits for a goal, a source and an up machine", async () => {
    const platform = memoryPlatform();
    const { rerender } = renderBox(platform, []);
    await screen.findByRole("button", { name: /Agent: coder/ });
    const startButton = screen.getByRole<HTMLButtonElement>("button", {
      name: "Start",
    });

    type("What should get done?", "Fix it");
    expect(startButton.disabled).toBe(true);
    await chooseRepository("https://github.com/acme/bosun.git");
    expect(startButton.disabled).toBe(true);

    rerender(box(platform, [node("dock-02")]));
    expect(
      screen.getByRole<HTMLButtonElement>("button", { name: "Start" }).disabled,
    ).toBe(false);
  });

  it("needs a named machine for a folder", async () => {
    renderBox(memoryPlatform(), [node("dock-02"), node("dock-03")]);
    await screen.findByRole("button", { name: /Agent: coder/ });

    press(/^Source/);
    press("Folder");
    expect(screen.getByText(/A folder is on one machine/)).toBeTruthy();

    press(/^Machine/);
    press("dock-03");
    press(/^Source/);
    press("Folder");
    fireEvent.click(await screen.findByRole("button", { name: "repos" }));
    press("Use this folder");

    press(/^Machine/);
    expect(
      screen.getByRole<HTMLButtonElement>("button", {
        name: "Any free machine",
      }).disabled,
    ).toBe(true);
    expect(screen.getByText(/A folder is on one machine/)).toBeTruthy();
  });

  it("waits for the agents and MCP servers before it can start", async () => {
    holdLists = true;
    const platform = memoryPlatform();
    platform.storage.set(
      "start.choices.team-1",
      JSON.stringify({ persona: "reviewer", mcp: ["github"], recent: [] }),
    );
    renderBox(platform, [node("dock-02")]);

    type("What should get done?", "Fix it");
    await chooseRepository("https://github.com/acme/bosun.git");

    expect(
      screen.getByRole<HTMLButtonElement>("button", { name: "Start" }).disabled,
    ).toBe(true);
    expect(
      JSON.parse(platform.storage.get("start.choices.team-1") ?? ""),
    ).toMatchObject({ persona: "reviewer", mcp: ["github"] });
  });

  it("says when no agent is configured", async () => {
    personaList = [];
    renderBox(memoryPlatform(), [node("dock-02")]);
    await waitFor(() => expect(fetch).toHaveBeenCalledTimes(3));

    press(/^Agent/);
    expect(await screen.findByText("No agents configured")).toBeTruthy();
  });

  it("moves the focus into a panel and back to its chip when it closes", async () => {
    renderBox(memoryPlatform(), [node("dock-02"), node("dock-03")]);
    const machine = await screen.findByRole("button", { name: /^Machine/ });

    fireEvent.click(machine);
    const panel = screen.getByRole("group", { name: "Machine" });
    expect(document.activeElement).toBe(panel);
    expect(machine.getAttribute("aria-controls")).toBe(panel.id);

    fireEvent.keyDown(screen.getByRole("button", { name: "dock-03" }), {
      key: "Escape",
    });
    expect(screen.queryByRole("group", { name: "Machine" })).toBeNull();
    expect(document.activeElement).toBe(machine);

    fireEvent.click(machine);
    press("dock-03");
    expect(screen.queryByRole("group", { name: "Machine" })).toBeNull();
    expect(document.activeElement).toBe(
      screen.getByRole("button", { name: /^Machine: dock-03/ }),
    );
  });

  it("remembers the choices and the recent source after a remount", async () => {
    const platform = memoryPlatform();
    const first = renderBox(platform, [node("dock-02"), node("dock-03")]);
    await screen.findByRole("button", { name: /Agent: coder/ });
    type("What should get done?", "First");
    press(/^Machine/);
    press("dock-03");
    press(/^Agent/);
    press(/reviewer/);
    press(/^MCP/);
    press("github");
    await chooseRepository("https://github.com/acme/bosun.git");
    await start();
    first.unmount();

    renderBox(platform, [node("dock-02"), node("dock-03")]);
    await screen.findByRole("button", { name: /Agent: reviewer/ });
    expect(
      screen.getByRole("button", { name: /^Machine: dock-03/ }),
    ).toBeTruthy();
    expect(screen.getByRole("button", { name: /^Source: bosun/ })).toBeTruthy();
    press(/^Source/);
    expect(
      screen.getByRole("button", { name: "https://github.com/acme/bosun.git" }),
    ).toBeTruthy();

    type("What should get done?", "Second");
    await start();
    expect(posted[1]).toEqual({
      node: "dock-03",
      source: { clone: { repo_url: "https://github.com/acme/bosun.git" } },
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
    renderBox(memoryPlatform(), [node("dock-02")]);
    await screen.findByRole("button", { name: /Agent: coder/ });

    type("What should get done?", "Fix it");
    await chooseRepository("https://github.com/acme/bosun.git");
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
    renderBox(memoryPlatform(), [node("dock-02")]);
    await screen.findByRole("button", { name: /Agent: coder/ });

    type("What should get done?", "Fix it");
    await chooseRepository("https://github.com/acme/bosun.git");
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
    renderBox(memoryPlatform(), [node("dock-02")]);
    await screen.findByRole("button", { name: /Agent: coder/ });

    type("What should get done?", "Fix it");
    await chooseRepository("https://github.com/acme/bosun.git");
    press("Start");

    await screen.findByRole("alert");
    expect(screen.queryByRole("link", { name: /Open Setup/ })).toBeNull();
  });

  it("never offers a node that runs no sessions", async () => {
    const platform = memoryPlatform();
    platform.storage.set(
      "start.choices.team-1",
      JSON.stringify({
        machine: { kind: "node", name: "builder" },
        mcp: [],
        recent: [],
      }),
    );
    renderBox(platform, [provisioner, sandboxNode, node("dock-02")]);
    await screen.findByRole("button", { name: /Agent: coder/ });

    expect(
      screen.getByRole("button", { name: /^Machine: Any free machine/ }),
    ).toBeTruthy();
    press(/^Machine/);
    expect(machineOptions()).toEqual(["Any free machine", "dock-02"]);
  });

  it("waits for a machine that runs sessions", async () => {
    renderBox(memoryPlatform(), [provisioner, sandboxNode]);
    await screen.findByRole("button", { name: /Agent: coder/ });

    type("What should get done?", "Fix it");
    await chooseRepository("https://github.com/acme/bosun.git");
    expect(
      screen.getByRole<HTMLButtonElement>("button", { name: "Start" }).disabled,
    ).toBe(true);
    press(/^Machine/);
    expect(screen.getByText("No machine is up")).toBeTruthy();
  });

  it("offers no sandbox while the team has no template", async () => {
    renderBox(memoryPlatform(), [node("dock-02")]);
    await waitFor(() => expect(fetch).toHaveBeenCalledTimes(3));

    press(/^Machine/);
    expect(machineOptions()).toEqual(["Any free machine", "dock-02"]);
  });

  it("starts a clone in a sandbox the agent provisions when it needs one", async () => {
    templateList = [dockerTemplate];
    const platform = memoryPlatform();
    renderBox(platform, [provisioner, node("dock-02")]);
    await screen.findByRole("button", { name: /Agent: coder/ });

    type("What should get done?", "Build it");
    await chooseRepository("https://github.com/acme/bosun.git");
    press(/^Machine/);
    await screen.findByRole("button", {
      name: "Sandbox (provisioned when needed)",
    });
    expect(machineOptions()).toEqual([
      "Any free machine",
      "dock-02",
      "Sandbox (provisioned when needed)",
    ]);
    press("Sandbox (provisioned when needed)");
    expect(
      screen.getByRole("button", {
        name: /^Machine: Sandbox \(provisioned when needed\)/,
      }),
    ).toBeTruthy();
    await start();

    expect(posted).toEqual([
      {
        sandbox: true,
        source: { clone: { repo_url: "https://github.com/acme/bosun.git" } },
        persona: "coder",
        prompt: "Build it",
        mcp_servers: [],
      },
    ]);
    expect(posted[0]).not.toHaveProperty("node");
    expect(
      JSON.parse(platform.storage.get("start.choices.team-1") ?? ""),
    ).toMatchObject({ machine: { kind: "sandbox" } });
  });

  it("starts in a sandbox when no machine that runs sessions is up", async () => {
    templateList = [dockerTemplate];
    const platform = memoryPlatform();
    platform.storage.set(
      "start.choices.team-1",
      JSON.stringify({ machine: { kind: "sandbox" }, mcp: [], recent: [] }),
    );
    renderBox(platform, [provisioner]);
    await screen.findByRole("button", {
      name: /^Machine: Sandbox \(provisioned when needed\)/,
    });

    type("What should get done?", "Build it");
    await chooseRepository("https://github.com/acme/bosun.git");
    await start();

    expect(posted).toMatchObject([{ sandbox: true }]);
  });

  it("offers no sandbox for a folder", async () => {
    templateList = [dockerTemplate];
    renderBox(memoryPlatform(), [node("dock-03")]);
    await screen.findByRole("button", { name: /Agent: coder/ });

    press(/^Machine/);
    press("dock-03");
    press(/^Source/);
    press("Folder");
    fireEvent.click(await screen.findByRole("button", { name: "repos" }));
    press("Use this folder");

    press(/^Machine/);
    expect(
      screen.getByRole<HTMLButtonElement>("button", {
        name: "Sandbox (provisioned when needed)",
      }).disabled,
    ).toBe(true);
  });
});
