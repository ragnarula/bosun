import { useCallback, useEffect, useRef, useState } from "react";

// How near the end of the page counts as at the end, in pixels.
const NEAR_END_PX = 48;

export interface FollowEnd {
  /** Attach to the element whose growth should keep the page at its end:
   * the content and anything drawn below it. */
  contentRef: (element: HTMLElement | null) => void;
  /** Whether the page stays at its end while the content grows. */
  following: boolean;
  /** Scrolls the page to its end and follows again. */
  jumpToEnd: () => void;
  /** Call when the reader acts on the content, such as opening a fold: the
   * growth that follows is theirs, so it does not move the page. Following
   * stops if that growth leaves the end out of view, and the next scroll
   * decides again. */
  pause: () => void;
}

/** Keeps the page scrolled to its end while the reader is there: it opens at
 * the end, and any growth of the content, such as text that streams in, keeps
 * the end in view. Once the reader scrolls up, the page stays where they put
 * it until they come back near the end or jump to it. */
export function useFollowEnd(): FollowEnd {
  const [content, setContent] = useState<HTMLElement | null>(null);
  const [following, setFollowing] = useState(true);
  // The resize callback reads these, so it does not need to be made again.
  const followingRef = useRef(true);
  const pausedRef = useRef(false);

  const follow = useCallback((value: boolean) => {
    followingRef.current = value;
    setFollowing(value);
  }, []);

  useEffect(() => {
    if (content === null) return;
    let lastY = window.scrollY;
    // The page scrolls itself only downwards, so a scroll up is the reader's.
    // A page that shrinks moves up too, but it stays at its end.
    const onScroll = () => {
      const y = window.scrollY;
      const fromEnd = distanceFromEnd();
      pausedRef.current = false;
      if (y < lastY && fromEnd > 1) follow(false);
      else if (fromEnd <= NEAR_END_PX) follow(true);
      lastY = y;
    };
    const observer = new ResizeObserver(() => {
      if (!followingRef.current) return;
      if (!pausedRef.current) scrollToEnd("instant");
      else if (distanceFromEnd() > NEAR_END_PX) follow(false);
    });
    observer.observe(content);
    window.addEventListener("scroll", onScroll, { passive: true });
    if (followingRef.current) scrollToEnd("instant");
    return () => {
      observer.disconnect();
      window.removeEventListener("scroll", onScroll);
    };
  }, [content, follow]);

  const jumpToEnd = useCallback(() => {
    pausedRef.current = false;
    follow(true);
    scrollToEnd(reducedMotion() ? "instant" : "smooth");
  }, [follow]);

  const pause = useCallback(() => {
    pausedRef.current = true;
  }, []);

  return { contentRef: setContent, following, jumpToEnd, pause };
}

function distanceFromEnd(): number {
  return (
    document.documentElement.scrollHeight - window.innerHeight - window.scrollY
  );
}

function scrollToEnd(behavior: ScrollBehavior) {
  window.scrollTo({ top: document.documentElement.scrollHeight, behavior });
}

function reducedMotion(): boolean {
  return window.matchMedia("(prefers-reduced-motion: reduce)").matches;
}
