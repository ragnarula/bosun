import { useId, useRef, useState } from "react";
import { Link, useMatch } from "react-router";
import { patterns, teamPaths } from "../routes";
import { useDismiss } from "../shell/useDismiss";
import { useAccount } from "./account";
import styles from "./AccountMenu.module.css";

/** The current team and the user's email, with a menu that opens another of
 * the user's teams or signs out. */
export function AccountMenu() {
  const { me, team, signOut } = useAccount();
  const onSetup = useMatch(patterns.setup) !== null;
  const [open, setOpen] = useState(false);
  const [error, setError] = useState<string>();
  const menuId = useId();
  const button = useRef<HTMLButtonElement>(null);
  const menu = useRef<HTMLDivElement>(null);
  useDismiss(open, () => {
    setOpen(false);
    button.current?.focus();
  }, [menu, button]);

  async function onSignOut() {
    setError(undefined);
    try {
      await signOut();
    } catch {
      setError("Sign out failed. Try again.");
    }
  }

  return (
    <div className={styles.account}>
      <button
        type="button"
        className={styles.button}
        aria-label={`Team ${team.name}, signed in as ${me.user.email ?? me.user.id}`}
        aria-expanded={open}
        aria-controls={menuId}
        ref={button}
        onClick={() => setOpen(!open)}
      >
        <span className={styles.team}>{team.name}</span>
        <span className={styles.email}>{me.user.email ?? me.user.id}</span>
      </button>
      {open && (
        <div id={menuId} className={styles.menu} ref={menu}>
          <div role="group" aria-label="Teams" className={styles.teams}>
            {me.teams.map((each) => {
              // Another team opens on the same place: Setup, or Work.
              const to = teamPaths(each.id);
              return (
                <Link
                  key={each.id}
                  to={onSetup ? to.setup : to.work}
                  aria-current={each.id === team.id ? "true" : undefined}
                  onClick={() => setOpen(false)}
                >
                  {each.name}
                </Link>
              );
            })}
          </div>
          <button type="button" onClick={() => void onSignOut()}>
            Sign out
          </button>
          {error && (
            <p role="alert" className={styles.error}>
              {error}
            </p>
          )}
        </div>
      )}
    </div>
  );
}
