import type { EventFrame, HistoryPage, SessionEventsFrame } from "../api/types";

/** The most events a Log holds, so a long-lived session's Log stays bounded. */
export const MAX_LOG_EVENTS = 5000;

export interface LogState {
  /** Oldest first. */
  events: EventFrame[];
  /** Whether the session has events older than the first one held. */
  more: boolean;
  /** The text the session's loop is writing now. */
  live: string;
  /** How many `history` frames have started the Log again. A page read for
   * an earlier one would not join the events held now. */
  generation: number;
}

export const initialLogState: LogState = {
  events: [],
  more: false,
  live: "",
  generation: 0,
};

export type LogAction =
  SessionEventsFrame | { event: "page"; data: HistoryPage; generation: number };

/** Applies one frame of a session's `/events` stream, or one page read back
 * from `/events/history`. A connection that replays the tail starts with a
 * `history` frame, which starts the Log again. */
export function logReducer(state: LogState, action: LogAction): LogState {
  switch (action.event) {
    case "history":
      return {
        events: [],
        more: action.data.more,
        live: "",
        generation: state.generation + 1,
      };
    case "event": {
      const last = state.events.at(-1);
      if (last && action.data.seq <= last.seq) return state;
      const events = [...state.events, action.data];
      const over = events.length - MAX_LOG_EVENTS;
      return {
        ...state,
        events: over > 0 ? events.slice(over) : events,
        more: state.more || over > 0,
        live: action.data.event.kind === "message" ? "" : state.live,
      };
    }
    case "delta":
      return { ...state, live: state.live + action.data.text };
    case "page": {
      if (action.generation !== state.generation) return state;
      const first = state.events[0]?.seq ?? Infinity;
      const older = action.data.events.filter((each) => each.seq < first);
      const room = MAX_LOG_EVENTS - state.events.length;
      const kept = older.slice(Math.max(0, older.length - room));
      return {
        ...state,
        events: [...kept, ...state.events],
        more: action.data.more || kept.length < older.length,
      };
    }
  }
}

/** Whether the Log can read an earlier page: the session has older events and
 * the Log has room for them. */
export function canLoadEarlier(state: LogState): boolean {
  return state.more && state.events.length < MAX_LOG_EVENTS;
}
