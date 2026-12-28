import type { Account } from "../account/account";
import type {
  ChangedFile,
  CloneView,
  ConversationPlaceView,
  Decision,
  Me,
  Member,
  NodeHealth,
  SessionChanges,
  TreeCard,
  TreeDecisions,
  UserTeam,
} from "../api/types";
import type { Platform } from "../platform/platform";

/** A platform that keeps nothing and calls `http://cp.test`. */
export const testPlatform: Platform = {
  apiBase: () => "http://cp.test",
  storage: { get: () => null, set: () => {}, remove: () => {} },
  notifications: () => ({
    state: async () => "unsupported",
    subscribe: async () => "unsupported",
    unsubscribe: async () => "unsupported",
  }),
  confirm: () => true,
  openUrl: () => {},
  setBadge: () => {},
};

const personalTeam: UserTeam = {
  id: "team-1",
  name: "Ada",
  personal: true,
  role: "admin",
};

/** A user in two teams, the first their personal team. */
export const testMe: Me = {
  user: { id: "user-1", email: "ada@example.com" },
  identities: [{ provider: "corp", email: "ada@example.com" }],
  teams: [
    personalTeam,
    { id: "team-2", name: "Platform", personal: false, role: "member" },
  ],
};

/** The signed-in account of a screen's test, in the personal team. */
export const testAccount: Account = {
  me: testMe,
  team: personalTeam,
  onUnauthenticated: () => {},
  signOut: async () => {},
};

/** The signed-in account of a member who is not an administrator. */
export const memberAccount: Account = {
  ...testAccount,
  team: { id: "team-2", name: "Platform", personal: false, role: "member" },
};

export function member(id: string, fields: Partial<Member> = {}): Member {
  return {
    id,
    name: id,
    cost: 0,
    unknown_cost_calls: 0,
    created_at_secs: 0,
    dir: "/work/repo",
    model: "test-model",
    node: "node-1",
    permission: "read_write",
    persona: "coder",
    session_state: "running",
    status: { caption: "", state: "working", word: "working" },
    ...fields,
  };
}

/** A machine that is up, idle and on the control plane's version. */
export function node(
  name: string,
  fields: Partial<NodeHealth> = {},
): NodeHealth {
  return {
    name,
    up: true,
    last_seen_at_secs: 0,
    version: "1.2.0",
    control_plane_version: "1.2.0",
    update_status: "up-to-date",
    sessions: 0,
    ...fields,
  };
}

/** A tree of `root` and `others`, grouped by the root's state. */
export function tree(
  root: Member,
  others: Member[] = [],
  fields: Partial<TreeCard> = {},
): TreeCard {
  return {
    cost: 0,
    group: root.status.state === "needs_you" ? "needs_you" : "working",
    members: [root, ...others],
    root,
    tasks: { done: 0, in_progress: 0, total: 0 },
    node_up: true,
    active_at_ms: 0,
    open_decisions: 0,
    ...fields,
  };
}

/** A platform that keeps values in memory, so a test can remount a component
 * and read back what it stored. */
export function memoryPlatform(): Platform {
  const values = new Map<string, string>();
  return {
    ...testPlatform,
    storage: {
      get: (key) => values.get(key) ?? null,
      set: (key, value) => void values.set(key, value),
      remove: (key) => void values.delete(key),
    },
  };
}

/** A tree with no decisions. */
export const noDecisions: TreeDecisions = {
  decisions: [],
  need_you: 0,
  settled: 0,
  made_alone: 0,
};

/** An open decision the lead made alone, with the moves the server gives
 * that state. */
export function decision(id: number, fields: Partial<Decision> = {}): Decision {
  return {
    id,
    root_id: "root",
    session_id: "root",
    title: `Decision ${id}`,
    why: `Reason ${id}`,
    options_considered: [],
    files: [],
    made: "alone",
    state: "open",
    created_at_ms: Date.now(),
    needs_reader: true,
    can_keep: true,
    can_change: true,
    ...fields,
  };
}

/** The moves the server gives a decision that is kept. */
export const keptMoves = {
  state: "kept",
  needs_reader: false,
  can_keep: false,
  can_change: true,
} as const;

/** A working copy on a branch with `files` changed and nothing committed. */
export function sessionChanges(files: ChangedFile[]): SessionChanges {
  return {
    branch: "work",
    main_ref: "origin/main",
    base: "no_commits",
    has_origin: true,
    added: files.reduce((sum, file) => sum + file.added, 0),
    removed: files.reduce((sum, file) => sum + file.removed, 0),
    files,
    commits: [],
    not_pushed: 0,
    uncommitted: files.length,
    can_push: true,
    read_at_ms: Date.now(),
  };
}

export function changedFile(
  path: string,
  added: number,
  removed: number,
): ChangedFile {
  return { path, op: "edited", added, removed, uncommitted: true };
}

/** A conversation that has set up no machine yet. */
export const emptyPlace: ConversationPlaceView = {
  machines: [],
  sandboxes_in_use: 0,
  sandbox_limit: 3,
};

/** Clone `id` of repository `name`, made by the root session. */
export function cloneOf(
  id: string,
  name: string,
  fields: Partial<CloneView> = {},
): CloneView {
  return {
    id,
    name,
    path: `/work/ws-1/${name}`,
    repo_url: `https://github.com/acme/${name}.git`,
    standards: [],
    made_by: { session_id: "root", persona: "coder", at_secs: 0 },
    ...fields,
  };
}

/** A conversation with one persistent machine and one workspace that holds
 * `clones`. */
export function placeWith(clones: CloneView[]): ConversationPlaceView {
  return {
    machines: [
      {
        name: "dock-02",
        kind: "persistent",
        state: "ready",
        workspaces: [
          {
            id: "ws-1",
            path: "/work/ws-1",
            note: "",
            made_by: { session_id: "root", at_secs: 0 },
            clones,
          },
        ],
      },
    ],
    sandboxes_in_use: 0,
    sandbox_limit: 3,
  };
}
