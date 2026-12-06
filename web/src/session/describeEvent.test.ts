import { describe, expect, it } from "vitest";
import { describeEvent } from "./describeEvent";

describe("describeEvent", () => {
  it("shows a model call's cost, or that it is unknown", () => {
    const call = {
      kind: "model_call" as const,
      call_kind: "completion",
      model: "flash",
      provider: "openai",
      input_tokens: 10,
      output_tokens: 2,
    };

    expect(describeEvent({ ...call, cost: 0.00125 }).text).toBe(
      "flash · 10 in · 2 out · $0.0013",
    );
    expect(describeEvent({ ...call, cost: null }).text).toBe(
      "flash · 10 in · 2 out · cost unknown",
    );
  });
});
