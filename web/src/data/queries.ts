import { useState } from "react";
import type {
  ApiTokenSummary,
  BranchPullRequest,
  ConnectionInfo,
  ConversationPlaceView,
  McpServer,
  NodeHealth,
  PersonaSummary,
  SecretInfo,
  SessionChanges,
  SinceYouLeft,
  SkillRepo,
  TeamModelSlot,
  TemplateSummary,
  TreeCard,
} from "../api/types";
import { useApi } from "../platform/context";
import { useDebounced } from "./useDebounced";
import { usePoll } from "./usePoll";

const TREES_INTERVAL_MS = 5_000;
const NODES_INTERVAL_MS = 15_000;
const SETUP_INTERVAL_MS = 60_000;
const SINCE_INTERVAL_MS = 30_000;
// The control plane answers the changes from its last read until an agent
// changes the working copy, and each read of the pull request costs up to
// four GitHub requests.
const CHANGES_INTERVAL_MS = 15_000;
const PULL_REQUEST_INTERVAL_MS = 60_000;
// The agents set up machines, workspaces and clones as they work, and a
// sandbox takes from seconds to minutes to provision.
const PLACE_INTERVAL_MS = 10_000;
const SEARCH_DELAY_MS = 250;

export function useTrees() {
  const api = useApi();
  return usePoll(
    "trees",
    () => api.get<TreeCard[]>("/trees"),
    TREES_INTERVAL_MS,
  );
}

/** The trees the control plane finds for `query`, asked once the reader stops
 * typing. A blank query gives `all`. While a new query loads, the previous
 * result stays. `undefined` means nothing has loaded yet. */
export function useTreeSearch(
  query: string,
  all: TreeCard[] | undefined,
): TreeCard[] | undefined {
  const api = useApi();
  const settled = useDebounced(query.trim(), SEARCH_DELAY_MS);
  const searched = usePoll(
    settled === "" ? null : `trees?q=${settled}`,
    () => api.get<TreeCard[]>(`/trees?q=${encodeURIComponent(settled)}`),
    TREES_INTERVAL_MS,
  );
  const current = settled === "" ? all : searched.data;
  const [previous, setPrevious] = useState(current);
  if (current !== undefined && current !== previous) setPrevious(current);
  return current ?? previous;
}

export function useSinceYouLeft() {
  const api = useApi();
  return usePoll(
    "reader-since",
    () => api.get<SinceYouLeft>("/reader/since"),
    SINCE_INTERVAL_MS,
  );
}

export function useNodes() {
  const api = useApi();
  return usePoll(
    "nodes",
    () => api.get<NodeHealth[]>("/nodes"),
    NODES_INTERVAL_MS,
  );
}

export function usePersonas() {
  const api = useApi();
  return usePoll(
    "personas",
    () => api.get<PersonaSummary[]>("/personas"),
    SETUP_INTERVAL_MS,
  );
}

export function useSkillRepos() {
  const api = useApi();
  return usePoll(
    "skill-repos",
    () => api.get<SkillRepo[]>("/skills/repos"),
    SETUP_INTERVAL_MS,
  );
}

export function useMcpServers() {
  const api = useApi();
  return usePoll(
    "mcp-servers",
    () => api.get<McpServer[]>("/mcp/servers"),
    SETUP_INTERVAL_MS,
  );
}

export function useSecrets() {
  const api = useApi();
  return usePoll(
    "secrets",
    () => api.get<SecretInfo[]>("/secrets"),
    SETUP_INTERVAL_MS,
  );
}

/** The API tokens the reader can see: their own, or every token of the
 * team for an admin. */
export function useApiTokens() {
  const api = useApi();
  return usePoll(
    "api-tokens",
    () => api.get<ApiTokenSummary[]>("/api-tokens"),
    SETUP_INTERVAL_MS,
  );
}

export function useTeamModels() {
  const api = useApi();
  return usePoll(
    "models",
    () => api.get<TeamModelSlot[]>("/models"),
    SETUP_INTERVAL_MS,
  );
}

/** The newest version of each of the team's sandbox templates, with the
 * provisioners' checks of it. */
export function useTemplates() {
  const api = useApi();
  return usePoll(
    "templates",
    () => api.get<TemplateSummary[]>("/templates"),
    SETUP_INTERVAL_MS,
  );
}

export function useConnections() {
  const api = useApi();
  return usePoll(
    "connections",
    () => api.get<ConnectionInfo[]>("/connections"),
    SETUP_INTERVAL_MS,
  );
}

/** The query that names clone `clone` of a conversation, or none. */
export function cloneQuery(clone: string | undefined): string {
  return clone === undefined ? "" : `?clone=${encodeURIComponent(clone)}`;
}

/** Session `id`'s changes in clone `clone` of its conversation, from the
 * control plane's last read of it. Without a clone the conversation's only
 * clone is read. An `id` of `null` loads nothing. */
export function useChanges(id: string | null, clone?: string) {
  const api = useApi();
  return usePoll(
    id === null ? null : `changes:${id}:${clone ?? ""}`,
    () =>
      api.get<SessionChanges>(
        `/sessions/${encodeURIComponent(id ?? "")}/changes${cloneQuery(clone)}`,
      ),
    CHANGES_INTERVAL_MS,
  );
}

/** The pull request of the branch of clone `clone` of session `id`'s
 * conversation, or why it cannot be read. */
export function usePullRequest(id: string, clone?: string) {
  const api = useApi();
  return usePoll(
    `pull-request:${id}:${clone ?? ""}`,
    () =>
      api.get<BranchPullRequest>(
        `/sessions/${encodeURIComponent(id)}/pull-request${cloneQuery(clone)}`,
      ),
    PULL_REQUEST_INTERVAL_MS,
  );
}

/** The machines, workspaces and clones of session `id`'s conversation. An
 * `id` of `null` loads nothing. */
export function usePlace(id: string | null) {
  const api = useApi();
  return usePoll(
    id === null ? null : `place:${id}`,
    () =>
      api.get<ConversationPlaceView>(
        `/sessions/${encodeURIComponent(id ?? "")}/place`,
      ),
    PLACE_INTERVAL_MS,
  );
}
