import { usePaths } from "../account/account";
import { Link } from "react-router";
import type { SinceYouLeft, TreeCard } from "../api/types";
import { costText } from "../data/cost";
import { ago } from "../data/duration";
import styles from "./SinceYouLeft.module.css";

/** What changed since the reader last left the Work list, with a link to the
 * first tree that needs the reader, else the first to review. Nothing shows
 * before the reader has left the list once, or when nothing changed. */
export function SinceYouLeftCard({
  since,
  trees,
  now,
}: {
  since: SinceYouLeft | undefined;
  trees: TreeCard[] | undefined;
  now: number;
}) {
  const paths = usePaths();
  if (since?.seen_at_ms == null) return null;
  const { finished, need_you, decisions_alone, cost, unknown_cost_calls } =
    since;
  if (
    finished + need_you + decisions_alone + unknown_cost_calls === 0 &&
    cost === 0
  ) {
    return null;
  }
  const next =
    trees?.find((tree) => tree.group === "needs_you") ??
    trees?.find((tree) => tree.group === "to_review");
  return (
    <section aria-label="Since you left" className={styles.card}>
      <h2 className={styles.title}>Since you left</h2>
      <span className={styles.ago}>{ago(now - since.seen_at_ms)}</span>
      <ul className={styles.counts}>
        <li>
          <b>{finished}</b> finished
        </li>
        <li className={styles.needYou}>
          <b>{need_you}</b> {need_you === 1 ? "needs you" : "need you"}
        </li>
        <li className={styles.decisions}>
          <b>{decisions_alone}</b>{" "}
          {decisions_alone === 1 ? "decision" : "decisions"} made alone
        </li>
        <li>
          <b>{costText(cost, unknown_cost_calls)}</b>
          <span className={styles.wide}> spent</span>
        </li>
      </ul>
      {next && (
        <Link
          to={paths.session(next.root.id)}
          aria-label="Review in order"
          className={styles.review}
        >
          {/* One inline run, so the space before "in order" stays inside the
              flex link. */}
          <span>
            Review<span className={styles.wide}> in order</span>
          </span>
        </Link>
      )}
    </section>
  );
}
