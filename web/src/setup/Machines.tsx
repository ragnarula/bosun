import { useState } from "react";
import { useAccount } from "../account/account";
import type {
  NodeEnrolment,
  NodeHealth,
  ProvisionerInfo,
  UpdateStatus,
} from "../api/types";
import { duration } from "../data/duration";
import { useNow } from "../data/useNow";
import { useApi, usePlatform } from "../platform/context";
import { count } from "../session/threadBlocks";
import { StatusDot } from "../shell/StatusDot";
import { RowActions } from "./RowActions";
import styles from "./Setup.module.css";
import { useAction } from "./useAction";

const MINUTE_MS = 60_000;

/** Every machine enrolled in the team, up or down, with its health, its
 * sessions and its version against the control plane's, with an update when
 * the two differ. An administrator adds a machine with a one-time enrolment
 * command and removes one. */
export function Machines({ nodes }: { nodes: NodeHealth[] | undefined }) {
  const api = useApi();
  const { team } = useAccount();
  const { confirm } = usePlatform();
  const { busy, error, run } = useAction();
  const [sent, setSent] = useState<string[]>([]);
  // The list is polled, so a removed machine is hidden until the next poll
  // no longer has it.
  const [removed, setRemoved] = useState<string[]>([]);
  const [enrolment, setEnrolment] = useState<NodeEnrolment>();
  const now = useNow(MINUTE_MS);
  const admin = team.role === "admin";
  const shown = nodes?.filter((node) => !removed.includes(node.name));

  async function update(name: string) {
    const done = await run(`Update ${name}`, () =>
      api.post(`/nodes/${encodeURIComponent(name)}/update`, {}),
    );
    if (done) setSent((old) => [...old, name]);
  }

  async function add() {
    await run("Add machine", async () =>
      setEnrolment(await api.post<NodeEnrolment>("/nodes/enrolment")),
    );
  }

  async function remove(name: string) {
    if (!confirm(`Remove ${name}? It stops running the team's work.`)) return;
    const done = await run(`Remove ${name}`, () =>
      api.delete(`/nodes/${encodeURIComponent(name)}`),
    );
    if (done) setRemoved((old) => [...old, name]);
  }

  return (
    <section aria-labelledby="setup-machines" className={styles.section}>
      <div className={styles.head}>
        <h2 id="setup-machines" className={styles.heading}>
          Machines
        </h2>
        {admin && enrolment === undefined && (
          <button
            type="button"
            className={styles.button}
            disabled={busy !== undefined}
            onClick={() => void add()}
          >
            Add machine
          </button>
        )}
      </div>
      {error && (
        <p role="alert" className={styles.error}>
          {error}
        </p>
      )}
      {enrolment && (
        <div role="region" aria-label="New machine" className={styles.form}>
          <span className={styles.lead}>
            Run this on the new machine. It works once, and is shown only now.
          </span>
          <code className={styles.mono}>{enrolment.command}</code>
          <span className={styles.note}>
            {expiryText(now, enrolment.expires_at_secs)}
          </span>
          <button
            type="button"
            className={styles.button}
            onClick={() => setEnrolment(undefined)}
          >
            Done
          </button>
        </div>
      )}
      <ul className={styles.list} aria-label="Machines">
        {shown?.length === 0 && (
          <li className={styles.empty}>No machine has been added.</li>
        )}
        {shown?.map((node) => {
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
              <b className={styles.name} title={node.name}>
                {shownName(node)}
              </b>
              <span className={styles.detail}>
                {node.up
                  ? `Up · ${workText(node)}`
                  : `Down · ${lastSeen(now, node.last_seen_at_secs)}`}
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
              {admin && (
                <RowActions name={shownName(node)}>
                  <button
                    type="button"
                    className={styles.danger}
                    disabled={busy !== undefined}
                    onClick={() => void remove(node.name)}
                  >
                    Remove
                  </button>
                </RowActions>
              )}
              {node.provisioner && (
                <span className={styles.wide}>
                  {provisionerText(node.provisioner)}
                </span>
              )}
              {node.provisioner?.problem && (
                <p className={styles.rowError}>
                  Cannot provision: {node.provisioner.problem}
                </p>
              )}
            </li>
          );
        })}
      </ul>
    </section>
  );
}

const SHORT_ID_CHARS = 8;

/** A sandbox shows as one, with the start of its id; a machine shows its
 * name. */
function shownName(node: NodeHealth): string {
  return node.sandbox_id
    ? `Sandbox ${node.sandbox_id.slice(0, SHORT_ID_CHARS)}`
    : node.name;
}

/** What an up node is doing. A node that only provisions runs no
 * sessions. */
function workText(node: NodeHealth): string {
  if (node.sessions > 0) return count(node.sessions, "session");
  return node.provisioner?.only ? "runs no sessions" : "idle";
}

/** What a provisioner offers: whether it only provisions, its OpenTofu, its
 * platforms and its labels. */
function provisionerText(info: ProvisionerInfo): string {
  const parts = [
    info.only ? "Only provisions sandboxes" : "Provisions sandboxes",
    info.tofu_version ? `OpenTofu ${info.tofu_version}` : "no OpenTofu found",
  ];
  if (info.platforms.length > 0) parts.push(info.platforms.join(", "));
  if (info.labels.length > 0) {
    parts.push(`labels ${info.labels.join(", ")}`);
  }
  return parts.join(" · ");
}

function expiryText(nowMs: number, secs: number): string {
  const minutes = Math.ceil((secs * 1000 - nowMs) / MINUTE_MS);
  return minutes > 0 ? `Expires in ${duration(minutes)}` : "Expired";
}

/** An enrolled machine that has not connected since the control plane
 * started has no last seen time. */
function lastSeen(nowMs: number, secs: number | null | undefined): string {
  if (secs == null) return "not seen since the control plane started";
  const minutes = Math.max(0, Math.floor((nowMs - secs * 1000) / MINUTE_MS));
  return `last seen ${duration(minutes)} ago`;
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
