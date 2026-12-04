import type { FileChange, Member, TreeCard, TreeGroup } from "../api/types";

export type GroupBy = "state" | "machine";

export interface SidebarGroup {
  label: string;
  /** Present when the trees are grouped by state. */
  state?: TreeGroup;
  /** Present when the trees are grouped by machine. */
  machine?: { up: boolean };
  trees: TreeCard[];
}

/** Each group a tree can be in, in the order the reader works through them. */
export const STATE_GROUPS: { group: TreeGroup; label: string }[] = [
  { group: "needs_you", label: "Needs you" },
  { group: "working", label: "Running" },
  { group: "to_review", label: "To review" },
  { group: "parked", label: "Parked" },
];

/** The words a member shows: its summary, else the first line of its prompt,
 * else its name. */
export function memberTitle(member: Member): string {
  return member.summary || member.brief || member.name;
}

/** The trees in groups, each group keeping the trees' order. Empty groups are
 * left out. */
export function groupTrees(trees: TreeCard[], by: GroupBy): SidebarGroup[] {
  if (by === "state") {
    return STATE_GROUPS.map(({ group, label }) => ({
      label,
      state: group,
      trees: trees.filter((tree) => tree.group === group),
    })).filter((group) => group.trees.length > 0);
  }
  const machines = [...new Set(trees.map((tree) => tree.root.node))].sort();
  return machines.map((machine) => {
    const onMachine = trees.filter((tree) => tree.root.node === machine);
    return {
      label: machine,
      machine: { up: onMachine.some((tree) => tree.node_up) },
      trees: onMachine,
    };
  });
}

/** Lines added and removed over every file, as "+212 −48". */
export function lineCounts(files: FileChange[]): string {
  let added = 0;
  let removed = 0;
  for (const file of files) {
    added += Number(file.lines?.[0] ?? 0);
    removed += Number(file.lines?.[1] ?? 0);
  }
  return `+${added} −${removed}`;
}
