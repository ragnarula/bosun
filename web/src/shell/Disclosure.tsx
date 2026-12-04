import { useState, type ReactNode } from "react";
import styles from "./Disclosure.module.css";

/** A labelled group that one press opens or closes. */
export function Disclosure({
  label,
  note,
  initiallyOpen,
  children,
}: {
  label: string;
  note?: ReactNode;
  initiallyOpen: boolean;
  children: ReactNode;
}) {
  const [open, setOpen] = useState(initiallyOpen);
  return (
    <div>
      <button
        type="button"
        className={styles.summary}
        aria-expanded={open}
        onClick={() => setOpen(!open)}
      >
        <span className={styles.label}>{label}</span>{" "}
        {note !== undefined && <span className={styles.note}>{note}</span>}
      </button>
      {open && <div className={styles.body}>{children}</div>}
    </div>
  );
}
