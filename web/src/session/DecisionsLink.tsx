import { usePaths } from "../account/account";
import { Link } from "react-router";
import type { TreeDecisions } from "../api/types";
import { StatusDot } from "../shell/StatusDot";
import styles from "./DecisionsLink.module.css";
import { count } from "./threadBlocks";

/** A full-width link to the tree's Decisions view with their counts, amber
 * while some need the reader. Nothing when the tree has no decisions. */
export function DecisionsLink({
  rootId,
  decisions,
}: {
  rootId: string;
  decisions: TreeDecisions;
}) {
  const paths = usePaths();
  const { need_you, settled } = decisions;
  if (decisions.decisions.length === 0) {
    return null;
  }
  const needsYou = need_you > 0;
  return (
    <Link
      to={paths.session(rootId, "decisions")}
      className={`${styles.link} ${needsYou ? styles.needsYou : ""}`}
    >
      <StatusDot state={needsYou ? "needs_you" : "stopped"} />
      <span className={styles.counts}>
        {needsYou ? (
          <>
            <b>
              {count(need_you, "decision")} {need_you === 1 ? "needs" : "need"}{" "}
              you
            </b>
            {settled > 0 && (
              <span className={styles.settled}> · {settled} settled</span>
            )}
          </>
        ) : (
          <>
            <b>{count(decisions.decisions.length, "decision")}</b>
            <span className={styles.settled}> · all settled</span>
          </>
        )}
      </span>{" "}
      <span className={styles.all}>All decisions ›</span>
    </Link>
  );
}
