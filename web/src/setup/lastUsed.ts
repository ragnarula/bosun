import { duration } from "../data/duration";

export const MINUTE_MS = 60_000;

/** When something stored was last used, from `lastUsedAtSecs`, at `nowMs`. */
export function lastUsedText(
  nowMs: number,
  lastUsedAtSecs: number | null | undefined,
): string {
  if (lastUsedAtSecs == null) return "not used yet";
  const minutes = Math.max(
    0,
    Math.floor((nowMs - lastUsedAtSecs * 1000) / MINUTE_MS),
  );
  return `last used ${duration(minutes)} ago`;
}
