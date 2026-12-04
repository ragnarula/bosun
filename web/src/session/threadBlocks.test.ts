import { describe, expect, it } from "vitest";
import type { CrewView, Item } from "../api/types";
import { member, noDecisions } from "../testing/fixtures";
import { threadBlocks, workSummary, type ThreadBlock } from "./threadBlocks";

const MIN = 60_000;

function item(
  id: string,
  author: string,
  atMin: number,
  body: Record<string, unknown>,
  threads = [author],
): Item {
  return { id, author, threads, at_ms: atMin * MIN, ...body } as Item;
}

const text = (id: string, author: string, atMin: number, words: string) =>
  item(id, author, atMin, { type: "text", text: words });
const tools = (id: string, author: string, atMin: number, calls: number) =>
  item(id, author, atMin, {
    type: "tools",
    text: `Ran ${calls} commands`,
    calls: Array.from({ length: calls }, () => ({ name: "shell" })),
    more_calls: 0,
  });
const order = (id: string, child: string, atMin: number) =>
  item(id, "root", atMin, { type: "order", child, text: "do it" });

function crewOf(items: Item[]): CrewView {
  return {
    root_id: "root",
    decisions: noDecisions,
    cost: 0,
    members: [member("root"), member("a"), member("b")],
    items,
    tasks: [],
    files: [],
  };
}

function shape(blocks: ThreadBlock[]) {
  return blocks.map((block) =>
    block.kind === "item"
      ? block.item.id
      : `work:${block.items.map((each) => each.id).join(",")}`,
  );
}

describe("threadBlocks", () => {
  it("keeps the member's own items and folds each run of work into one block", () => {
    const crew = crewOf([
      item("1", "root", 0, { type: "received", text: "go" }),
      tools("2", "root", 1, 2),
      order("3", "a", 2),
      text("4", "root", 3, "done"),
      tools("5", "a", 3, 1),
      tools("6", "root", 4, 1),
    ]);
    expect(shape(threadBlocks(crew, "root"))).toEqual([
      "1",
      "work:2,3",
      "4",
      "work:6",
    ]);
  });

  it("leaves answers out, since their question shows them", () => {
    const crew = crewOf([
      item("1", "root", 0, { type: "answer", text: "yes" }),
      text("2", "root", 0, "ok"),
    ]);
    expect(shape(threadBlocks(crew, "root"))).toEqual(["2"]);
  });

  it("gives each order the child's work up to the next order to it", () => {
    const crew = crewOf([
      order("1", "a", 0),
      order("2", "b", 0),
      tools("3", "a", 1, 2),
      tools("4", "b", 1, 4),
      text("5", "root", 2, "next"),
      order("6", "a", 3),
      tools("7", "a", 4, 3),
    ]);
    const blocks = threadBlocks(crew, "root");
    const first = blocks[0];
    if (first?.kind !== "work") throw new Error("expected a work block");
    expect(first.subagents.map((each) => each.toolCalls)).toEqual([2, 4]);
    expect(first.toolCalls).toBe(6);

    const last = blocks[2];
    if (last?.kind !== "work") throw new Error("expected a work block");
    expect(last.subagents[0]?.work.map((each) => each.id)).toEqual(["7"]);
  });

  it("times a run from its first item to the next block", () => {
    const crew = crewOf([
      tools("1", "root", 0, 1),
      order("2", "a", 1),
      text("3", "root", 6, "done"),
    ]);
    const block = threadBlocks(crew, "root")[0];
    if (block?.kind !== "work") throw new Error("expected a work block");
    expect(block.ms).toBe(6 * MIN);
    expect(workSummary(block)).toBe("Worked 6 min · 1 subagent · 1 tool call");
  });

  it("keeps the words of a lone fold of tool calls", () => {
    const crew = crewOf([tools("1", "root", 0, 6), text("2", "root", 0, "x")]);
    const block = threadBlocks(crew, "root")[0];
    if (block?.kind !== "work") throw new Error("expected a work block");
    expect(workSummary(block)).toBe("Ran 6 commands");
  });
});
