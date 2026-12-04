// @vitest-environment happy-dom
import { cleanup, render, screen, waitFor } from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { App } from "./App";
import { PlatformContext } from "./platform/context";
import { FakeEventSource } from "./testing/fakeEventSource";
import type { Platform } from "./platform/platform";
import { member, testPlatform, tree } from "./testing/fixtures";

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
