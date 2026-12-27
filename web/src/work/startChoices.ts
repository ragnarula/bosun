import type { NodeHealth, SessionSource } from "../api/types";
import type { PlatformStorage } from "../platform/platform";

/** What a new session works on: a clone of a repository, or a folder that
 * already exists on one machine. */
export type Source =
  | { kind: "repo"; url: string; ref?: string }
  | { kind: "folder"; node: string; path: string };

/** Where a new session runs: the machine the control plane finds least busy,
 * one named machine, or a sandbox its agent provisions when it needs one. */
export type Machine =
  { kind: "any" } | { kind: "node"; name: string } | { kind: "sandbox" };

/** Whether `node` can run a session someone starts: a sandbox runs only the
 * session that made it, and a node that only provisions runs none. */
export function runsSessions(node: NodeHealth): boolean {
  return !node.sandbox_id && node.provisioner?.only !== true;
}

/** The start box's choices, kept between visits. */
export interface StartChoices {
  machine?: Machine;
  persona?: string;
  mcp: string[];
  source?: Source;
  /** The sources sessions started from, newest first. */
  recent: Source[];
}

// Each team keeps its own choices: its machines, servers and repositories
// differ from another team's.
const keyOf = (team: string) => `start.choices.${team}`;
const RECENT_LIMIT = 5;

/** `team`'s stored choices. A part that is not the shape this build writes,
 * such as one another build wrote, is dropped. */
export function loadChoices(
  storage: PlatformStorage,
  team: string,
): StartChoices {
  let stored: unknown;
  try {
    stored = JSON.parse(storage.get(keyOf(team)) ?? "{}");
  } catch {
    stored = undefined;
  }
  const value = isRecord(stored) ? stored : {};
  return {
    machine: isMachine(value.machine) ? value.machine : undefined,
    persona: stringOrNothing(value.persona),
    mcp: Array.isArray(value.mcp)
      ? value.mcp.filter((name) => typeof name === "string")
      : [],
    source: isSource(value.source) ? value.source : undefined,
    recent: Array.isArray(value.recent)
      ? value.recent.filter(isSource).slice(0, RECENT_LIMIT)
      : [],
  };
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function stringOrNothing(value: unknown): string | undefined {
  return typeof value === "string" ? value : undefined;
}

function isMachine(value: unknown): value is Machine {
  if (!isRecord(value)) return false;
  return (
    value.kind === "any" ||
    value.kind === "sandbox" ||
    (value.kind === "node" && typeof value.name === "string")
  );
}

function isSource(value: unknown): value is Source {
  if (!isRecord(value)) return false;
  if (value.kind === "repo") {
    return (
      typeof value.url === "string" &&
      value.url !== "" &&
      (value.ref === undefined || typeof value.ref === "string")
    );
  }
  return (
    value.kind === "folder" &&
    typeof value.node === "string" &&
    typeof value.path === "string" &&
    value.path !== ""
  );
}

export function saveChoices(
  storage: PlatformStorage,
  team: string,
  choices: StartChoices,
) {
  storage.set(keyOf(team), JSON.stringify(choices));
}

/** `recent` with `source` first, once. */
export function withRecent(recent: Source[], source: Source): Source[] {
  return [source, ...recent.filter((old) => !sameSource(old, source))].slice(
    0,
    RECENT_LIMIT,
  );
}

function sameSource(a: Source, b: Source): boolean {
  return JSON.stringify(a) === JSON.stringify(b);
}

export function toSessionSource(source: Source): SessionSource {
  if (source.kind === "folder") return { dir: { path: source.path } };
  return {
    clone: source.ref
      ? { repo_url: source.url, ref: source.ref }
      : { repo_url: source.url },
  };
}

/** A short name: the repository's or the folder's last path part. */
export function sourceName(source: Source): string {
  const text = source.kind === "repo" ? source.url : source.path;
  const last = text.replace(/\/+$/, "").split("/").pop() ?? text;
  return last.replace(/\.git$/, "") || text;
}

/** The full words, for a list of recent sources. */
export function sourceText(source: Source): string {
  if (source.kind === "folder") return `${source.node}: ${source.path}`;
  return source.ref ? `${source.url} @ ${source.ref}` : source.url;
}
