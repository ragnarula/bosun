import { useState } from "react";
import type {
  CloneView,
  ConversationPlaceView,
  MachineState,
  MachineView,
  MadeBy,
  Member,
  MemberState,
  WorkspaceView,
} from "../api/types";
import { ago } from "../data/duration";
import { useNow } from "../data/useNow";
import type { Polled } from "../data/usePoll";
import { useApi, usePlatform } from "../platform/context";
import { useAction } from "../setup/useAction";
import { StatusDot } from "../shell/StatusDot";
import styles from "./Place.module.css";

const NOW_INTERVAL_MS = 30_000;

const STATE: Record<MachineState, [string, MemberState | "down"]> = {
  provisioning: ["Provisioning", "working"],
  ready: ["Ready", "idle"],
  failed: ["Failed", "down"],
  destroying: ["Removing", "working"],
  lost: ["Not up", "down"],
};

/** The machines, workspaces and clones of a conversation, and how many
 * sandboxes it has of the most it may have. A sandbox can be given back from
 * here. `members` names the agents that made each entry. */
export function Place({
  sessionId,
  place,
  members,
}: {
  sessionId: string;
  place: Polled<ConversationPlaceView>;
  members: Member[];
}) {
  const [open, setOpen] = useState(false);
  const now = useNow(NOW_INTERVAL_MS);
  const data = place.data;
  if (data === undefined) return null;
  const count = `Sandboxes: ${data.sandboxes_in_use} of ${data.sandbox_limit}`;
  if (data.machines.length === 0) {
    return (
      <p className={styles.empty}>
        No machines yet. The agents set them up when they need them. · {count}
      </p>
    );
  }
  const madeBy = (made: MadeBy) => {
    const name =
      members.find((member) => member.id === made.session_id)?.name ??
      made.persona ??
      "an agent";
    return `by ${name}, ${ago(now - made.at_secs * 1000)}`;
  };
  return (
    <section aria-label="Machines" className={styles.place}>
      <button
        type="button"
        className={styles.summary}
        aria-expanded={open}
        onClick={() => setOpen(!open)}
      >
        <span className={styles.label}>
          Machines: {data.machines.map((machine) => machine.name).join(", ")}
        </span>{" "}
        <span className={styles.faint}>{count}</span>
      </button>
      {open && (
        <ul className={styles.machines}>
          {data.machines.map((machine) => (
            <Machine
              key={machine.name}
              sessionId={sessionId}
              machine={machine}
              madeBy={madeBy}
              onGivenBack={place.reload}
            />
          ))}
        </ul>
      )}
    </section>
  );
}

function Machine({
  sessionId,
  machine,
  madeBy,
  onGivenBack,
}: {
  sessionId: string;
  machine: MachineView;
  madeBy: (made: MadeBy) => string;
  onGivenBack: () => void;
}) {
  const api = useApi();
  const { confirm } = usePlatform();
  const { busy, error, run } = useAction(onGivenBack);
  const [word, dot] = STATE[machine.state];
  const sandboxId = machine.sandbox_id;
  const canGiveBack =
    machine.kind === "sandbox" && machine.state !== "destroying";

  function giveBack(id: string) {
    if (
      !confirm(
        `Give back ${machine.name}? It is destroyed, and its workspaces are forgotten.`,
      )
    ) {
      return;
    }
    void run("Give back", () =>
      api.delete(
        `/sessions/${encodeURIComponent(sessionId)}/sandboxes/${encodeURIComponent(id)}`,
      ),
    );
  }

  return (
    <li className={styles.machine}>
      <div className={styles.row}>
        <span className={styles.state}>
          <StatusDot state={dot} />
          <b>{machine.name}</b> <span>{word}</span>
        </span>
        <span className={styles.faint}>
          {machine.kind === "sandbox" ? "Sandbox" : "Persistent machine"}
          {machine.template && ` · template ${machine.template}`}
          {machine.made_by && ` · ${madeBy(machine.made_by)}`}
        </span>
        {canGiveBack && sandboxId && (
          <button
            type="button"
            className={styles.button}
            disabled={busy !== undefined}
            onClick={() => giveBack(sandboxId)}
          >
            {busy === undefined ? "Give back" : "Giving back…"}
          </button>
        )}
      </div>
      {machine.error && <p className={styles.error}>{machine.error}</p>}
      {error && (
        <p role="alert" className={styles.error}>
          {error}
        </p>
      )}
      {machine.workspaces.length === 0 ? (
        <p className={styles.faint}>No workspaces</p>
      ) : (
        <ul
          aria-label={`Workspaces on ${machine.name}`}
          className={styles.nested}
        >
          {machine.workspaces.map((workspace) => (
            <Workspace
              key={workspace.id}
              workspace={workspace}
              madeBy={madeBy}
            />
          ))}
        </ul>
      )}
    </li>
  );
}

function Workspace({
  workspace,
  madeBy,
}: {
  workspace: WorkspaceView;
  madeBy: (made: MadeBy) => string;
}) {
  return (
    <li>
      <span className={styles.path}>{workspace.path}</span>
      {workspace.note && <p className={styles.note}>{workspace.note}</p>}
      <p className={styles.faint}>{madeBy(workspace.made_by)}</p>
      {workspace.clones.length > 0 && (
        <ul
          aria-label={`Clones in ${workspace.path}`}
          className={styles.nested}
        >
          {workspace.clones.map((clone) => (
            <Clone key={clone.id} clone={clone} madeBy={madeBy} />
          ))}
        </ul>
      )}
    </li>
  );
}

function Clone({
  clone,
  madeBy,
}: {
  clone: CloneView;
  madeBy: (made: MadeBy) => string;
}) {
  return (
    <li>
      <span className={styles.path}>{clone.path}</span>
      <p className={styles.note}>
        {clone.repo_url}
        {clone.ref && ` @ ${clone.ref}`}
      </p>
      <p className={styles.faint}>
        {clone.standards.length > 0
          ? `Holds ${clone.standards.join(" and ")}`
          : "Holds no AGENTS.md or CLAUDE.md"}{" "}
        · {madeBy(clone.made_by)}
      </p>
    </li>
  );
}
