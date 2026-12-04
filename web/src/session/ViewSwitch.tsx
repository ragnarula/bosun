import styles from "./ViewSwitch.module.css";

export type ThreadOrLog = "thread" | "log";

/** Two buttons that show a member's thread or its Log. */
export function ViewSwitch({
  shown,
  onShow,
}: {
  shown: ThreadOrLog;
  onShow: (view: ThreadOrLog) => void;
}) {
  return (
    <div role="group" aria-label="Show" className={styles.switch}>
      {(["thread", "log"] as const).map((view) => (
        <button
          key={view}
          type="button"
          aria-pressed={shown === view}
          onClick={() => onShow(view)}
        >
          {view === "thread" ? "Thread" : "Log"}
        </button>
      ))}
    </div>
  );
}
