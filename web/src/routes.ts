// The control plane serves the page for each path in `route-roots.json` and
// keeps the OAuth callback out of them, so every route starts with one.
import roots from "./route-roots.json";

export type SessionView = "chat" | "decisions" | "edits";

// Work and Setup sit below the team, so a link opens the same team.
const TEAM = `${roots.team}/:team`;
const SESSION = `${TEAM}${roots.work}/s/:id`;

/** The route patterns `App` matches. */
export const patterns = {
  team: TEAM,
  work: `${TEAM}${roots.work}`,
  setup: `${TEAM}${roots.setup}`,
  session: SESSION,
  decisions: `${SESSION}/decisions`,
  edits: `${SESSION}/edits`,
  /** The session screen and every view below it. */
  anySessionView: `${SESSION}/*`,
  signin: roots.signin,
  invite: `${roots.invite}/:code`,
  /** Paths from before teams, which open the same screen in the user's
   * first team. */
  workWithoutTeam: `${roots.work}/*`,
  setupWithoutTeam: roots.setup,
};

/** The paths outside a team, for links. */
export const paths = {
  signin: roots.signin,
  invite: (code: string) => `${roots.invite}/${encodeURIComponent(code)}`,
};

/** The paths of a team's screens, for links. */
export function teamPaths(team: string) {
  const base = `${roots.team}/${encodeURIComponent(team)}`;
  return {
    work: `${base}${roots.work}`,
    setup: `${base}${roots.setup}`,
    session: (id: string, view: SessionView = "chat") => {
      const session = `${base}${roots.work}/s/${encodeURIComponent(id)}`;
      return view === "chat" ? session : `${session}/${view}`;
    },
    /** `path`, a path from before teams such as `/work/s/a`, in this team. */
    of: (path: string) => `${base}${path}`,
  };
}

export type TeamPaths = ReturnType<typeof teamPaths>;
