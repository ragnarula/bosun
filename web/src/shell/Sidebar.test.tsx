// @vitest-environment happy-dom
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { CrewView, NodeHealth, TreeCard } from "../api/types";
import { PlatformContext } from "../platform/context";
import { json, stubFetch } from "../testing/fakeFetch";
import {
  member,
  node,
  testPlatform,
  tree,
  noDecisions,
} from "../testing/fixtures";
import { initialCrewState } from "../data/crewReducer";
import { Sidebar } from "./Sidebar";
import type { OpenCrew } from "./shellData";

const heartbeat = tree(
  member("heartbeat", {
    summary: "Heartbeat backoff",
    node: "dock-02",
    status: { caption: "asks you", state: "needs_you", word: "needs you" },
  }),
  [member("tester", { name: "Tester", parent_id: "heartbeat" })],
);
const vault = tree(
  member("vault", { summary: "Vault broker", node: "dock-03" }),
  [],
  { node_up: false },
);

const nodes: NodeHealth[] = [node("dock-02"), node("dock-03", { up: false })];

const crew: CrewView = {
  root_id: "heartbeat",
  decisions: noDecisions,
  cost: 0,
  members: [],
  items: [],
  tasks: [],
  files: [
    {
      path: "node/health.rs",
      by: "tester",
      op: "edited",
      lines: [88, 31],
      diff: { lines: [], more: 0 },
    },
  ],
};

const noCrew: OpenCrew = {
  streamId: null,
  state: { ...initialCrewState, missing: false },
};

function renderSidebar(
  trees: TreeCard[] = [heartbeat, vault],
  treesFailed = false,
  openCrew = noCrew,
) {
  return render(
    <PlatformContext value={testPlatform}>
      <MemoryRouter initialEntries={["/work"]}>
        <Sidebar
          trees={trees}
          treesFailed={treesFailed}
          nodes={nodes}
          openCrew={openCrew}
        />
      </MemoryRouter>
    </PlatformContext>,
  );
}

beforeEach(() => {
  vi.stubGlobal(
    "fetch",
    vi.fn(async () => new Response(JSON.stringify(crew), { status: 200 })),
  );
});

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

describe("Sidebar", () => {
  it("lists each tree by its root's summary, linked to its session", () => {
    renderSidebar();

    expect(
      screen
        .getByRole("link", { name: /Heartbeat backoff/ })
        .getAttribute("href"),
    ).toBe("/work/s/heartbeat");
    expect(screen.getByRole("link", { name: /Vault broker/ })).toBeTruthy();
  });

  it("shows how many machines are up at the Setup link", () => {
    renderSidebar();

    expect(screen.getByRole("link", { name: /Setup/ }).textContent).toContain(
      "1 of 2 machines up",
    );
  });

  it("shows the trees the control plane finds for the search", async () => {
    const calls = stubFetch((call) =>
      call.path === "/trees" && call.search === "?q=VAULT"
        ? json([vault])
        : undefined,
    );
    renderSidebar();

    fireEvent.change(
      screen.getByRole("searchbox", { name: "Find a session" }),
      {
        target: { value: "VAULT" },
      },
    );

    await waitFor(() =>
      expect(calls).toContainEqual({
        method: "GET",
        path: "/trees",
        search: "?q=VAULT",
      }),
    );
    expect(
      await screen.findByRole("link", { name: /Vault broker/ }),
    ).toBeTruthy();
    expect(
      screen.queryByRole("link", { name: /Heartbeat backoff/ }),
    ).toBeNull();
  });

  it("groups the trees by state or by machine", () => {
    renderSidebar();

    expect(screen.getByRole("group", { name: "Needs you" })).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Machine" }));

    const down = screen.getByRole("group", { name: "dock-03" });
    expect(within(down).getByText("down")).toBeTruthy();
    expect(
      within(down).getByRole("link", { name: /Vault broker/ }),
    ).toBeTruthy();
  });

  it("opens a tree into its agents and edits, and collapses each group", async () => {
    renderSidebar();

    fireEvent.click(
      screen.getByRole("button", {
        name: "Show agents and edits of Heartbeat backoff",
      }),
    );
    expect(screen.getByRole("link", { name: /Tester/ })).toBeTruthy();

    const edits = await screen.findByRole("button", { name: /Edits \+88 −31/ });
    expect(screen.queryByRole("link", { name: /health\.rs/ })).toBeNull();
    fireEvent.click(edits);
    expect(screen.getByRole("link", { name: /health\.rs/ })).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: /Agents/ }));
    expect(screen.queryByRole("link", { name: /Tester/ })).toBeNull();
  });

  it("takes the open tree's edits from its stream and polls nothing", () => {
    renderSidebar([heartbeat], false, {
      streamId: "heartbeat",
      state: { ...initialCrewState, crew, missing: false },
    });

    fireEvent.click(
      screen.getByRole("button", {
        name: "Show agents and edits of Heartbeat backoff",
      }),
    );

    expect(screen.getByRole("button", { name: /Edits \+88 −31/ })).toBeTruthy();
    expect(fetch).not.toHaveBeenCalled();
  });

  it("says when it cannot reach the control plane", () => {
    renderSidebar([heartbeat], true);

    expect(screen.getByRole("status").textContent).toBe(
      "Cannot reach the control plane",
    );
  });
});
