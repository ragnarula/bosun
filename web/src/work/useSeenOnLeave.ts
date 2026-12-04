import { useEffect, useRef } from "react";
import { useApi } from "../platform/context";

/** Records when the reader last saw the Work list. The reader has seen it up
 * to the moment they leave it: another route opens, or the page is hidden
 * while Work shows. The control plane stores that moment, by its own clock,
 * as `seen_at_ms`, so the next Since you left card counts what happened
 * after it. `onWork` says whether the Work list shows now. */
export function useSeenOnLeave(onWork: boolean) {
  const api = useApi();
  const wasOnWork = useRef(onWork);

  useEffect(() => {
    const markSeen = () => {
      api.put("/reader").catch((error: unknown) => {
        console.warn("the time Work was seen could not be stored", error);
      });
    };
    if (wasOnWork.current && !onWork) markSeen();
    wasOnWork.current = onWork;
    if (!onWork) return;
    const onVisibilityChange = () => {
      if (document.visibilityState === "hidden") markSeen();
    };
    document.addEventListener("visibilitychange", onVisibilityChange);
    return () =>
      document.removeEventListener("visibilitychange", onVisibilityChange);
  }, [api, onWork]);
}
