import {
  useRef,
  type MouseEvent,
  type ReactNode,
  type SyntheticEvent,
} from "react";
import styles from "./FollowEnd.module.css";
import { useFollowEnd } from "./useFollowEnd";

/** A transcript that opens at its end and keeps its end in view while the
 * reader is there, with a button back to the end once they scroll up. The
 * `dock`, such as the composer, stays at the bottom of the screen below the
 * button and can jump to the end itself. */
export function FollowEnd({
  children,
  dock,
}: {
  children: ReactNode;
  dock?: (jumpToEnd: () => void) => ReactNode;
}) {
  const { contentRef, following, jumpToEnd, pause } = useFollowEnd();
  const dockRef = useRef<HTMLDivElement>(null);

  // Only an action on a control can open content; a tap on text, such as one
  // that closes a phone's keyboard, keeps the page following.
  function pauseOnControl(event: SyntheticEvent) {
    if ((event.target as Element).closest(CONTROLS)) pause();
  }

  function jump(event: MouseEvent) {
    jumpToEnd();
    // The button goes away, so a keyboard reader's focus goes on to the
    // message box, or else to the transcript. A pointer or touch moves no
    // focus, so a phone does not open its keyboard.
    if (event.detail === 0) {
      const target =
        dockRef.current?.querySelector("textarea") ??
        dockRef.current?.parentElement;
      target?.focus({ preventScroll: true });
    }
  }

  return (
    <div ref={contentRef} className={styles.follow} tabIndex={-1}>
      {/* Growth that follows the reader's own action on the content, such as
          opening a fold, is theirs and does not move the page. */}
      <div
        className={styles.content}
        onPointerDown={pauseOnControl}
        onKeyDown={pauseOnControl}
      >
        {children}
      </div>
      <div ref={dockRef} className={styles.dock}>
        {!following && (
          <button type="button" className={styles.jump} onClick={jump}>
            Jump to latest
          </button>
        )}
        {dock?.(jumpToEnd)}
      </div>
    </div>
  );
}

const CONTROLS = "button, summary, a, input, textarea, select, [role=button]";
