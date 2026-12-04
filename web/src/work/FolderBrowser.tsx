import { useEffect, useRef, useState } from "react";
import type { DirListing } from "../api/types";
import { useApi } from "../platform/context";
import styles from "./StartBox.module.css";

/** The folders on `node`, from its browse roots down. A tap on a folder opens
 * it, and "Use this folder" chooses the open one. */
export function FolderBrowser({
  node,
  onUse,
}: {
  node: string;
  onUse: (path: string) => void;
}) {
  const api = useApi();
  // `null` is the node's browse roots, which are not a folder to use.
  const [path, setPath] = useState<string | null>(null);
  const [loaded, setLoaded] = useState<{
    path: string | null;
    listing?: DirListing;
    error?: string;
  }>();

  useEffect(() => {
    let stopped = false;
    const query = path === null ? "" : `?path=${encodeURIComponent(path)}`;
    api.get<DirListing>(`/nodes/${encodeURIComponent(node)}/dirs${query}`).then(
      (listing) => {
        if (!stopped) setLoaded({ path, listing });
      },
      (failure: unknown) => {
        if (!stopped) {
          const error =
            failure instanceof Error ? failure.message : String(failure);
          setLoaded({ path, error });
        }
      },
    );
    return () => {
      stopped = true;
    };
  }, [api, node, path]);

  const current = loaded?.path === path ? loaded : undefined;
  const heading = useRef<HTMLHeadingElement>(null);

  // The tapped folder's button is gone once its listing loads, so the focus
  // moves to the name of the folder now open.
  useEffect(() => {
    if (current?.listing) heading.current?.focus();
  }, [current?.listing]);

  return (
    <div className={styles.browser}>
      <div className={styles.browserBar}>
        <button
          type="button"
          className={styles.option}
          disabled={path === null}
          onClick={() => setPath(current?.listing?.parent ?? null)}
        >
          Up
        </button>
        <h3 ref={heading} tabIndex={-1} className={styles.path}>
          {path ?? `${node} roots`}
        </h3>
      </div>
      {current === undefined && <p className={styles.note}>Loading</p>}
      {current?.error && (
        <p role="alert" className={styles.error}>
          {current.error}
        </p>
      )}
      {current?.listing?.entries.length === 0 && (
        <p className={styles.note}>No folders</p>
      )}
      <div className={styles.entries}>
        {current?.listing?.entries.map((entry) => (
          <button
            key={entry.path}
            type="button"
            className={styles.entry}
            onClick={() => setPath(entry.path)}
          >
            {entry.name}
            {entry.is_repo && <span className={styles.tag}> repo</span>}
          </button>
        ))}
      </div>
      <button
        type="button"
        className={styles.use}
        disabled={path === null}
        onClick={() => path !== null && onUse(path)}
      >
        Use this folder
      </button>
    </div>
  );
}
