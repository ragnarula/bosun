import { usePaths } from "../account/account";
import { Link } from "react-router";
import type { TreeCard, TreeGroup } from "../api/types";
import { costText, unknownCostCalls } from "../data/cost";
import { groupTrees, memberTitle } from "../shell/sidebarGroups";
import styles from "./WorkList.module.css";

const DAY_MS = 24 * 60 * 60 * 1000;

const ACTIONS: Record<TreeGroup, string> = {
  needs_you: "Answer",
  working: "Open",
  to_review: "Review",
  parked: "Pick up",
};

/** Every tree in groups by what it needs from the reader, those that need the
 * reader first. `now` dates the parked trees, and `parkedAfterDays`, once
 * known, names the rule that parks them. */
export function WorkList({
  trees,
  now,
  parkedAfterDays,
}: {
  trees: TreeCard[];
  now: number;
  parkedAfterDays?: number;
}) {
  return groupTrees(trees, "state").map((group) => (
    <section
      key={group.label}
      aria-label={group.label}
      className={`${styles.group} ${group.state ? styles[group.state] : ""}`}
    >
      <h2 className={styles.heading}>
        {group.label} · {group.trees.length}
        {group.state === "parked" &&
          parkedAfterDays !== undefined &&
          ` · untouched for ${days(parkedAfterDays)} or more`}
      </h2>
      {group.trees.map((tree) => (
        <WorkRow key={tree.root.id} tree={tree} now={now} />
      ))}
    </section>
  ));
}

/** What the Work screen says in place of the list when it lists nothing. */
export function EmptyWork({ title, hint }: { title: string; hint?: string }) {
  return (
    <div className={styles.empty}>
      <p>{title}</p>
      {hint && <p className={styles.hint}>{hint}</p>}
    </div>
  );
}

function WorkRow({ tree, now }: { tree: TreeCard; now: number }) {
  const paths = usePaths();
  const { done, total } = tree.tasks;
  const title = memberTitle(tree.root);
  const action = ACTIONS[tree.group];
  return (
    <Link
      to={paths.session(tree.root.id)}
      aria-label={`${title}, ${action}`}
      className={styles.row}
    >
      <span className={styles.main}>
        <span className={styles.title}>{title}</span>
        <Caption tree={tree} now={now} />
      </span>
      {total > 0 && (
        <span className={styles.tasks}>
          <span>
            {done} of {total} tasks
          </span>
          <span aria-hidden="true" className={styles.bar}>
            <span style={{ width: `${(done / total) * 100}%` }} />
          </span>
        </span>
      )}
      <span className={styles.machine}>{tree.root.node}</span>
      <span className={styles.cost}>
        {costText(tree.cost, unknownCostCalls(tree.members))}
      </span>
      <span
        className={tree.group === "needs_you" ? styles.answer : styles.open}
      >
        {action}
      </span>
    </Link>
  );
}

/** The open question with who asks it, how long a parked tree has been
 * quiet, else what the root does now. */
function Caption({ tree, now }: { tree: TreeCard; now: number }) {
  const { question } = tree;
  if (question) {
    const asker =
      tree.members.find((member) => member.id === question.origin)?.name ??
      "An agent";
    return (
      <span className={styles.question}>
        {asker} asks: {question.caption}
      </span>
    );
  }
  if (tree.group === "parked") {
    return (
      <span className={styles.caption}>
        {stoppedAgo(now - tree.active_at_ms)}
      </span>
    );
  }
  const caption = tree.root.status.caption;
  return caption ? <span className={styles.caption}>{caption}</span> : null;
}

function stoppedAgo(quietMs: number): string {
  const quietDays = Math.floor(quietMs / DAY_MS);
  return quietDays < 1 ? "Stopped today" : `Stopped ${days(quietDays)} ago`;
}

function days(count: number): string {
  return count === 1 ? "1 day" : `${count} days`;
}
