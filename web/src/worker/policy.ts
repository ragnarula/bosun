// The service worker's rules, apart from its events so tests can run them.
import roots from "../route-roots.json";

/** What one notification shows, as `push.rs` sends it. */
export interface Notice {
  title: string;
  body: string;
  /** The tree's root id: a newer notice of a tree replaces its last one. */
  tag: string;
  /** The path that opens the tree. */
  url: string;
}

// The same paths as `uses_path` in `crates/bosun-control/src/ui.rs`. Any
// other path, such as the API, a stream or the MCP OAuth callback, behaves
// as if no worker existed.
// The API, `/api/v1/me` and the sign-in routes `/api/v1/auth/*` included, is
// never answered from a kept copy.
const BUILT_FILES = ["/assets/", "/icons/"];
const ROUTES = Object.values(roots);
// The page sends a path with no team to the user's first team.
const HOME = "/";

/** Whether the worker answers a request: a read of the front end's page, a
 * file of its build, or a client-side route, on its own origin. `shell` is
 * the paths the worker keeps at install. */
export function answers(
  method: string,
  url: URL,
  origin: string,
  shell: readonly string[],
): boolean {
  if (method !== "GET" || url.origin !== origin) return false;
  const path = url.pathname;
  return (
    path === "/" ||
    shell.includes(path) ||
    BUILT_FILES.some((prefix) => path.startsWith(prefix)) ||
    ROUTES.some((route) => path === route || path.startsWith(`${route}/`))
  );
}

/** Whether the kept copy replaces the network's answer: only when the
 * request failed or ran late (`null`), or the server failed. Every other
 * answer, a redirect or a `404` included, is the control plane's to give. */
export function keptCopyAnswers(answer: { status: number } | null): boolean {
  return answer === null || answer.status >= 500;
}

/** `url` as a path on `origin`, or the home page when it names another
 * origin. */
export function openPath(url: string, origin: string): string {
  let resolved: URL;
  try {
    resolved = new URL(url, origin);
  } catch {
    return HOME;
  }
  if (resolved.origin !== origin) return HOME;
  return resolved.pathname + resolved.search + resolved.hash;
}

/** The notice in a push message. A message that is not the control plane's
 * JSON still shows, as Bosun. */
export function noticeOf(text: string | undefined, origin: string): Notice {
  const fallback: Notice = {
    title: "Bosun",
    body: text ?? "",
    tag: "bosun",
    url: HOME,
  };
  let read: unknown;
  try {
    read = JSON.parse(text ?? "");
  } catch {
    return fallback;
  }
  if (typeof read !== "object" || read === null) return fallback;
  const { title, body, tag, url } = read as Record<string, unknown>;
  const field = (value: unknown, otherwise: string) =>
    typeof value === "string" ? value : otherwise;
  return {
    title: field(title, fallback.title),
    body: field(body, ""),
    tag: field(tag, fallback.tag),
    url: openPath(field(url, HOME), origin),
  };
}
