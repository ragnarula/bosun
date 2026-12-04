import { useEffect, useId, useRef, useState, type ReactNode } from "react";
import mermaid from "mermaid";
import styles from "./Markdown.module.css";

let initialized = false;

function initialize() {
  if (initialized) return;
  mermaid.initialize({
    startOnLoad: false,
    securityLevel: "strict",
    // HTML labels sit in <foreignObject>, which the SVG parse below rejects.
    htmlLabels: false,
    theme: "neutral",
    // A wide diagram keeps its size and the holder scrolls, so labels stay
    // readable on a phone.
    flowchart: { useMaxWidth: false },
  });
  initialized = true;
}

/** A mermaid fence drawn as a diagram, or `fallback` when it cannot be. The
 * caller keys it by `source`, so a changed fence starts again. */
export default function Mermaid({
  source,
  fallback,
}: {
  source: string;
  fallback: ReactNode;
}) {
  const holder = useRef<HTMLDivElement>(null);
  const [failed, setFailed] = useState(false);
  // mermaid keys a scratch element on the id, so each diagram needs its own.
  const id = `mermaid-${useId().replace(/[^a-zA-Z0-9_-]/g, "")}`;

  useEffect(() => {
    let cancelled = false;
    initialize();
    mermaid
      .render(id, source)
      .then(({ svg }) => {
        if (cancelled) return;
        const parsed = new DOMParser().parseFromString(svg, "image/svg+xml");
        const root = parsed.documentElement;
        if (parsed.querySelector("parsererror") || root.localName !== "svg") {
          throw new Error("mermaid returned no SVG");
        }
        holder.current?.replaceChildren(document.importNode(root, true));
      })
      .catch(() => {
        // A render that throws leaves its scratch element in the body.
        document.getElementById(`d${id}`)?.remove();
        if (!cancelled) setFailed(true);
      });
    return () => {
      cancelled = true;
    };
  }, [id, source]);

  if (failed) return fallback;
  return (
    <div
      ref={holder}
      className={styles.diagram}
      role="img"
      aria-label="Diagram"
    />
  );
}
