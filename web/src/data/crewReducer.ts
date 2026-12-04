import type { CrewFrame, CrewView, Item, Member } from "../api/types";

// The server's caps in `bosun_common::crew`: `MAX_CHAT_ENTRIES` and
// `MAX_FILES`. A crew held for a long time stays within them.
export const MAX_ITEMS = 5000;
export const MAX_FILES = 500;

/** A crew as the stream has sent it so far. */
export interface CrewState {
  /** Undefined until the first snapshot. */
  crew?: CrewView;
  /** Each member's live paragraph, by member id. */
  live: Record<string, string>;
  /** Whether the tree's root is gone and the stream has closed. */
  ended: boolean;
}

export const initialCrewState: CrewState = { live: {}, ended: false };

/** Applies one frame of the crew stream as `2026-11-12-client-api.md` states:
 * each frame replaces what it names, and `delta` adds to a live paragraph. */
export function crewReducer(state: CrewState, frame: CrewFrame): CrewState {
  if (frame.event === "snapshot") {
    return { crew: frame.data, live: {}, ended: false };
  }
  if (frame.event === "ended") return { ...state, ended: true };
  const crew = state.crew;
  if (crew === undefined) return state;

  switch (frame.event) {
    case "members":
      return {
        ...state,
        crew: { ...crew, members: frame.data },
        live: keepLive(state.live, crew.members, frame.data),
      };
    case "item":
      return {
        ...state,
        crew: { ...crew, items: placeItem(crew.items, frame.data) },
        live:
          frame.data.type === "text"
            ? without(state.live, frame.data.author)
            : state.live,
      };
    case "cost":
      return { ...state, crew: { ...crew, cost: frame.data } };
    case "tasks":
      return { ...state, crew: { ...crew, tasks: frame.data } };
    case "file":
      return {
        ...state,
        crew: {
          ...crew,
          files: [
            frame.data,
            ...crew.files.filter((file) => file.path !== frame.data.path),
          ].slice(0, MAX_FILES),
        },
      };
    case "now":
      return { ...state, crew: { ...crew, now: frame.data } };
    case "question":
      return { ...state, crew: { ...crew, question: frame.data } };
    case "decisions":
      return { ...state, crew: { ...crew, decisions: frame.data } };
    case "delta": {
      const { member, text } = frame.data;
      return {
        ...state,
        live: { ...state.live, [member]: (state.live[member] ?? "") + text },
      };
    }
  }
}

function placeItem(items: Item[], item: Item): Item[] {
  // An update is most often to a recent item, so search from the end.
  for (let index = items.length - 1; index >= 0; index--) {
    if (items[index]?.id === item.id) {
      const replaced = [...items];
      replaced[index] = item;
      return replaced;
    }
  }
  const added = [...items, item];
  return added.length > MAX_ITEMS
    ? added.slice(added.length - MAX_ITEMS)
    : added;
}

// A delta can arrive before the members frame that shows its member working,
// so only a member that was working and stopped, or is gone, loses its
// paragraph.
function keepLive(
  live: Record<string, string>,
  before: Member[],
  after: Member[],
): Record<string, string> {
  const working = (members: Member[], id: string) =>
    members.some((m) => m.id === id && m.status.state === "working");
  const kept = Object.entries(live).filter(
    ([id]) =>
      after.some((m) => m.id === id) &&
      (working(after, id) || !working(before, id)),
  );
  return kept.length === Object.keys(live).length
    ? live
    : Object.fromEntries(kept);
}

function without(
  live: Record<string, string>,
  id: string,
): Record<string, string> {
  if (!(id in live)) return live;
  return Object.fromEntries(Object.entries(live).filter(([key]) => key !== id));
}
