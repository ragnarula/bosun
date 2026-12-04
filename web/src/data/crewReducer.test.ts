import { describe, expect, it } from "vitest";
import type { CrewFrame, CrewView, Item } from "../api/types";
import { member, noDecisions } from "../testing/fixtures";
import {
  MAX_FILES,
  MAX_ITEMS,
  crewReducer,
  initialCrewState,
  type CrewState,
} from "./crewReducer";

function text(id: string, author: string, words: string): Item {
  return { id, author, threads: [author], type: "text", text: words };
}

function view(fields: Partial<CrewView> = {}): CrewView {
  return {
    root_id: "root",
    decisions: noDecisions,
    cost: 0,
    members: [member("root"), member("child")],
    items: [],
    tasks: [],
    files: [],
    ...fields,
  };
}

function apply(state: CrewState, ...frames: CrewFrame[]): CrewState {
  return frames.reduce(crewReducer, state);
}

const snapshot = (data: CrewView = view()): CrewFrame => ({
  event: "snapshot",
  data,
});

describe("crewReducer", () => {
  it("ignores frames before the first snapshot", () => {
    const state = apply(initialCrewState, {
      event: "tasks",
      data: [{ content: "a", status: "todo" }],
    });
    expect(state.crew).toBeUndefined();
  });

  it("replaces the crew and clears every live paragraph at a snapshot", () => {
    const first = apply(
      initialCrewState,
      snapshot(view({ items: [text("1", "root", "old")] })),
      { event: "delta", data: { member: "root", text: "Hel" } },
    );
    const second = apply(first, snapshot(view({ items: [] })));
    expect(second.crew?.items).toEqual([]);
    expect(second.live).toEqual({});
  });

  it("replaces the member list at a members frame", () => {
    const state = apply(initialCrewState, snapshot(), {
      event: "members",
      data: [member("root")],
    });
    expect(state.crew?.members.map((each) => each.id)).toEqual(["root"]);
  });

  it("appends an item with a new id and replaces one with a known id in place", () => {
    const state = apply(
      initialCrewState,
      snapshot(
        view({ items: [text("1", "root", "a"), text("2", "root", "b")] }),
      ),
      { event: "item", data: text("3", "root", "c") },
      { event: "item", data: text("1", "root", "a, changed") },
    );
    expect(
      state.crew?.items.map((item) => [
        item.id,
        "text" in item ? item.text : "",
      ]),
    ).toEqual([
      ["1", "a, changed"],
      ["2", "b"],
      ["3", "c"],
    ]);
  });

  it("drops the oldest item past the cap", () => {
    const items = Array.from({ length: MAX_ITEMS }, (_, i) =>
      text(String(i), "root", "x"),
    );
    const state = apply(initialCrewState, snapshot(view({ items })), {
      event: "item",
      data: text("new", "root", "y"),
    });
    expect(state.crew?.items).toHaveLength(MAX_ITEMS);
    expect(state.crew?.items[0]?.id).toBe("1");
    expect(state.crew?.items.at(-1)?.id).toBe("new");
  });

  it("replaces the tree's cost", () => {
    const state = apply(initialCrewState, snapshot(), {
      event: "cost",
      data: 2.5,
    });
    expect(state.crew?.cost).toBe(2.5);
  });

  it("replaces tasks, now and question", () => {
    const now = { by: "root", finished: false, path: "a.rs", tail: [] };
    const question = {
      caption: "Which?",
      item_id: "4",
      origin: "root",
      path: ["root"],
      questions: [{ message: "Which?", options: [] }],
    };
    const state = apply(
      initialCrewState,
      snapshot(),
      { event: "tasks", data: [{ content: "t", status: "done" }] },
      { event: "now", data: now },
      { event: "question", data: question },
    );
    expect(state.crew?.tasks).toEqual([{ content: "t", status: "done" }]);
    expect(state.crew?.now).toEqual(now);
    expect(state.crew?.question).toEqual(question);

    const cleared = apply(
      state,
      { event: "now", data: null },
      { event: "question", data: null },
    );
    expect(cleared.crew?.now).toBeNull();
    expect(cleared.crew?.question).toBeNull();
  });

  it("puts a file first and replaces the earlier entry for its path", () => {
    const file = (path: string, by: string) => ({
      path,
      by,
      op: "edited" as const,
      diff: { lines: [], more: 0 },
    });
    const state = apply(
      initialCrewState,
      snapshot(view({ files: [file("a.rs", "root"), file("b.rs", "root")] })),
      { event: "file", data: file("b.rs", "child") },
      { event: "file", data: file("c.rs", "child") },
    );
    expect(state.crew?.files.map((each) => [each.path, each.by])).toEqual([
      ["c.rs", "child"],
      ["b.rs", "child"],
      ["a.rs", "root"],
    ]);
  });

  it("keeps at most MAX_FILES files", () => {
    const files = Array.from({ length: MAX_FILES }, (_, i) => ({
      path: `f${i}`,
      by: "root",
      op: "edited" as const,
      diff: { lines: [], more: 0 },
    }));
    const state = apply(initialCrewState, snapshot(view({ files })), {
      event: "file",
      data: {
        path: "new",
        by: "root",
        op: "edited",
        diff: { lines: [], more: 0 },
      },
    });
    expect(state.crew?.files).toHaveLength(MAX_FILES);
    expect(state.crew?.files[0]?.path).toBe("new");
  });

  it("adds each delta to its member's live paragraph", () => {
    const state = apply(
      initialCrewState,
      snapshot(),
      { event: "delta", data: { member: "root", text: "Hel" } },
      { event: "delta", data: { member: "child", text: "Hi" } },
      { event: "delta", data: { member: "root", text: "lo" } },
    );
    expect(state.live).toEqual({ root: "Hello", child: "Hi" });
  });

  it("clears a live paragraph at the member's next text item only", () => {
    const state = apply(
      initialCrewState,
      snapshot(),
      { event: "delta", data: { member: "root", text: "Hel" } },
      { event: "delta", data: { member: "child", text: "Hi" } },
      { event: "item", data: text("5", "root", "Hello") },
    );
    expect(state.live).toEqual({ child: "Hi" });

    const tools: Item = {
      id: "6",
      author: "child",
      threads: ["child"],
      type: "tools",
      text: "Read 1 file",
      calls: [],
      more_calls: 0,
    };
    expect(apply(state, { event: "item", data: tools }).live).toEqual({
      child: "Hi",
    });
  });

  it("clears a live paragraph when its member stops working or is gone", () => {
    const working = member("child");
    const idle = member("child", {
      status: { caption: "", state: "idle", word: "ready" },
    });
    const started = apply(
      initialCrewState,
      snapshot(view({ members: [member("root"), working] })),
      { event: "delta", data: { member: "root", text: "a" } },
      { event: "delta", data: { member: "child", text: "b" } },
    );

    const stopped = apply(started, {
      event: "members",
      data: [member("root"), idle],
    });
    expect(stopped.live).toEqual({ root: "a" });

    const gone = apply(started, { event: "members", data: [member("child")] });
    expect(gone.live).toEqual({ child: "b" });
  });

  it("keeps a live paragraph whose delta came before the member showed working", () => {
    const idle = member("child", {
      status: { caption: "", state: "idle", word: "ready" },
    });
    const state = apply(
      initialCrewState,
      snapshot(view({ members: [member("root"), idle] })),
      { event: "delta", data: { member: "child", text: "early" } },
      { event: "members", data: [member("root"), idle] },
    );
    expect(state.live).toEqual({ child: "early" });
  });

  it("marks the crew ended and keeps what it held", () => {
    const state = apply(
      initialCrewState,
      snapshot(view({ items: [text("1", "root", "a")] })),
      { event: "ended", data: {} },
    );
    expect(state.ended).toBe(true);
    expect(state.crew?.items).toHaveLength(1);
  });
});
