import { useEffect, useReducer, useState } from "react";
import { openStream, type FrameHandlers } from "../api/stream";
import type { HistoryPage, SessionEventsFrame } from "../api/types";
import { useApi, usePlatform } from "../platform/context";
import { describeEvent } from "./describeEvent";
import { FollowEnd } from "./FollowEnd";
import styles from "./LogView.module.css";
import {
  canLoadEarlier,
  initialLogState,
  logReducer,
  type LogAction,
} from "./logReducer";

// The newest messages a Log opens with; earlier ones load on request.
const TAIL_MESSAGES = 50;

/** Every event of one session, newest last. It holds its own connection to
 * the session's `/events` only while it is shown. */
export function LogView({ sessionId }: { sessionId: string }) {
  const platform = usePlatform();
  const api = useApi();
  const [state, dispatch] = useReducer(logReducer, initialLogState);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string>();
  const id = encodeURIComponent(sessionId);

  useEffect(() => {
    const send = (action: LogAction) => dispatch(action);
    // A reconnect resumes after the newest event held, so the events read
    // back stay in place.
    let lastSeq: number | undefined;
    const handlers: FrameHandlers<SessionEventsFrame> = {
      history: (data) => send({ event: "history", data }),
      event: (data) => {
        lastSeq = data.seq;
        send({ event: "event", data });
      },
      delta: (data) => send({ event: "delta", data }),
    };
    const url = `${platform.apiBase().replace(/\/+$/, "")}/api/v1/sessions/${id}/events`;
    const stream = openStream<SessionEventsFrame>(
      () =>
        lastSeq === undefined
          ? `${url}?tail=${TAIL_MESSAGES}`
          : `${url}?after=${lastSeq}`,
      handlers,
    );
    return () => stream.close();
  }, [platform, id]);

  async function loadEarlier() {
    const before = state.events[0]?.seq;
    const generation = state.generation;
    if (before === undefined) return;
    setLoading(true);
    setError(undefined);
    try {
      const page = await api.get<HistoryPage>(
        `/sessions/${id}/events/history?before=${before}`,
      );
      dispatch({ event: "page", data: page, generation });
    } catch (failure) {
      setError(failure instanceof Error ? failure.message : String(failure));
    } finally {
      setLoading(false);
    }
  }

  return (
    <section aria-label="Log" className={styles.log}>
      <FollowEnd>
        {canLoadEarlier(state) && (
          <button
            type="button"
            className={styles.earlier}
            disabled={loading}
            onClick={() => void loadEarlier()}
          >
            {loading ? "Loading…" : "Load earlier events"}
          </button>
        )}
        {error && <p role="alert">{error}</p>}
        <ol className={styles.lines}>
          {state.events.map(({ seq, event }) => {
            const { label, text } = describeEvent(event);
            return (
              <li key={seq} className={styles.line}>
                <span className={styles.time}>
                  {clock("at_ms" in event ? event.at_ms : undefined)}
                </span>
                <span className={styles.label}>{label}</span>
                <span className={styles.text}>{text}</span>
              </li>
            );
          })}
          {state.live && (
            <li className={styles.line}>
              <span className={styles.time} />
              <span className={styles.label}>writing</span>
              <span className={styles.text}>{state.live}</span>
            </li>
          )}
        </ol>
        {state.events.length === 0 && !state.live && (
          <p className={styles.empty}>No events yet.</p>
        )}
      </FollowEnd>
    </section>
  );
}

function clock(atMs: number | null | undefined): string {
  if (atMs == null) return "";
  return new Date(atMs).toLocaleTimeString([], {
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
    hourCycle: "h23",
  });
}
