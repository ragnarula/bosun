// The control plane serves the page for each path in `route-roots.json` and
// keeps the OAuth callback out of them, so every route starts with one.
import roots from "./route-roots.json";

export type SessionView = "chat" | "decisions" | "edits";

const SESSION = `${roots.work}/s/:id`;

/** The route patterns `App` matches. */
export const patterns = {
  work: roots.work,
  setup: roots.setup,
  session: SESSION,
  decisions: `${SESSION}/decisions`,
  edits: `${SESSION}/edits`,
  /** The session screen and every view below it. */
  anySessionView: `${SESSION}/*`,
};

/** The paths of the screens, for links. */
export const paths = {
  work: roots.work,
  setup: roots.setup,
  session: (id: string, view: SessionView = "chat") => {
    const base = `${roots.work}/s/${encodeURIComponent(id)}`;
    return view === "chat" ? base : `${base}/${view}`;
  },
};
