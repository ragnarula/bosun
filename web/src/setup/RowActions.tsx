import { useId, useRef, useState, type ReactNode } from "react";
import styles from "./Setup.module.css";

/** A ⋯ button that shows a row's less common actions under the row. A press
 * on any of them closes the list. */
export function RowActions({
  name,
  children,
}: {
  /** What the row shows, to name the button for screen readers. */
  name: string;
  children: ReactNode;
}) {
  const [open, setOpen] = useState(false);
  const id = useId();
  const button = useRef<HTMLButtonElement>(null);

  function close() {
    setOpen(false);
    button.current?.focus();
  }

  return (
    <>
      <button
        type="button"
        ref={button}
        className={styles.more}
        aria-label={`More for ${name}`}
        aria-expanded={open}
        aria-controls={id}
        onClick={() => setOpen(!open)}
      >
        ⋯
      </button>
      {open && (
        <div
          id={id}
          role="group"
          aria-label={`Actions for ${name}`}
          className={styles.actions}
          onClick={(event) => {
            if ((event.target as HTMLElement).closest("button")) close();
          }}
          onKeyDown={(event) => {
            if (event.key === "Escape") close();
          }}
        >
          {children}
        </div>
      )}
    </>
  );
}
