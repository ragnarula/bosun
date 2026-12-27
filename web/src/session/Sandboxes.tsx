import { useState } from "react";
import type {
  JobAction,
  JobStatus,
  MemberState,
  SandboxStatus,
  SandboxWithJobs,
} from "../api/types";
import { useSandboxes } from "../data/queries";
import { StatusDot } from "../shell/StatusDot";
import styles from "./Sandboxes.module.css";

const STATUS: Record<SandboxStatus, [string, MemberState | "down"]> = {
  provisioning: ["Provisioning", "working"],
  ready: ["Ready", "idle"],
  failed: ["Failed", "down"],
  destroying: ["Removing", "working"],
  destroyed: ["Removed", "stopped"],
};

const ACTIONS: Record<JobAction, string> = {
  apply: "Apply",
  destroy: "Destroy",
  validate: "Validate",
};

const JOB_STATUS: Record<JobStatus, string> = {
  queued: "queued",
  running: "running",
  succeeded: "succeeded",
  failed: "failed",
};

/** Whether a session on `node` can have sandboxes: one that started with no
 * machine has none yet, and one whose agent made a sandbox runs on it. */
function mayHaveSandboxes(node: string): boolean {
  return node === "" || node.startsWith("sandbox-");
}

/** The sandboxes of session `sessionId`, which runs on `node`: each one's
 * status, template and last job, with the job's log on demand. Nothing for
 * a session with no sandboxes. */
export function Sandboxes({
  sessionId,
  node,
}: {
  sessionId: string;
  node: string;
}) {
  const { data } = useSandboxes(mayHaveSandboxes(node) ? sessionId : null);
  if (!data || data.length === 0) return null;
  return (
    <ul className={styles.list} aria-label="Sandboxes">
      {data.map((sandbox) => (
        <SandboxRow key={sandbox.id} sandbox={sandbox} />
      ))}
    </ul>
  );
}

function SandboxRow({ sandbox }: { sandbox: SandboxWithJobs }) {
  const [logShown, setLogShown] = useState(false);
  const [word, state] = STATUS[sandbox.status];
  // The jobs come oldest first.
  const job = sandbox.jobs.at(-1);
  return (
    <li className={styles.row}>
      <span className={styles.state}>
        <StatusDot state={state} />
        <b>Sandbox</b> {word}
      </span>
      <span className={styles.note}>
        {sandbox.template} v{sandbox.template_version}
        {job && ` · ${ACTIONS[job.action]} ${JOB_STATUS[job.status]}`}
      </span>
      {job && job.log !== "" && (
        <button
          type="button"
          className={styles.button}
          aria-expanded={logShown}
          onClick={() => setLogShown(!logShown)}
        >
          {logShown ? "Hide log" : "Show log"}
        </button>
      )}
      {sandbox.error && <p className={styles.error}>{sandbox.error}</p>}
      {logShown && job && (
        <pre className={styles.log} aria-label="Job log">
          {job.log}
        </pre>
      )}
    </li>
  );
}
