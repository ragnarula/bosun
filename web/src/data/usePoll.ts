import {
  useCallback,
  useEffect,
  useEffectEvent,
  useRef,
  useState,
} from "react";

export interface Polled<T> {
  /** The newest value a load returned, kept while later loads fail. */
  data?: T;
  /** Why the newest load failed, until a load succeeds. */
  error?: unknown;
  /** Loads again at once, keeping the value until the load answers. */
  reload: () => void;
  /** Replaces the value with one another request read. Polling goes on, and
   * a load that was running when the value was set is dropped, with its
   * error, since it may have read before that request. A value set for a key
   * the hook no longer polls is dropped. */
  set: (data: T) => void;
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
  const sets = useRef(0);
  // A `set` kept from an earlier render may answer after the key changed.
  const currentKey = useRef(key);
  useEffect(() => {
    currentKey.current = key;
  }, [key]);
  const set = useCallback(
    (data: T) => {
      if (key !== currentKey.current) return;
      sets.current += 1;
      setState({ key, data });
    },
    [key],
  );
  const loadOnce = useEffectEvent(load);

  useEffect(() => {
    if (key === null) return;
    let stopped = false;
    let inFlight = false;
    let timer: ReturnType<typeof setTimeout> | undefined;

    async function tick() {
      timer = undefined;
      inFlight = true;
      const setsBefore = sets.current;
      try {
        const data = await loadOnce();
        if (!stopped && sets.current === setsBefore) setState({ key, data });
      } catch (error) {
        if (!stopped && sets.current === setsBefore) {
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
    ? { data: state.data, error: state.error, reload, set }
    : { reload, set };
}
