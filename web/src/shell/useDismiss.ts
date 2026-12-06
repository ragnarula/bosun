import { useEffect, useEffectEvent, type RefObject } from "react";

/** While `open`, calls `close` on Escape and on a press outside every
 * element of `inside`, such as a menu and the button that opens it. */
export function useDismiss(
  open: boolean,
  close: () => void,
  inside: RefObject<HTMLElement | null>[],
) {
  const onClose = useEffectEvent(close);
  const isInside = useEffectEvent((target: Node) =>
    inside.some((ref) => ref.current?.contains(target)),
  );
  useEffect(() => {
    if (!open) return;
    const onKey = (event: KeyboardEvent) => {
      if (event.key === "Escape") onClose();
    };
    const onPointer = (event: PointerEvent) => {
      if (!isInside(event.target as Node)) onClose();
    };
    document.addEventListener("keydown", onKey);
    document.addEventListener("pointerdown", onPointer);
    return () => {
      document.removeEventListener("keydown", onKey);
      document.removeEventListener("pointerdown", onPointer);
    };
  }, [open]);
}
