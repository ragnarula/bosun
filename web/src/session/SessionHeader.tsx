import { useEffect, useId, useRef, useState } from "react";
import { Link, useNavigate } from "react-router";
import type { CrewView, Member, SessionChanges } from "../api/types";
import { usePersonas } from "../data/queries";
import { duration } from "../data/duration";
import { useNow } from "../data/useNow";
import { useApi, usePlatform } from "../platform/context";
import { paths, type SessionView } from "../routes";
import { lineCounts, memberTitle } from "../shell/sidebarGroups";
import { StatusDot } from "../shell/StatusDot";
import { TopBar } from "../shell/TopBar";
import { failureText, sessionActions } from "./actions";
import styles from "./SessionHeader.module.css";
import { count } from "./threadBlocks";

const CLEAR_QUESTION =
  "Clear this session's context? The Log keeps everything, and the lead starts fresh from your next message.";
const END_QUESTION =
  "End this session? Every agent in it stops and the session is deleted.";

/** The root session's goal, facts, actions and views, which stay at the top
 * of the viewport. It must be a direct child of the main area. */
export function SessionHeader({
  crew,
  root,
  view,
  changes,
}: {
  crew: CrewView;
  root: Member;
  /** The view below the header, which sets where its back link goes. */
  view: SessionView;
  /** `undefined` until the working copy has been read once. */
  changes: SessionChanges | undefined;
}) {
  const api = useApi();
  const { confirm } = usePlatform();
  const navigate = useNavigate();
  const actions = sessionActions(api, root.id);
  const [busy, setBusy] = useState<string>();
  const [error, setError] = useState<string>();
  const [menuOpen, setMenuOpen] = useState(false);
  const [choosingAgent, setChoosingAgent] = useState(false);
  const menuId = useId();
  const menuButton = useRef<HTMLButtonElement>(null);
  const menu = useRef<HTMLDivElement>(null);

  // The actions close on Escape and on a press outside them, and give the
  // focus back to the button that opened them.
  useEffect(() => {
    if (!menuOpen) return;
    const close = () => {
      setMenuOpen(false);
      setChoosingAgent(false);
      menuButton.current?.focus();
    };
    const onKey = (event: KeyboardEvent) => {
      if (event.key === "Escape") close();
    };
    const onPointer = (event: PointerEvent) => {
      const target = event.target as Node;
      if (
        !menu.current?.contains(target) &&
        !menuButton.current?.contains(target)
      ) {
        close();
      }
    };
    document.addEventListener("keydown", onKey);
    document.addEventListener("pointerdown", onPointer);
    return () => {
      document.removeEventListener("keydown", onKey);
      document.removeEventListener("pointerdown", onPointer);
    };
  }, [menuOpen]);

  async function run(name: string, action: () => Promise<void>) {
    setBusy(name);
    setError(undefined);
    try {
      await action();
      setMenuOpen(false);
      setChoosingAgent(false);
    } catch (failure) {
      setError(`${name} failed: ${failureText(failure)}`);
    } finally {
      setBusy(undefined);
    }
  }

  const readOnly = root.permission === "read_only";
  const title = memberTitle(root);
  return (
    <TopBar className={styles.header}>
      {view === "chat" ? (
        <Link to={paths.work} className={styles.back}>
          ‹ Work
        </Link>
      ) : (
        <Link to={paths.session(root.id)} className={styles.back}>
          ‹ Transcript
        </Link>
      )}
      <h1 className={styles.title}>{title}</h1>
      <div className={styles.actions}>
        <button
          type="button"
          className={styles.button}
          aria-label={
            readOnly
              ? "Read only. Let the agents edit"
              : "Can edit. Make read only"
          }
          disabled={busy !== undefined}
          onClick={() =>
            void run("Permission", () =>
              actions.update({
                permission: readOnly ? "read_write" : "read_only",
              }),
            )
          }
        >
          {readOnly ? "Read only" : "Can edit"}
        </button>
        <button
          type="button"
          className={`${styles.button} ${styles.danger}`}
          disabled={busy !== undefined}
          onClick={() => void run("Stop", actions.interrupt)}
        >
          Stop
        </button>
        <button
          type="button"
          className={`${styles.button} ${styles.more}`}
          aria-label="Session actions"
          aria-expanded={menuOpen}
          aria-controls={menuId}
          ref={menuButton}
          onClick={() => setMenuOpen(!menuOpen)}
        >
          ⋯
        </button>
        {menuOpen && (
          <div id={menuId} ref={menu} className={styles.menu}>
            <button
              type="button"
              disabled={busy !== undefined}
              onClick={() =>
                void run("Fork", async () => {
                  const fork = await actions.fork();
                  navigate(paths.session(fork.id));
                })
              }
            >
              {busy === "Fork" ? "Forking…" : "Fork"}
            </button>
            <button
              type="button"
              disabled={busy !== undefined}
              onClick={() => {
                if (confirm(CLEAR_QUESTION)) {
                  void run("Clear context", actions.clear);
                }
              }}
            >
              Clear context
            </button>
            <button
              type="button"
              aria-expanded={choosingAgent}
              disabled={busy !== undefined}
              onClick={() => setChoosingAgent(!choosingAgent)}
            >
              Change agent…
            </button>
            {choosingAgent && (
              <AgentChoice
                current={root.persona}
                disabled={busy !== undefined}
                onChoose={(persona) =>
                  void run("Change agent", () => actions.update({ persona }))
                }
              />
            )}
            <button
              type="button"
              className={styles.danger}
              disabled={busy !== undefined}
              onClick={() => {
                if (confirm(END_QUESTION)) {
                  void run("End", async () => {
                    await actions.end();
                    navigate(paths.work);
                  });
                }
              }}
            >
              End session
            </button>
          </div>
        )}
      </div>
      {/* On a phone the status, the folder and the facts share one row that
          scrolls sideways; on a laptop the status line sits under the title
          and the facts take a row of their own. */}
      <div className={styles.details}>
        <div className={styles.status}>
          <span className={styles.state}>
            <StatusDot state={root.status.state} />
            {root.status.word}
          </span>
          <span
            className={styles.folder}
            title={`Working folder on ${root.node}`}
          >
            {root.node}:{root.dir}
          </span>
        </div>
        <Facts crew={crew} root={root} changes={changes} />
      </div>
      {error && (
        <p role="alert" className={styles.error}>
          {error}
        </p>
      )}
    </TopBar>
  );
}

function Facts({
  crew,
  root,
  changes,
}: {
  crew: CrewView;
  root: Member;
  changes: SessionChanges | undefined;
}) {
  const done = crew.tasks.filter((task) => task.status === "done").length;
  const now = useNow(MINUTE_MS);
  // A subagent that is idle or stopped has nothing in hand; one that waits
  // for its own child or needs the reader is still on its order.
  const active = crew.members.filter(
    (member) =>
      member.id !== root.id &&
      member.status.state !== "idle" &&
      member.status.state !== "stopped",
  ).length;
  const minutes = Math.max(
    0,
    Math.round((now - root.created_at_secs * 1000) / MINUTE_MS),
  );
  return (
    <div className={styles.facts}>
      {crew.tasks.length > 0 && (
        <span className={styles.fact}>
          <b>
            {done} of {count(crew.tasks.length, "task")}
          </b>
          <span aria-hidden="true" className={styles.progress}>
            <span style={{ width: `${(100 * done) / crew.tasks.length}%` }} />
          </span>
        </span>
      )}
      <DecisionsFact crew={crew} rootId={root.id} />
      {changes && changes.files.length > 0 && (
        <Link to={paths.session(root.id, "edits")} className={styles.fact}>
          {lineCounts(changes)} in {count(changes.files.length, "file")}
        </Link>
      )}
      <span className={styles.fact}>
        <span>
          <b>${crew.cost.toFixed(2)}</b> · started {duration(minutes)} ago
        </span>
      </span>
      {active > 0 && (
        <span className={`${styles.fact} ${styles.active}`}>
          <StatusDot state="working" />
          {count(active, "subagent")} active
        </span>
      )}
    </div>
  );
}

/** The tree's decisions, marked when some need the reader. */
function DecisionsFact({ crew, rootId }: { crew: CrewView; rootId: string }) {
  const { decisions, need_you } = crew.decisions;
  if (decisions.length === 0) return null;
  return (
    <Link
      to={paths.session(rootId, "decisions")}
      className={`${styles.fact} ${need_you > 0 ? styles.needYou : ""}`}
    >
      <span>
        {need_you > 0 ? (
          <>
            <b>{count(need_you, "decision")}</b>{" "}
            {need_you === 1 ? "needs" : "need"} you
          </>
        ) : (
          count(decisions.length, "decision")
        )}
      </span>
    </Link>
  );
}

const MINUTE_MS = 60_000;

function AgentChoice({
  current,
  disabled,
  onChoose,
}: {
  current: string;
  disabled: boolean;
  onChoose: (persona: string) => void;
}) {
  const { data: personas } = usePersonas();
  if (personas === undefined) return <p className={styles.note}>Loading…</p>;
  return (
    <div role="group" aria-label="Agents" className={styles.choices}>
      {personas.map((persona) => (
        <button
          key={persona.name}
          type="button"
          aria-pressed={persona.name === current}
          disabled={disabled || persona.name === current}
          onClick={() => onChoose(persona.name)}
        >
          {persona.name}
        </button>
      ))}
    </div>
  );
}
