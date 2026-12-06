import { useEffect } from "react";
import { Outlet, useMatch } from "react-router";
import type { TreeCard } from "../api/types";
import { useChanges, useNodes, useTrees } from "../data/queries";
import { useCrew } from "../data/useCrew";
import { useMediaQuery } from "../data/useMediaQuery";
import { AccountMenu } from "../account/AccountMenu";
import { useNotifications, usePlatform } from "../platform/context";
import styles from "./AppShell.module.css";
import { patterns } from "../routes";
import { useSeenOnLeave } from "../work/useSeenOnLeave";
import type { OpenCrew, ShellData } from "./shellData";
import { Sidebar } from "./Sidebar";
import { TabBar } from "./TabBar";
import { Unreachable } from "./Unreachable";

// The same width as the media query in `AppShell.module.css`.
const LAPTOP = "(min-width: 900px)";

/** The sidebar on a laptop, the tab bar on a phone, and the screen of the
 * current route beside or above them. */
export function AppShell() {
  const trees = useTrees();
  const { data: nodes } = useNodes();
  const laptop = useMediaQuery(LAPTOP);
  const treesFailed = trees.error !== undefined;
  // The shell holds the open tree's one crew stream and one read of its
  // changes, which the sidebar and the session screen share.
  const openId = useMatch(patterns.anySessionView)?.params.id ?? null;
  const streamId = openId && rootOf(trees.data, openId);
  const state = useCrew(streamId);
  const changes = useChanges(state.crew?.root_id ?? null);
  const openCrew: OpenCrew = { state, changes };
  useBadge(trees.data);
  useResentSubscription();
  useSeenOnLeave(useMatch(patterns.work) !== null);
  return (
    <div className={styles.shell}>
      {laptop && (
        <div className={styles.sidebar}>
          <Sidebar
            trees={trees.data}
            treesFailed={treesFailed}
            nodes={nodes}
            openCrew={openCrew}
            account={<AccountMenu />}
          />
        </div>
      )}
      <main className={styles.main}>
        {!laptop && treesFailed && <Unreachable />}
        <Outlet
          context={
            { trees: trees.data, nodes, openCrew, laptop } satisfies ShellData
          }
        />
      </main>
      {!laptop && <TabBar trees={trees.data} />}
    </div>
  );
}

/** The root of the tree that session `id` belongs to, or `id` itself while
 * the trees are not loaded or do not list it. */
function rootOf(trees: TreeCard[] | undefined, id: string): string {
  const tree = trees?.find((each) => each.members.some((m) => m.id === id));
  return tree?.root.id ?? id;
}

/** Sends a subscription this device holds again once per team load, so a
 * control plane that lost it sends to it again. */
function useResentSubscription() {
  const notifications = useNotifications();
  useEffect(() => {
    notifications.state().catch((error: unknown) => {
      console.warn("notifications could not be checked", error);
    });
  }, [notifications]);
}

/** Shows the number of trees that need the reader on the app's icon. */
function useBadge(trees: TreeCard[] | undefined) {
  const platform = usePlatform();
  const needsYou = trees?.filter((tree) => tree.group === "needs_you").length;
  useEffect(() => {
    if (needsYou !== undefined) platform.setBadge(needsYou);
  }, [platform, needsYou]);
}
