import { describe, expect, it } from "vitest";
import { member } from "../testing/fixtures";
import { costText, unknownCostCalls } from "./cost";

describe("costText", () => {
  it("shows a known cost in dollars", () => {
    expect(costText(1.234, 0)).toBe("$1.23");
    expect(costText(0.00012, 0, 4)).toBe("$0.0001");
  });

  it("shows unknown when every call's cost is unknown", () => {
    expect(costText(0, 2)).toBe("unknown");
  });

  it("adds unknown to the known part when some calls have no cost", () => {
    expect(costText(1.5, 1)).toBe("$1.50 + unknown");
  });
});

describe("unknownCostCalls", () => {
  it("sums the members' calls without a cost", () => {
    expect(
      unknownCostCalls([
        member("a", { unknown_cost_calls: 2 }),
        member("b"),
        member("c", { unknown_cost_calls: 1 }),
      ]),
    ).toBe(3);
  });
});
