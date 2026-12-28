import type { PlatformStorage } from "../platform/platform";

/** The start box's choices, kept between visits. */
export interface StartChoices {
  persona?: string;
  mcp: string[];
}

// Each team keeps its own choices: its agents and servers differ from
// another team's.
const keyOf = (team: string) => `start.choices.${team}`;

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
    persona: typeof value.persona === "string" ? value.persona : undefined,
    mcp: Array.isArray(value.mcp)
      ? value.mcp.filter((name) => typeof name === "string")
      : [],
  };
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function saveChoices(
  storage: PlatformStorage,
  team: string,
  choices: StartChoices,
) {
  storage.set(keyOf(team), JSON.stringify(choices));
}
