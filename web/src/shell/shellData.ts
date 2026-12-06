import { useOutletContext } from "react-router";
import type { NodeHealth, SessionChanges, TreeCard } from "../api/types";
import type { CrewStream } from "../data/useCrew";
import type { Polled } from "../data/usePoll";

/** What `AppShell` polls and streams, shared with the screen it shows so the
 * screen does not open the same routes again. `undefined` means not loaded
 * yet. */
export interface ShellData {
  trees: TreeCard[] | undefined;
  nodes: NodeHealth[] | undefined;
  /** The crew of the open session's tree, from its stream, and its root's
   * changes. */
  openCrew: OpenCrew;
  /** Whether the sidebar shows, which then holds the account menu. */
  laptop: boolean;
}

/** What the open session's tree has sent on its crew stream. */
export interface OpenCrew {
  state: CrewStream;
  /** The working copy's changes of the crew's root, read once per interval
   * for the header, the sidebar and Edits, because each read runs git on the
   * node. Nothing is read until the crew names its root. */
  changes: Polled<SessionChanges>;
}

export function useShellData(): ShellData {
  return useOutletContext<ShellData>();
}
