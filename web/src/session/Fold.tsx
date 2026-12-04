import { useState, type ReactNode } from "react";
import styles from "./Thread.module.css";

/** One line that one press opens to show what it folds. */
export function Fold({
  summary,
  children,
}: {
  summary: ReactNode;
  children: ReactNode;
}) {
  const [open, setOpen] = useState(false);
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
