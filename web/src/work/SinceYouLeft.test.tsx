// @vitest-environment happy-dom
import { AccountContext } from "../account/account";
import { cleanup, render, screen, within } from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { afterEach, describe, expect, it } from "vitest";
import type { SinceYouLeft, TreeCard } from "../api/types";
import { testAccount, member, tree } from "../testing/fixtures";
import { SinceYouLeftCard } from "./SinceYouLeft";

afterEach(cleanup);

const HOUR_MS = 60 * 60 * 1000;
const NOW = 1_000 * HOUR_MS;

const since: SinceYouLeft = {
  seen_at_ms: NOW - 3 * HOUR_MS,
  finished: 2,
  need_you: 2,
  decisions_alone: 3,
  cost: 6.123,
  unknown_cost_calls: 0,
  parked_after_days: 3,
};

const asks = tree(
  member("asks", {
    status: { caption: "", state: "needs_you", word: "needs you" },
  }),
);
const review = tree(member("review"), [], { group: "to_review" });

function renderCard(value: SinceYouLeft | undefined, trees: TreeCard[]) {
  return render(
    <AccountContext value={testAccount}>
      <MemoryRouter>
        <SinceYouLeftCard since={value} trees={trees} now={NOW} />
      </MemoryRouter>
    </AccountContext>,
  );
}

describe("SinceYouLeftCard", () => {
  it("counts what changed, says when the reader left, and links the first tree that needs them", () => {
    renderCard(since, [review, asks]);

    const card = screen.getByRole("region", { name: "Since you left" });
    expect(within(card).getByText("3 h ago")).toBeTruthy();
    const counts = within(card)
      .getAllByRole("listitem")
      .map((item) => item.textContent);
    expect(counts).toEqual([
      "2 finished",
      "2 need you",
      "3 decisions made alone",
      "$6.12 spent",
    ]);
    expect(
      within(card)
        .getByRole("link", { name: "Review in order" })
        .getAttribute("href"),
    ).toBe("/t/team-1/work/s/asks");
  });

  it("links the first tree to review when none needs the reader", () => {
    renderCard({ ...since, need_you: 0 }, [review]);

    expect(
      screen
        .getByRole("link", { name: "Review in order" })
        .getAttribute("href"),
    ).toBe("/t/team-1/work/s/review");
  });

  it("shows nothing before the reader has left the Work list once", () => {
    renderCard({ ...since, seen_at_ms: null }, [asks]);

    expect(screen.queryByRole("region")).toBeNull();
  });

  it("shows the spend as unknown when calls since then have no cost", () => {
    renderCard(
      {
        ...since,
        finished: 0,
        need_you: 0,
        decisions_alone: 0,
        cost: 0,
        unknown_cost_calls: 1,
      },
      [],
    );

    expect(screen.getAllByRole("listitem").at(-1)?.textContent).toBe(
      "unknown spent",
    );
  });

  it("adds unknown to the known spend", () => {
    renderCard({ ...since, unknown_cost_calls: 3 }, [review]);

    expect(screen.getAllByRole("listitem").at(-1)?.textContent).toBe(
      "$6.12 + unknown spent",
    );
  });

  it("shows nothing when nothing changed", () => {
    renderCard(
      { ...since, finished: 0, need_you: 0, decisions_alone: 0, cost: 0 },
      [],
    );

    expect(screen.queryByRole("region")).toBeNull();
  });
});
