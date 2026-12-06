// @vitest-environment happy-dom
import { AccountContext } from "../account/account";
import { cleanup, render, screen, within } from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { afterEach, describe, expect, it } from "vitest";
import type { TreeCard } from "../api/types";
import { testAccount, member, tree } from "../testing/fixtures";
import { WorkList } from "./WorkList";

afterEach(cleanup);

const DAY_MS = 24 * 60 * 60 * 1000;
const NOW = 100 * DAY_MS;

function renderList(trees: TreeCard[]) {
  return render(
    <AccountContext value={testAccount}>
      <MemoryRouter>
        <WorkList trees={trees} now={NOW} />
      </MemoryRouter>
    </AccountContext>,
  );
}

const heartbeat = tree(
  member("heartbeat", {
    summary: "Heartbeat backoff",
    node: "dock-02",
    status: { caption: "asks you", state: "needs_you", word: "needs you" },
  }),
  [member("tester", { name: "Tester", parent_id: "heartbeat" })],
  {
    question: { caption: "3 or 5 missed beats?", origin: "tester" },
    tasks: { done: 4, in_progress: 1, total: 6 },
    cost: 1.844,
  },
);
const mapPort = tree(
  member("map", {
    brief: "Port the project map",
    status: {
      caption: "Writing the lane card",
      state: "working",
      word: "working",
    },
  }),
);
const quiet = tree(
  member("quiet", {
    summary: "Show cost per call",
    status: { caption: "", state: "idle", word: "ready" },
  }),
  [],
  { group: "to_review", tasks: { done: 3, in_progress: 0, total: 3 } },
);
const axum = tree(
  member("axum", {
    summary: "Upgrade axum",
    status: { caption: "", state: "idle", word: "ready" },
  }),
  [],
  { group: "parked", active_at_ms: NOW - 6 * DAY_MS - 1_000 },
);

describe("WorkList", () => {
  it("shows the four groups in the order the reader works through them", () => {
    renderList([axum, quiet, mapPort, heartbeat]);

    const groups = screen.getAllByRole("region");
    expect(groups.map((group) => group.getAttribute("aria-label"))).toEqual([
      "Needs you",
      "Running",
      "To review",
      "Parked",
    ]);
    expect(
      within(groups[0] as HTMLElement).getByRole("link", {
        name: /Heartbeat backoff/,
      }),
    ).toBeTruthy();
    expect(
      within(groups[2] as HTMLElement).getByRole("link", {
        name: "Show cost per call, Review",
      }),
    ).toBeTruthy();
    expect(screen.getByRole("heading", { name: "Parked · 1" })).toBeTruthy();
  });

  it("names the rule that parks a tree once it is known", () => {
    render(
      <AccountContext value={testAccount}>
        <MemoryRouter>
          <WorkList trees={[axum]} now={NOW} parkedAfterDays={3} />
        </MemoryRouter>
      </AccountContext>,
    );

    expect(
      screen.getByRole("heading", {
        name: "Parked · 1 · untouched for 3 days or more",
      }),
    ).toBeTruthy();
  });

  it("says how long a parked tree has been stopped, and offers to pick it up", () => {
    renderList([axum]);

    const row = screen.getByRole("link", { name: "Upgrade axum, Pick up" });
    expect(row.getAttribute("href")).toBe("/t/team-1/work/s/axum");
    expect(within(row).getByText("Stopped 6 days ago")).toBeTruthy();
    expect(within(row).getByText("Pick up")).toBeTruthy();
  });

  it("shows the question, tasks, machine and cost, and offers to answer", () => {
    renderList([heartbeat]);

    const row = screen.getByRole("link", { name: /Heartbeat backoff/ });
    expect(row.getAttribute("href")).toBe("/t/team-1/work/s/heartbeat");
    expect(row.getAttribute("aria-label")).toBe("Heartbeat backoff, Answer");
    expect(
      within(row).getByText("Tester asks: 3 or 5 missed beats?"),
    ).toBeTruthy();
    expect(within(row).getByText("4 of 6 tasks")).toBeTruthy();
    expect(within(row).getByText("dock-02")).toBeTruthy();
    expect(within(row).getByText("$1.84")).toBeTruthy();
    expect(within(row).getByText("Answer")).toBeTruthy();
  });

  it("shows the cost as unknown when a member's calls have no cost", () => {
    renderList([
      tree(member("a", { summary: "Priced" }), [], { cost: 0.5 }),
      tree(
        member("b", { summary: "Partly priced" }),
        [member("c", { parent_id: "b", unknown_cost_calls: 2 })],
        { cost: 0.5 },
      ),
      tree(member("d", { summary: "Unpriced", unknown_cost_calls: 1 })),
    ]);

    const cost = (name: RegExp) =>
      within(screen.getByRole("link", { name })).getByText(/\$|unknown/)
        .textContent;
    expect(cost(/^Priced/)).toBe("$0.50");
    expect(cost(/^Partly priced/)).toBe("$0.50 + unknown");
    expect(cost(/^Unpriced/)).toBe("unknown");
  });

  it("names a tree by its brief when it has no summary, and offers to open it", () => {
    renderList([mapPort]);

    const row = screen.getByRole("link", { name: /Port the project map/ });
    expect(within(row).getByText("Writing the lane card")).toBeTruthy();
    expect(within(row).getByText("Open")).toBeTruthy();
    expect(within(row).queryByText(/tasks/)).toBeNull();
  });

  it("leaves out a group with no trees", () => {
    renderList([mapPort]);

    expect(
      screen.getAllByRole("region").map((g) => g.getAttribute("aria-label")),
    ).toEqual(["Running"]);
  });
});
