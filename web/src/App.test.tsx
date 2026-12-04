// @vitest-environment happy-dom
import {
  act,
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { App } from "./App";
import { PlatformContext } from "./platform/context";
import { FakeEventSource } from "./testing/fakeEventSource";
import type { Platform } from "./platform/platform";
import type { Member } from "./api/types";
import { json, stubFetch, type Call } from "./testing/fakeFetch";
import {
  changedFile,
  member,
  noDecisions,
  sessionChanges,
  testPlatform,
  tree,
} from "./testing/fixtures";

function renderAt(path: string, platform: Platform = testPlatform) {
  render(
    <PlatformContext value={platform}>
      <MemoryRouter initialEntries={[path]}>
        <App />
      </MemoryRouter>
    </PlatformContext>,
  );
}

beforeEach(() => {
  FakeEventSource.created = [];
  vi.stubGlobal("EventSource", FakeEventSource);
  vi.stubGlobal(
    "fetch",
    vi.fn(async () => new Response("[]", { status: 200 })),
  );
});

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

describe("App", () => {
  it.each([
    ["/", "Work"],
    ["/work", "Work"],
    ["/work/s/abc", "Session"],
    ["/work/s/abc/decisions", "Decisions"],
    ["/work/s/abc/edits", "Edits"],
    ["/setup", "Setup"],
    ["/elsewhere", "Work"],
  ])("shows the screen of %s", (path, title) => {
    renderAt(path);
    expect(screen.getByRole("heading", { level: 1 }).textContent).toBe(title);
  });
});

describe("the app badge", () => {
  it("counts the trees that need the reader", async () => {
    const trees = [
      tree(
        member("a", {
          status: { caption: "", state: "needs_you", word: "asks you" },
        }),
      ),
      tree(member("b")),
      tree(
        member("c", {
          status: { caption: "", state: "needs_you", word: "asks you" },
        }),
      ),
    ];
    vi.stubGlobal(
      "fetch",
      vi.fn(async (url: string) =>
        new URL(url).pathname === "/api/v1/trees"
          ? new Response(JSON.stringify(trees), { status: 200 })
          : new Response("[]", { status: 200 }),
      ),
    );
    const badges: number[] = [];
    renderAt("/work", {
      ...testPlatform,
      setBadge: (count) => void badges.push(count),
    });
    await waitFor(() => expect(badges.at(-1)).toBe(2));
  });
});

function crewOf(root: Member) {
  return JSON.stringify({
    root_id: root.id,
    decisions: noDecisions,
    cost: 0,
    members: [root],
    items: [],
    tasks: [],
    files: [],
  });
}

function changesCalls(calls: Call[], id: string) {
  return calls.filter((call) => call.path === `/sessions/${id}/changes`);
}

describe("the open tree's changes", () => {
  const a = member("a", { summary: "Build the service" });
  const b = member("b", { summary: "Fix the tests" });
  const changes = {
    a: sessionChanges([
      changedFile("src/a.rs", 690, 0),
      changedFile("src/b.rs", 4, 0),
    ]),
    b: sessionChanges([changedFile("src/c.rs", 5, 2)]),
  };

  function stubServer() {
    return stubFetch((call) => {
      if (call.path === "/trees") return json([tree(a), tree(b)]);
      if (call.path === "/sessions/a/changes") return json(changes.a);
      if (call.path === "/sessions/b/changes") return json(changes.b);
      return json([]);
    });
  }

  async function sidebarRow(name: RegExp) {
    const sidebar = await screen.findByRole("navigation", { name: "Sessions" });
    return within(sidebar).findByRole("link", { name });
  }

  it("are read once for the header, the sidebar and Edits, which asks for a fresh read", async () => {
    const calls = stubServer();
    renderAt("/work/s/a/edits");
    // The trees answer before the crew's snapshot, as on a direct load.
    await sidebarRow(/Build the service/);
    act(() => FakeEventSource.last().emit("snapshot", crewOf(a)));

    const header = await screen.findByRole("link", {
      name: "+694 −0 in 2 files",
    });
    expect(header.getAttribute("href")).toBe("/work/s/a/edits");
    const sidebar = screen.getByRole("navigation", { name: "Sessions" });
    expect(
      within(sidebar).getByRole("button", { name: /Edits \+694 −0/ }),
    ).toBeTruthy();
    const edits = screen.getByRole("region", { name: "Edits" });
    expect(within(edits).getByText(/in 2 files/)).toBeTruthy();
    // The shared read, and Edits' fresh read when it opens.
    await waitFor(() => expect(changesCalls(calls, "a")).toHaveLength(2));
    expect(
      changesCalls(calls, "a").filter(
        (call) => call.search === "?refresh=true",
      ),
    ).toHaveLength(1);
  });

  it("are read once for each tree the reader moves between", async () => {
    const calls = stubServer();
    renderAt("/work/s/a");
    await sidebarRow(/Build the service/);
    act(() => FakeEventSource.last().emit("snapshot", crewOf(a)));
    await screen.findByRole("link", { name: "+694 −0 in 2 files" });

    fireEvent.click(await sidebarRow(/Fix the tests/));
    act(() => FakeEventSource.last().emit("snapshot", crewOf(b)));
    await screen.findByRole("link", { name: "+5 −2 in 1 file" });

    expect(changesCalls(calls, "a")).toHaveLength(1);
    expect(changesCalls(calls, "b")).toHaveLength(1);
  });
});
