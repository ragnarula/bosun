import type { TreeCard, TreeGroup } from "../api/types";
import { STATE_GROUPS } from "../shell/sidebarGroups";
import styles from "./FilterChips.module.css";

export type WorkFilter = TreeGroup | "all";

/** One chip for all trees and one for each group, each with its count. */
export function FilterChips({
  trees,
  value,
  onChange,
}: {
  trees: TreeCard[];
  value: WorkFilter;
  onChange: (filter: WorkFilter) => void;
}) {
  const chips: { filter: WorkFilter; label: string; count: number }[] = [
    { filter: "all", label: "All", count: trees.length },
    ...STATE_GROUPS.map(({ group, label }) => ({
      filter: group,
      label,
      count: trees.filter((tree) => tree.group === group).length,
    })),
  ];
  return (
    <div role="group" aria-label="Filter work" className={styles.chips}>
      {chips.map(({ filter, label, count }) => (
        <button
          key={filter}
          type="button"
          aria-pressed={value === filter}
          className={styles.chip}
          onClick={() => onChange(filter)}
        >
          {label} {count}
        </button>
      ))}
    </div>
  );
}
