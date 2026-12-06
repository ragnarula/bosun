import { useEffect, useRef, type RefObject } from "react";

/** Focuses the first control inside `ref` once it is drawn, so a form that
 * opens under a row comes into view with the focus in it. */
export function useFocusFirstControl(ref: RefObject<HTMLElement | null>) {
  useEffect(() => {
    ref.current
      ?.querySelector<HTMLElement>("input, button, select, textarea")
      ?.focus();
  }, [ref]);
}

/** Once the form named `open` closes, and no action is running, focuses
 * what `target` gives for that name: the control that opened the form. A
 * control is disabled while an action runs and cannot take the focus. */
export function useFocusOnClose(
  open: string | undefined,
  busy: boolean,
  target: (name: string) => HTMLElement | null | undefined,
) {
  const previous = useRef(open);
  const closed = useRef<string>(undefined);
  useEffect(() => {
    if (previous.current !== undefined && open === undefined) {
      closed.current = previous.current;
    }
    previous.current = open;
    if (closed.current !== undefined && !busy) {
      target(closed.current)?.focus();
      closed.current = undefined;
    }
  });
}
