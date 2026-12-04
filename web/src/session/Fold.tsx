import { useState, type ReactNode } from "react";
import styles from "./Thread.module.css";

/** One line that one press opens to show what it folds. A caller that
 * passes `open` and `onToggle` holds the state; otherwise the fold does. */
export function Fold({
  summary,
  children,
  open: held,
  onToggle,
}: {
  summary: ReactNode;
  children: ReactNode;
  open?: boolean;
  onToggle?: (open: boolean) => void;
}) {
  const [own, setOwn] = useState(false);
  const open = held ?? own;
  const setOpen = onToggle ?? setOwn;
  return (
    <div className={styles.fold}>
      <button
        type="button"
        className={styles.foldSummary}
        aria-expanded={open}
        onClick={() => setOpen(!open)}
      >
        <span aria-hidden="true" className={styles.chevron}>
          {open ? "▾" : "▸"}
        </span>
        {summary}
      </button>
      {open && <div className={styles.foldBody}>{children}</div>}
    </div>
  );
}
