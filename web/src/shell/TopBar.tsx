import type { ReactNode } from "react";
import styles from "./TopBar.module.css";

/** A screen's top row, which stays at the top of the viewport while the rest
 * of the screen scrolls. Its parent must span the whole screen, or the row
 * scrolls away with the parent. */
export function TopBar({ children }: { children: ReactNode }) {
  return <div className={styles.bar}>{children}</div>;
}
