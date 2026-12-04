import type { MemberState } from "../api/types";
import styles from "./StatusDot.module.css";

/** A small mark of a member's state. Its words are next to it for readers
 * that do not see the colour. */
export function StatusDot({ state }: { state: MemberState | "down" }) {
  return (
    <span aria-hidden="true" className={`${styles.dot} ${styles[state]}`} />
  );
}
