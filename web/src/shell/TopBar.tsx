import type { ReactNode } from "react";
import styles from "./TopBar.module.css";

/** A screen's header, which spans the main area and stays at the top of the
 * viewport while the rest of the screen scrolls. It must be a direct child
 * of the main area, or it scrolls away with its parent. */
export function TopBar({
  className,
  children,
}: {
  className?: string;
  children: ReactNode;
}) {
  return (
    <header className={[styles.bar, className].filter(Boolean).join(" ")}>
      {children}
    </header>
  );
}
