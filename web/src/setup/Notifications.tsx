import { useEffect, useState } from "react";
import { useNotifications } from "../platform/context";
import type { NotificationState } from "../platform/platform";
import styles from "./Setup.module.css";
import { useAction } from "./useAction";

const TEXT: Record<NotificationState, string> = {
  on: "On. This device shows a notification when a tree asks you a question or finishes its tasks.",
  off: "Off. Turn on to get a notification when a tree asks you a question or finishes its tasks.",
  denied:
    "Notifications are blocked for this site. Allow them in the browser's site settings.",
  unsupported:
    "This browser cannot notify here. Notifications need HTTPS, and on an iPhone, Bosun added to the Home Screen.",
};

/** Turns push notifications on or off for the device the reader uses. */
export function Notifications() {
  const notifications = useNotifications();
  const [state, setState] = useState<NotificationState>();
  const { busy, error, run } = useAction();

  useEffect(() => {
    let current = true;
    notifications
      .state()
      .then((read) => current && setState(read))
      .catch(() => current && setState("off"));
    return () => {
      current = false;
    };
  }, [notifications]);

  async function change(name: string, call: () => Promise<NotificationState>) {
    await run(name, async () => setState(await call()));
  }

  return (
    <section aria-labelledby="setup-notifications" className={styles.section}>
      <div className={styles.head}>
        <h2 id="setup-notifications" className={styles.heading}>
          Notifications on this device
        </h2>
      </div>
      {error && (
        <p role="alert" className={styles.error}>
          {error}
        </p>
      )}
      {state !== undefined && (
        <div className={`${styles.list} ${styles.row}`}>
          <span className={styles.detail}>{TEXT[state]}</span>
          {state === "off" && (
            <button
              type="button"
              className={styles.button}
              disabled={busy !== undefined}
              onClick={() => void change("Turn on", notifications.subscribe)}
            >
              Turn on
            </button>
          )}
          {state === "on" && (
            <button
              type="button"
              className={styles.button}
              disabled={busy !== undefined}
              onClick={() => void change("Turn off", notifications.unsubscribe)}
            >
              Turn off
            </button>
          )}
        </div>
      )}
    </section>
  );
}
