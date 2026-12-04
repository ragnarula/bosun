import { useEffect, useState } from "react";
import { ApiError, createApiClient } from "../api/client";
import { openStream, type FrameHandlers } from "../api/stream";
import type { CrewFrame, CrewView } from "../api/types";
import { usePlatform } from "../platform/context";
import { crewReducer, initialCrewState, type CrewState } from "./crewReducer";

const FRAME_TYPES: CrewFrame["event"][] = [
  "snapshot",
  "members",
  "cost",
  "item",
  "tasks",
  "file",
  "now",
  "question",
  "delta",
  "ended",
];

/** A crew stream's state, and whether the session it was opened for does not
 * exist. */
export interface CrewStream extends CrewState {
  missing: boolean;
}

const initialStream: CrewStream = { ...initialCrewState, missing: false };

/** The crew of the tree that session `sessionId` belongs to, kept current by
 * its stream. A `sessionId` of `null` opens nothing. A new id keeps the crew
 * when it names a member of it, as when the shell moves from an open child to
 * its root, and otherwise starts again from no crew. */
export function useCrew(sessionId: string | null): CrewStream {
  const platform = usePlatform();
  const [held, setHeld] = useState<{ key: string | null; state: CrewStream }>({
    key: null,
    state: initialStream,
  });

  useEffect(() => {
    if (sessionId === null) return;
    const update = (change: (old: CrewStream) => CrewStream) =>
      setHeld((old) => ({
        key: sessionId,
        state: change(heldFor(old, sessionId)),
      }));
    const apply = (frame: CrewFrame) =>
      update((old) => ({ ...crewReducer(old, frame), missing: false }));
    const base = platform.apiBase();
    const id = encodeURIComponent(sessionId);
    let snapshotSeen = false;
    let checked = false;
    const handlers = Object.fromEntries(
      FRAME_TYPES.map((event) => [
        event,
        (data: unknown) => {
          if (event === "snapshot") snapshotSeen = true;
          apply({ event, data } as CrewFrame);
          // The server closes the stream after `ended`, and a reconnect
          // would only fetch an error.
          if (event === "ended") stream.close();
        },
      ]),
    ) as FrameHandlers<CrewFrame>;
    // An EventSource error carries no status, so one read of the crew tells
    // a session that does not exist from a connection that dropped.
    const onError = () => {
      if (snapshotSeen || checked) return;
      checked = true;
      createApiClient(base)
        .get<CrewView>(`/sessions/${id}/crew`)
        .catch((error: unknown) => {
          if (error instanceof ApiError && error.code === "session_not_found") {
            stream.close();
            update((old) => ({ ...old, missing: true }));
          }
        });
    };
    const stream = openStream<CrewFrame>(
      `${base.replace(/\/+$/, "")}/api/v1/sessions/${id}/crew/stream`,
      handlers,
      { onError },
    );
    return () => stream.close();
  }, [platform, sessionId]);

  return sessionId === null ? initialStream : heldFor(held, sessionId);
}

/** The held state when it belongs to `sessionId`'s tree, else no crew. A
 * later snapshot for the new id replaces it either way. */
function heldFor(
  held: { key: string | null; state: CrewStream },
  sessionId: string,
): CrewStream {
  if (held.key === sessionId) return held.state;
  const members = held.state.crew?.members ?? [];
  return members.some((each) => each.id === sessionId)
    ? held.state
    : initialStream;
}
