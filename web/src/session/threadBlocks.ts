import type { CrewView, Item, Order } from "../api/types";

export type OrderItem = Extract<Item, { type: "order" }> & Order;
type WorkItem = Extract<Item, { type: "tools" | "diff" | "order" }>;

/** The work one order started: the child's own tool calls and edits made
 * after the order and before the next order to the same child. */
export interface Subagent {
  order: OrderItem;
  work: Item[];
  toolCalls: number;
}

/** One block of a member's thread, as the session screen draws it. */
export type ThreadBlock =
  | { kind: "item"; item: Item }
  | {
      kind: "work";
      /** The id of the run's first item. */
      id: string;
      /** The member's own tool calls, edits and orders, in order. */
      items: WorkItem[];
      subagents: Subagent[];
      /** The member's and its subagents' tool calls. */
      toolCalls: number;
      /** How long the run took, from its first item to the next block, or to
       * its newest item when it is the last block. */
      ms: number;
    };

const WORK_TYPES = new Set<Item["type"]>(["tools", "diff", "order"]);

function isWork(item: Item): item is WorkItem {
  return WORK_TYPES.has(item.type);
}

/** The thread of member `memberId` in blocks: each run of tool calls, edits
 * and orders between two messages becomes one block, and every other item is
 * its own. Answers are left out: their question shows them. */
export function threadBlocks(crew: CrewView, memberId: string): ThreadBlock[] {
  const blocks: ThreadBlock[] = [];
  let run: WorkItem[] = [];
  const endRun = (nextAt: number | null | undefined) => {
    if (run.length === 0) return;
    blocks.push(workBlock(crew, run, nextAt));
    run = [];
  };
  for (const item of crew.items) {
    if (!item.threads.includes(memberId) || item.type === "answer") continue;
    if (isWork(item)) {
      run.push(item);
    } else {
      endRun(item.at_ms);
      blocks.push({ kind: "item", item });
    }
  }
  endRun(undefined);
  return blocks;
}

function workBlock(
  crew: CrewView,
  items: WorkItem[],
  nextAt: number | null | undefined,
): Extract<ThreadBlock, { kind: "work" }> {
  const subagents = items
    .filter((item): item is OrderItem => item.type === "order")
    .map((order) => subagentOf(crew, order));
  const toolCalls =
    items.reduce((sum, item) => sum + callCount(item), 0) +
    subagents.reduce((sum, each) => sum + each.toolCalls, 0);
  const stamps = [...items, ...subagents.flatMap((each) => each.work)]
    .map((item) => item.at_ms)
    .filter((at): at is number => typeof at === "number");
  const start = Math.min(...stamps);
  const end = nextAt ?? Math.max(...stamps);
  return {
    kind: "work",
    id: items[0]?.id ?? "",
    items,
    subagents,
    toolCalls,
    ms: stamps.length > 0 && end > start ? end - start : 0,
  };
}

// The server does not tie a child's items to the order that started them, so
// this groups them by item id for display only. When the crew's item cap has
// dropped a child's early items, its count is low.
function subagentOf(crew: CrewView, order: OrderItem): Subagent {
  const child = order.child;
  if (!child) return { order, work: [], toolCalls: 0 };
  const from = Number(order.id);
  const next = crew.items.find(
    (item) =>
      item.type === "order" && item.child === child && Number(item.id) > from,
  );
  const until = next ? Number(next.id) : Infinity;
  const work = crew.items.filter(
    (item) =>
      item.author === child &&
      item.threads[0] === child &&
      (item.type === "tools" || item.type === "diff") &&
      Number(item.id) > from &&
      Number(item.id) < until,
  );
  return {
    order,
    work,
    toolCalls: work.reduce((sum, item) => sum + callCount(item), 0),
  };
}

function callCount(item: Item): number {
  if (item.type === "tools") return item.calls.length + item.more_calls;
  return item.type === "diff" ? 1 : 0;
}

/** The one line a closed work block shows. A run of one fold of tool calls
 * keeps that fold's own words, such as "Read 6 files". */
export function workSummary(
  block: Extract<ThreadBlock, { kind: "work" }>,
): string {
  const minutes = Math.round(block.ms / 60_000);
  const only = block.items.length === 1 ? block.items[0] : undefined;
  if (only?.type === "tools" && block.subagents.length === 0) {
    return minutes >= 1 ? `${only.text} · ${minutes} min` : only.text;
  }
  const parts = [minutes >= 1 ? `Worked ${minutes} min` : "Worked"];
  if (block.subagents.length > 0) {
    parts.push(count(block.subagents.length, "subagent"));
  }
  if (block.toolCalls > 0) parts.push(count(block.toolCalls, "tool call"));
  return parts.join(" · ");
}

export function count(n: number, noun: string): string {
  return `${n} ${noun}${n === 1 ? "" : "s"}`;
}
