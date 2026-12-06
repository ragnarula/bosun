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
import { App } from "../App";
import type { SinceYouLeft } from "../api/types";
import { PlatformContext } from "../platform/context";
import { FakeEventSource } from "../testing/fakeEventSource";
import { json, stubFetch, type Call } from "../testing/fakeFetch";
import { member, testMe, testPlatform, tree } from "../testing/fixtures";

const asks = tree(
  member("asks", {
    summary: "Heartbeat backoff",
    status: { caption: "", state: "needs_you", word: "needs you" },
  }),
);
const running = tree(member("running", { summary: "Port the map" }));
const review = tree(member("review", { summary: "Vault broker" }), [], {
  group: "to_review",
});
const parked = tree(member("parked", { summary: "Upgrade axum" }), [], {
  group: "parked",
});
const all = [asks, running, review, parked];

const since: SinceYouLeft = {
  seen_at_ms: Date.now() - 60 * 60 * 1000,
  finished: 1,
  need_you: 1,
  decisions_alone: 0,
  cost: 0.5,
  unknown_cost_calls: 0,
  parked_after_days: 3,
};

let calls: Call[];

function answer(call: Call) {
  if (call.path === "/me") return json(testMe);
  if (call.method === "PUT") return json({ seen_at_ms: Date.now() });
  if (call.path === "/trees") {
    // A body that never ends keeps this search loading.
    if (call.search === "?q=vaul") return new Response(new ReadableStream());
    return json(call.search === "?q=vault" ? [review] : all);
  }
  if (call.path === "/reader/since") return json(since);
  return json([]);
}

/** Renders Work and waits for the shell, which shows once `/me` answers. */
async function renderWork() {
  render(
    <PlatformContext value={testPlatform}>
      <MemoryRouter initialEntries={["/t/team-1/work"]}>
        <App />
      </MemoryRouter>
    </PlatformContext>,
  );
  await screen.findByRole("main");
}

function inMain() {
  return within(screen.getByRole("main"));
}

function regions(): (string | null)[] {
  return within(screen.getByRole("main"))
    .queryAllByRole("region")
    .map((region) => region.getAttribute("aria-label"));
}

beforeEach(() => {
  vi.stubGlobal("EventSource", FakeEventSource);
  calls = stubFetch(answer);
});

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

describe("WorkScreen", () => {
  it("counts each group on its chip and shows only the chosen group", async () => {
    await renderWork();

    const chips = await screen.findByRole("group", { name: "Filter work" });
    expect(
      within(chips)
        .getAllByRole("button")
        .map((chip) => chip.textContent),
    ).toEqual(["All 4", "Needs you 1", "Running 1", "To review 1", "Parked 1"]);
    expect(regions()).toEqual([
      "Since you left",
      "Needs you",
      "Running",
      "To review",
      "Parked",
    ]);

    fireEvent.click(within(chips).getByRole("button", { name: "Parked 1" }));

    expect(regions()).toEqual(["Since you left", "Parked"]);
    expect(
      within(chips)
        .getByRole("button", { name: "Parked 1" })
        .getAttribute("aria-pressed"),
    ).toBe("true");
  });

  it("asks the control plane for the trees that match the search", async () => {
    await renderWork();
    await inMain().findByRole("link", { name: /Upgrade axum/ });

    fireEvent.change(
      screen.getByRole("searchbox", { name: "Search all work" }),
      { target: { value: "vault" } },
    );

    await screen.findByRole("button", { name: "All 1" });
    expect(inMain().queryByRole("link", { name: /Upgrade axum/ })).toBeNull();
    expect(inMain().getByRole("link", { name: /Vault broker/ })).toBeTruthy();
    expect(calls).toContainEqual({
      method: "GET",
      path: "/trees",
      search: "?q=vault",
    });
  });

  it("says when no work matches", async () => {
    await renderWork();
    await screen.findByRole("group", { name: "Filter work" });

    fireEvent.change(
      screen.getByRole("searchbox", { name: "Search all work" }),
      { target: { value: "vault" } },
    );
    fireEvent.click(await screen.findByRole("button", { name: "Parked 0" }));

    expect(screen.getByText("No work matches")).toBeTruthy();
  });

  it("shows the Since you left card", async () => {
    await renderWork();

    const card = await screen.findByRole("region", { name: "Since you left" });
    expect(within(card).getByText("$0.50")).toBeTruthy();
  });

  it("tells the control plane when the reader leaves the Work list", async () => {
    await renderWork();

    fireEvent.click(
      await inMain().findByRole("link", { name: /Upgrade axum/ }),
    );

    await waitFor(() =>
      expect(calls.filter((call) => call.method === "PUT")).toEqual([
        { method: "PUT", path: "/reader" },
      ]),
    );
  });

  it("names the rule that parks a tree", async () => {
    await renderWork();

    expect(
      await inMain().findByRole("heading", {
        name: "Parked · 1 · untouched for 3 days or more",
      }),
    ).toBeTruthy();
  });

  it("keeps the previous result while a new search loads", async () => {
    await renderWork();
    await inMain().findByRole("link", { name: /Upgrade axum/ });
    const searchbox = screen.getByRole("searchbox", {
      name: "Search all work",
    });

    fireEvent.change(searchbox, { target: { value: "vault" } });
    await screen.findByRole("button", { name: "All 1" });
    fireEvent.change(searchbox, { target: { value: "vaul" } });
    await waitFor(() =>
      expect(calls).toContainEqual({
        method: "GET",
        path: "/trees",
        search: "?q=vaul",
      }),
    );

    expect(inMain().getByRole("link", { name: /Vault broker/ })).toBeTruthy();
    expect(screen.getByRole("button", { name: "All 1" })).toBeTruthy();
  });

  it("tells the control plane when the page is hidden while the Work list shows", async () => {
    await renderWork();
    await inMain().findByRole("link", { name: /Upgrade axum/ });

    vi.spyOn(document, "visibilityState", "get").mockReturnValue("hidden");
    document.dispatchEvent(new Event("visibilitychange"));

    expect(calls.filter((call) => call.method === "PUT")).toEqual([
      expect.objectContaining({ path: "/reader" }),
    ]);
  });
});
