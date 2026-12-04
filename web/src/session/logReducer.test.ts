import { describe, expect, it } from "vitest";
import type { EventFrame } from "../api/types";
import {
  MAX_LOG_EVENTS,
  canLoadEarlier,
  initialLogState,
  logReducer,
  type LogAction,
  type LogState,
} from "./logReducer";

function frame(
  seq: number,
  kind: "warning" | "message" = "warning",
): EventFrame {
  return kind === "warning"
    ? { seq, event: { kind: "warning", text: `w${seq}` } }
    : {
        seq,
        event: {
          kind: "message",
          message: { role: "assistant", block: { kind: "text", text: "t" } },
        },
      };
}

const apply = (state: LogState, ...actions: LogAction[]) =>
  actions.reduce(logReducer, state);
const seqs = (state: LogState) => state.events.map((each) => each.seq);

describe("logReducer", () => {
  it("starts again at a history frame and appends events in order", () => {
    const state = apply(
      initialLogState,
      { event: "event", data: frame(1) },
      { event: "history", data: { before: 5, more: true } },
      { event: "event", data: frame(5) },
      { event: "event", data: frame(6) },
      { event: "event", data: frame(6) },
    );
    expect(seqs(state)).toEqual([5, 6]);
    expect(state.more).toBe(true);
  });

  it("adds deltas to the live text and clears it at a message", () => {
    const state = apply(
      initialLogState,
      { event: "delta", data: { text: "Hel" } },
      { event: "delta", data: { text: "lo" } },
    );
    expect(state.live).toBe("Hello");
    expect(apply(state, { event: "event", data: frame(1) }).live).toBe("Hello");
    expect(
      apply(state, { event: "event", data: frame(2, "message") }).live,
    ).toBe("");
  });

  it("puts an earlier page before the events it holds", () => {
    const state = apply(
      initialLogState,
      { event: "history", data: { before: 3, more: true } },
      { event: "event", data: frame(3) },
      {
        event: "page",
        data: { events: [frame(1), frame(2), frame(3)], more: false },
        generation: 1,
      },
    );
    expect(seqs(state)).toEqual([1, 2, 3]);
    expect(canLoadEarlier(state)).toBe(false);
  });

  it("drops a page read before a newer history frame", () => {
    const state = apply(
      initialLogState,
      { event: "history", data: { before: 3, more: true } },
      { event: "event", data: frame(3) },
      { event: "history", data: { before: 9, more: true } },
      { event: "event", data: frame(9) },
      {
        event: "page",
        data: { events: [frame(1), frame(2)], more: false },
        generation: 1,
      },
    );
    expect(seqs(state)).toEqual([9]);
  });

  it("drops the oldest events past the cap and keeps no page beyond it", () => {
    let state = apply(initialLogState, {
      event: "history",
      data: { more: false },
    });
    for (let seq = 1; seq <= MAX_LOG_EVENTS + 1; seq++) {
      state = logReducer(state, { event: "event", data: frame(seq + 10) });
    }
    expect(state.events).toHaveLength(MAX_LOG_EVENTS);
    expect(state.events[0]?.seq).toBe(12);
    expect(state.more).toBe(true);
    expect(canLoadEarlier(state)).toBe(false);
  });
});
