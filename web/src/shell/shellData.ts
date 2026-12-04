import { useOutletContext } from "react-router";
import type { NodeHealth, TreeCard } from "../api/types";
import type { CrewStream } from "../data/useCrew";

/** What `AppShell` polls and streams, shared with the screen it shows so the
 * screen does not open the same routes again. `undefined` means not loaded
 * yet. */
export interface ShellData {
  trees: TreeCard[] | undefined;
  nodes: NodeHealth[] | undefined;
  /** The crew of the open session's tree, from its stream. */
  openCrew: OpenCrew;
}

/** The tree whose crew stream is open, and what it has sent. */
export interface OpenCrew {
  /** The id the stream was opened with: the tree's root once the trees
   * are loaded, else the open session. `null` when no session is open. */
  streamId: string | null;
  state: CrewStream;
}

export function useShellData(): ShellData {
  return useOutletContext<ShellData>();
}
