import { useState } from "react";
import type { NodeHealth, UpdateStatus } from "../api/types";
import { duration } from "../data/duration";
import { useNow } from "../data/useNow";
import { useApi } from "../platform/context";
import { count } from "../session/threadBlocks";
import { StatusDot } from "../shell/StatusDot";
import styles from "./Setup.module.css";
import { useAction } from "./useAction";

const MINUTE_MS = 60_000;

/** Every machine with its health, its sessions and its version against the
 * control plane's, with an update when the two differ. */
export function Machines({ nodes }: { nodes: NodeHealth[] | undefined }) {
  const api = useApi();
  const { busy, error, run } = useAction();
  const [sent, setSent] = useState<string[]>([]);
  const now = useNow(MINUTE_MS);

  async function update(name: string) {
    const done = await run(`Update ${name}`, () =>
      api.post(`/nodes/${encodeURIComponent(name)}/update`, {}),
    );
    if (done) setSent((old) => [...old, name]);
  }

  return (
    <section aria-labelledby="setup-machines" className={styles.section}>
      <div className={styles.head}>
        <h2 id="setup-machines" className={styles.heading}>
          Machines
        </h2>
      </div>
      {error && (
        <p role="alert" className={styles.error}>
          {error}
        </p>
      )}
      <ul className={styles.list} aria-label="Machines">
        {nodes?.length === 0 && (
          <li className={styles.empty}>
            No machine has connected. Run <code>bosun node</code> on one.
          </li>
        )}
        {nodes?.map((node) => {
          const differs = node.version !== node.control_plane_version;
          // A node ahead of the control plane refuses an update that does
          // not force a downgrade.
          const canUpdate =
            node.up && differs && node.update_status !== "ahead";
          return (
            <li
              key={node.name}
              className={`${styles.row} ${node.up ? "" : styles.down}`}
            >
              <StatusDot state={node.up ? "working" : "down"} />
              <b className={styles.name}>{node.name}</b>
              <span className={styles.detail}>
                {node.up
                  ? `Up · ${node.sessions > 0 ? count(node.sessions, "session") : "idle"}`
                  : `Down · last seen ${lastSeen(now, node.last_seen_at_secs)}`}
              </span>
              <span className={styles.note}>{versionText(node, differs)}</span>
              {canUpdate && (
                <button
                  type="button"
                  className={styles.button}
                  disabled={busy !== undefined || sent.includes(node.name)}
                  onClick={() => void update(node.name)}
                >
                  {sent.includes(node.name) ? "Update sent" : "Update"}
                </button>
              )}
            </li>
          );
        })}
      </ul>
    </section>
  );
}

function lastSeen(nowMs: number, secs: number): string {
  const minutes = Math.max(0, Math.floor((nowMs - secs * 1000) / MINUTE_MS));
  return `${duration(minutes)} ago`;
}

function versionText(node: NodeHealth, differs: boolean): string {
  const status = statusText(node.update_status);
  if (status) return status;
  const version = node.version || "unknown version";
  return differs
    ? `${version} · control plane ${node.control_plane_version}`
    : `${version} · same as the control plane`;
}

/** The update state worth showing, or nothing when the node is up to date
 * or does not update on its own. */
function statusText(status: UpdateStatus): string | undefined {
  if (typeof status === "object") return `Update failed: ${status.failed}`;
  switch (status) {
    case "updating":
      return "Updating…";
    case "ahead":
      return "Newer than the control plane";
    case "no-release":
      return "No release for the control plane's version";
    default:
      return undefined;
  }
}
