import type { ReactNode } from "react";
import { AccountMenu } from "../account/AccountMenu";
import { useShellData } from "../shell/shellData";
import styles from "./Screen.module.css";

/** A screen's title, with any `actions` beside it, above its content. On a
 * phone, which has no sidebar, the header also holds the account menu. */
export function Screen({
  title,
  actions,
  children,
}: {
  title: string;
  actions?: ReactNode;
  children?: ReactNode;
}) {
  const { laptop } = useShellData();
  return (
    <div className={styles.screen}>
      <div className={styles.header}>
        <h1 className={styles.title}>{title}</h1>
        {/* Beside the title, so its menu opens from the right edge. */}
        {!laptop && <AccountMenu />}
        {actions}
      </div>
      {children}
    </div>
  );
}
