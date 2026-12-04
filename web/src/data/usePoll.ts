import { useCallback, useEffect, useEffectEvent, useState } from "react";

export interface Polled<T> {
  /** The newest value a load returned, kept while later loads fail. */
  data?: T;
  /** Why the newest load failed, until a load succeeds. */
  error?: unknown;
  /** Loads again at once, keeping the value until the load answers. */
  reload: () => void;
}

/** Calls `load` at once and then `intervalMs` after each call finishes, while
 * the page is visible. A hidden page makes no calls, and the page showing
 * again loads at once. A `key` of `null` loads nothing, and a new key starts
 * again from no value. */
export function usePoll<T>(
  key: string | null,
  load: () => Promise<T>,
  intervalMs: number,
): Polled<T> {
  const [state, setState] = useState<{
    key: string | null;
    data?: T;
    error?: unknown;
  }>({ key: null });
  const [generation, setGeneration] = useState(0);
  const reload = useCallback(() => setGeneration((old) => old + 1), []);
  const loadOnce = useEffectEvent(load);

  useEffect(() => {
    if (key === null) return;
    let stopped = false;
    let inFlight = false;
    let timer: ReturnType<typeof setTimeout> | undefined;

    async function tick() {
      timer = undefined;
      inFlight = true;
      try {
        const data = await loadOnce();
        if (!stopped) setState({ key, data });
      } catch (error) {
        if (!stopped) {
          setState((old) => ({
            key,
            data: old.key === key ? old.data : undefined,
            error,
          }));
        }
      }
      inFlight = false;
      if (!stopped && document.visibilityState !== "hidden") {
        timer = setTimeout(tick, intervalMs);
      }
    }

    function onVisibilityChange() {
      if (document.visibilityState === "hidden") {
        clearTimeout(timer);
        timer = undefined;
      } else if (timer === undefined && !inFlight) {
        void tick();
      }
    }

    document.addEventListener("visibilitychange", onVisibilityChange);
    if (document.visibilityState !== "hidden") void tick();
    return () => {
      stopped = true;
      clearTimeout(timer);
      document.removeEventListener("visibilitychange", onVisibilityChange);
    };
  }, [key, intervalMs, generation]);

  return state.key === key && key !== null
    ? { data: state.data, error: state.error, reload }
    : { reload };
}
