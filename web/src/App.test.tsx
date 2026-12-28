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
import { MemoryRouter, useLocation } from "react-router";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { App } from "./App";
import { PlatformContext } from "./platform/context";
import { FakeEventSource } from "./testing/fakeEventSource";
import type { Platform } from "./platform/platform";
import type { Member } from "./api/types";
import { json, stubFetch, type Call } from "./testing/fakeFetch";
import {
  changedFile,
  emptyPlace,
  member,
  noDecisions,
  sessionChanges,
  testMe,
  testPlatform,
  tree,
} from "./testing/fixtures";

function ShownLocation() {
  return <output data-testid="location">{useLocation().pathname}</output>;
}

/** The path the router shows. */
function location(): string | null {
  return screen.getByTestId("location").textContent;
}

function renderAt(path: string, platform: Platform = testPlatform) {
  render(
    <PlatformContext value={platform}>
      <MemoryRouter initialEntries={[path]}>
        <App />
        <ShownLocation />
      </MemoryRouter>
    </PlatformContext>,
  );
}

/** Answers `/me` with the test user, and every other route with `body`. */
function signedIn(body: (path: string) => unknown = emptyLists) {
  return vi.fn(async (url: string) => {
    const path = new URL(url).pathname;
    return Response.json(path === "/api/v1/me" ? testMe : body(path));
  });
}

/** No rows for each route, and no machines for a conversation. */
function emptyLists(path: string): unknown {
  return path.endsWith("/place") ? emptyPlace : [];
}

beforeEach(() => {
  FakeEventSource.created = [];
  vi.stubGlobal("EventSource", FakeEventSource);
  vi.stubGlobal("fetch", signedIn());
});

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

describe("App", () => {
  it.each([
    ["/t/team-1/work", "Work"],
    ["/t/team-1/work/s/abc", "Session"],
    ["/t/team-1/work/s/abc/decisions", "Decisions"],
    ["/t/team-1/work/s/abc/edits", "Edits"],
    ["/t/team-1/setup", "Setup"],
  ])("shows the screen of %s", async (path, title) => {
    renderAt(path);
    expect((await screen.findByRole("heading", { level: 1 })).textContent).toBe(
      title,
    );
  });

  it.each([
    ["/", "/t/team-1/work"],
    ["/elsewhere", "/t/team-1/work"],
    ["/t/team-1/elsewhere", "/t/team-1/work"],
    ["/work", "/t/team-1/work"],
    ["/work/s/abc/edits", "/t/team-1/work/s/abc/edits"],
    ["/setup", "/t/team-1/setup"],
  ])("opens %s in the personal team at %s", async (path, opened) => {
    renderAt(path);
    await screen.findByRole("heading", { level: 1 });
    expect(location()).toBe(opened);
  });

  it("scrolls Setup to the section the URL's hash names", async () => {
    const scrolled: string[] = [];
    vi.spyOn(Element.prototype, "scrollIntoView").mockImplementation(function (
      this: Element,
    ) {
      scrolled.push(this.id);
    });
    renderAt("/t/team-1/setup#setup-connections");

    await screen.findByRole("heading", { level: 1, name: "Setup" });
    await waitFor(() => expect(scrolled).toEqual(["setup-connections"]));
    vi.restoreAllMocks();
  });

  it("calls the routes of the team the URL names", async () => {
    renderAt("/t/team-2/work");
    await screen.findByRole("heading", { level: 1, name: "Work" });
    const urls = vi.mocked(fetch).mock.calls.map(([url]) => String(url));
    expect(urls).toContain("http://cp.test/api/v1/teams/team-2/trees");
    expect(urls.some((url) => url.includes("/teams/team-1/"))).toBe(false);
  });

  it("says when the URL names a team the user is not in", async () => {
    renderAt("/t/team-9/work");
    expect(
      await screen.findByRole("heading", { name: "Team not found" }),
    ).toBeTruthy();
    expect(
      screen.getByRole("link", { name: "Open Ada" }).getAttribute("href"),
    ).toBe("/t/team-1/work");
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
      signedIn((path) => (path === "/api/v1/teams/team-1/trees" ? trees : [])),
    );
    const badges: number[] = [];
    renderAt("/t/team-1/work", {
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
      if (call.path === "/me") return json(testMe);
      if (call.path === "/trees") return json([tree(a), tree(b)]);
      if (call.path === "/sessions/a/changes") return json(changes.a);
      if (call.path === "/sessions/b/changes") return json(changes.b);
      if (call.path.endsWith("/place")) return json(emptyPlace);
      return json([]);
    });
  }

  async function sidebarRow(name: RegExp) {
    const sidebar = await screen.findByRole("navigation", { name: "Sessions" });
    return within(sidebar).findByRole("link", { name });
  }

  it("are read once for the header, the sidebar and Edits, which asks for a fresh read", async () => {
    const calls = stubServer();
    renderAt("/t/team-1/work/s/a/edits");
    // The trees answer before the crew's snapshot, as on a direct load.
    await sidebarRow(/Build the service/);
    act(() => FakeEventSource.last().emit("snapshot", crewOf(a)));

    const header = await screen.findByRole("link", {
      name: "+694 −0 in 2 files",
    });
    expect(header.getAttribute("href")).toBe("/t/team-1/work/s/a/edits");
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
    renderAt("/t/team-1/work/s/a");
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
