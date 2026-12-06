import { usePaths } from "../account/account";
import { NavLink } from "react-router";
import type { TreeCard } from "../api/types";
import { SetupIcon, WorkIcon } from "./icons";
import styles from "./TabBar.module.css";

/** The phone's two places, with how many trees need the reader on Work. */
export function TabBar({ trees }: { trees: TreeCard[] | undefined }) {
  const paths = usePaths();
  const needYou =
    trees?.filter((tree) => tree.group === "needs_you").length ?? 0;
  return (
    <nav aria-label="Main" className={styles.tabBar}>
      <NavLink to={paths.work} className={styles.tab}>
        <WorkIcon />
        Work
        {needYou > 0 && (
          <span className={styles.badge}>
            {needYou}
            <span className="visually-hidden"> need you</span>
          </span>
        )}
      </NavLink>
      <NavLink to={paths.setup} className={styles.tab}>
        <SetupIcon />
        Setup
      </NavLink>
    </nav>
  );
}
