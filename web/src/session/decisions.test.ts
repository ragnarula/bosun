import { describe, expect, it } from "vitest";
import { decision, keptMoves } from "../testing/fixtures";
import { shownDecisions } from "./decisions";

const decisions = [
  decision(4, { made: "with_reader", ...keptMoves }),
  decision(3, {
    state: "changed",
    needs_reader: false,
    can_keep: false,
    can_change: false,
  }),
  decision(2),
  decision(1, keptMoves),
];

describe("shownDecisions", () => {
  it("splits what a filter shows into the ones that need the reader and the rest", () => {
    const ids = (filter: Parameters<typeof shownDecisions>[1]) => {
      const { open, settled } = shownDecisions(decisions, filter);
      return [open.map((d) => d.id), settled.map((d) => d.id)];
    };
    expect(ids("all")).toEqual([[2], [4, 3, 1]]);
    expect(ids("need_you")).toEqual([[2], []]);
    expect(ids("alone")).toEqual([[2], [3, 1]]);
    expect(ids("with_reader")).toEqual([[], [4]]);
  });
});
