import { usePaths } from "../account/account";
import {
  useEffect,
  useEffectEvent,
  useId,
  useState,
  type FormEvent,
  type SyntheticEvent,
} from "react";
import { Link } from "react-router";
import type {
  BranchPullRequest,
  ChangedFile,
  CheckState,
  CloneView,
  ConversationPlaceView,
  FileDiff,
  Member,
  SessionChanges,
} from "../api/types";
import { ago } from "../data/duration";
import { useChanges, usePullRequest } from "../data/queries";
import { useNow } from "../data/useNow";
import type { Polled } from "../data/usePoll";
import { useApi } from "../platform/context";
import { useAction } from "../setup/useAction";
import { StatusDot } from "../shell/StatusDot";
import { failureText } from "./actions";
import { TextForm } from "./DecisionCard";
import {
  changesDetail,
  editsActions,
  fileNote,
  pullRequestDefaults,
} from "./edits";
import styles from "./EditsView.module.css";
import { count } from "./threadBlocks";

const NOW_INTERVAL_MS = 30_000;

const CHECK_WORDS: Record<CheckState, string> = {
  running: "Running",
  passed: "Passed",
  failed: "Failed",
};

const CHECK_DOTS = {
  running: "working",
  passed: "idle",
  failed: "down",
} as const;

/** The clones of a conversation, one at a time, each against its main
 * branch: the counts, the checks, Push and Open PR, each file's diff and a
 * chat about it, and the commits. `changes` is the root's changes, read by
 * the caller, which answer for a conversation with one clone; `place` lists
 * the clones. With several clones the reader chooses one, and the view reads
 * that clone's changes itself. */
export function EditsView({
  root,
  changes,
  place,
}: {
  root: Member;
  changes: Polled<SessionChanges>;
  place?: ConversationPlaceView;
}) {
  const clones =
    place?.machines.flatMap((machine) =>
      machine.workspaces.flatMap((workspace) => workspace.clones),
    ) ?? [];
  const [chosenId, setChosenId] = useState<string>();
  const chosen = clones.find((clone) => clone.id === chosenId) ?? clones[0];
  // Only a conversation with several clones needs to name one.
  const several = clones.length > 1;
  return (
    <section aria-label="Edits" className={styles.view}>
      <h2 className={styles.heading}>Edits</h2>
      {several && (
        <div role="group" aria-label="Clones" className={styles.clones}>
          {clones.map((clone) => (
            <button
              key={clone.id}
              type="button"
              className={styles.clone}
              aria-pressed={clone === chosen}
              onClick={() => setChosenId(clone.id)}
            >
              {clone.name}
            </button>
          ))}
        </div>
      )}
      {several && chosen ? (
        <OwnCloneEdits key={chosen.id} root={root} clone={chosen} />
      ) : (
        <CloneEdits root={root} changes={changes} />
      )}
    </section>
  );
}

/** Clone `clone`'s edits, with its changes read here. */
function OwnCloneEdits({ root, clone }: { root: Member; clone: CloneView }) {
  const changes = useChanges(root.id, clone.id);
  return <CloneEdits root={root} changes={changes} clone={clone.id} />;
}

/** The edits of clone `clone`, or of the conversation's only clone. The
 * view asks for a fresh read when it opens, on Refresh and after a push,
 * since the control plane reads the clone again by itself only after an
 * agent changes it. */
function CloneEdits({
  root,
  changes,
  clone,
}: {
  root: Member;
  changes: Polled<SessionChanges>;
  clone?: string;
}) {
  const api = useApi();
  const actions = editsActions(api, root.id, clone);
  const pullRequest = usePullRequest(root.id, clone);
  const { busy, error, run } = useAction();
  const [pushOutput, setPushOutput] = useState<string>();
  const [opening, setOpening] = useState(false);
  const now = useNow(NOW_INTERVAL_MS);
  const data = changes.data;

  /** Shows the working copy as it is now, and the pull request again,
   * which a push can change. */
  async function readNow() {
    changes.set(await actions.refresh());
    pullRequest.reload();
  }

  const refreshOnOpen = useEffectEvent(() => {
    let stopped = false;
    actions.refresh().then(
      (fresh) => {
        if (!stopped) changes.set(fresh);
      },
      () => undefined,
    );
    return () => {
      stopped = true;
    };
  });
  useEffect(() => refreshOnOpen(), [root.id]);

  return data === undefined ? (
    <p className={styles.note}>
      {changes.error !== undefined
        ? `The working copy cannot be read: ${failureText(changes.error)}`
        : "Reading the working copy…"}
    </p>
  ) : (
    <>
      <div className={styles.bar}>
        <div className={styles.facts}>
          <Summary changes={data} />
          {data.branch && <p className={styles.branch}>{data.branch}</p>}
          {data.base === "whole_history" && (
            <p className={styles.faint}>
              No main branch has a commit in common with this branch, so every
              commit on the branch is shown.
            </p>
          )}
          <PullRequestFacts read={pullRequest.data} />
          <p className={styles.faint}>Read {ago(now - data.read_at_ms)}</p>
        </div>
        <div className={styles.actions}>
          <button
            type="button"
            className={styles.link}
            disabled={busy !== undefined}
            onClick={() => void run("Refresh", readNow)}
          >
            {busy === "Refresh" ? "Refreshing…" : "Refresh"}
          </button>
          <button
            type="button"
            className={styles.secondary}
            disabled={!data.can_push || busy !== undefined}
            onClick={() =>
              void run("Push", async () => {
                setPushOutput(undefined);
                try {
                  setPushOutput((await actions.push()).output);
                } finally {
                  await readNow().catch(() => undefined);
                }
              })
            }
          >
            {busy === "Push" ? "Pushing…" : "Push"}
          </button>
          {pullRequest.data?.can_open && (
            <button
              type="button"
              className={styles.primary}
              aria-expanded={opening}
              disabled={busy !== undefined}
              onClick={() => setOpening(!opening)}
            >
              Open PR
            </button>
          )}
        </div>
      </div>
      {opening && (
        <PullRequestForm
          initial={pullRequestDefaults(
            root.summary ?? root.brief ?? undefined,
            data,
          )}
          busy={busy !== undefined}
          onCancel={() => setOpening(false)}
          onOpen={async (title, body) => {
            const opened = await run("Open PR", () =>
              actions.openPullRequest(title, body),
            );
            pullRequest.reload();
            if (opened) setOpening(false);
          }}
        />
      )}
      {error && (
        <p role="alert" className={styles.error}>
          {error}
        </p>
      )}
      {pushOutput !== undefined && (
        <pre aria-label="Push output" className={styles.output}>
          {pushOutput}
        </pre>
      )}
      <div className={styles.files}>
        {data.files.map((file) => (
          <FileEdit
            key={file.path}
            rootId={root.id}
            clone={clone}
            file={file}
          />
        ))}
      </div>
      {data.commits.length > 0 && (
        <details className={styles.commits}>
          <summary>
            Commits · {data.commits.length}
            {data.not_pushed > 0 && `, ${data.not_pushed} not pushed`}
          </summary>
          <ol>
            {data.commits.map((commit) => (
              <li key={commit.sha}>
                <span
                  aria-hidden="true"
                  className={
                    commit.pushed || !data.has_origin
                      ? styles.pushed
                      : styles.notPushed
                  }
                />
                <span>
                  {commit.subject}
                  {data.has_origin && !commit.pushed && (
                    <span className={styles.faint}> · not pushed</span>
                  )}
                </span>
              </li>
            ))}
          </ol>
        </details>
      )}
    </>
  );
}

function Summary({ changes }: { changes: SessionChanges }) {
  const detail = changesDetail(changes);
  if (changes.files.length === 0) {
    return (
      <p className={styles.summary}>No edits yet{detail && ` · ${detail}`}</p>
    );
  }
  return (
    <p className={styles.summary}>
      <b>
        <span className={styles.added}>+{changes.added}</span>{" "}
        <span className={styles.removed}>−{changes.removed}</span>
      </b>{" "}
      in {count(changes.files.length, "file")}
      {detail && ` · ${detail}`}
    </p>
  );
}

const UNAVAILABLE_TEXT = {
  no_origin: "The working copy has no origin, so there are no checks.",
  not_github: "The origin is not on GitHub, so there are no checks.",
  no_branch: "The working copy is not on a branch.",
} as const;

/** The pull request's link, review and checks, or why they cannot be read. */
function PullRequestFacts({ read }: { read?: BranchPullRequest }) {
  const paths = usePaths();
  if (read === undefined) return null;
  if (read.unavailable === "no_token") {
    return (
      <p className={styles.faint}>
        Add the GITHUB_TOKEN secret in <Link to={paths.setup}>Setup</Link> to
        see checks, open a pull request and push to GitHub over HTTPS.
      </p>
    );
  }
  if (read.unavailable) {
    return <p className={styles.faint}>{UNAVAILABLE_TEXT[read.unavailable]}</p>;
  }
  const pr = read.pull_request;
  if (!pr) return null;
  return (
    <>
      <p className={styles.faint}>
        <a href={pr.url} target="_blank" rel="noreferrer">
          PR #{pr.number}
        </a>{" "}
        · {pr.state}
        {pr.review === "approved" && " · approved"}
        {pr.review === "changes_requested" && " · changes requested"}
      </p>
      {pr.checks.length > 0 && (
        <div role="group" aria-label="Checks" className={styles.checks}>
          <span>Checks</span>
          {pr.checks.map((check) => (
            <span
              key={check.name}
              title={CHECK_WORDS[check.state]}
              className={styles.check}
            >
              <StatusDot state={CHECK_DOTS[check.state]} />
              <span className="visually-hidden">
                {CHECK_WORDS[check.state]}:
              </span>
              {check.name}
            </span>
          ))}
        </div>
      )}
    </>
  );
}

function PullRequestForm({
  initial,
  busy,
  onOpen,
  onCancel,
}: {
  initial: { title: string; body: string };
  busy: boolean;
  onOpen: (title: string, body: string) => Promise<void>;
  onCancel: () => void;
}) {
  const [title, setTitle] = useState(initial.title);
  const [body, setBody] = useState(initial.body);
  const titleId = useId();
  const bodyId = useId();

  function submit(event: FormEvent) {
    event.preventDefault();
    if (busy || title.trim() === "") return;
    void onOpen(title.trim(), body);
  }

  return (
    <form
      aria-label="Open a pull request"
      className={styles.prForm}
      onSubmit={submit}
    >
      <label htmlFor={titleId}>Title</label>
      <input
        id={titleId}
        type="text"
        value={title}
        onChange={(event) => setTitle(event.target.value)}
      />
      <label htmlFor={bodyId}>Description</label>
      <textarea
        id={bodyId}
        rows={5}
        value={body}
        onChange={(event) => setBody(event.target.value)}
      />
      <div className={styles.actions}>
        <button
          type="submit"
          className={styles.primary}
          disabled={busy || title.trim() === ""}
        >
          Open pull request
        </button>
        <button type="button" className={styles.link} onClick={onCancel}>
          Cancel
        </button>
      </div>
    </form>
  );
}

/** One changed file: its diff, read when the reader opens it, and a chat
 * with the lead about it. */
export function FileEdit({
  rootId,
  clone,
  file,
}: {
  rootId: string;
  /** The clone the file is in, when the conversation has several. */
  clone?: string;
  file: ChangedFile;
}) {
  const api = useApi();
  const actions = editsActions(api, rootId, clone);
  const [open, setOpen] = useState(false);
  const [loaded, setLoaded] = useState<{ version: string; diff: FileDiff }>();
  const [diffError, setDiffError] = useState<string>();
  const [sent, setSent] = useState(false);
  const { busy, error, run } = useAction();
  const note = fileNote(file);
  // The diff is read again when the file's counts show it changed.
  const version = `${file.op}:${file.added}:${file.removed}:${file.uncommitted}`;

  const readDiff = useEffectEvent(() => {
    let stopped = false;
    if (loaded?.version !== version) {
      actions.diff(file.path).then(
        (diff) => {
          if (stopped) return;
          setDiffError(undefined);
          setLoaded({ version, diff });
        },
        (failure: unknown) => {
          if (!stopped) setDiffError(failureText(failure));
        },
      );
    }
    return () => {
      stopped = true;
    };
  });

  useEffect(() => {
    if (open) return readDiff();
  }, [open, version]);

  return (
    <details
      className={styles.file}
      onToggle={(event: SyntheticEvent<HTMLDetailsElement>) =>
        setOpen(event.currentTarget.open)
      }
    >
      <summary>
        <b className={styles.path}>{file.path}</b>
        {note && <span className={styles.faint}>{note}</span>}
        <span className={styles.counts}>
          {file.added > 0 && (
            <span className={styles.added}>+{file.added}</span>
          )}
          {file.added > 0 && file.removed > 0 && " "}
          {file.removed > 0 && (
            <span className={styles.removed}>−{file.removed}</span>
          )}
        </span>
      </summary>
      <DiffLines diff={loaded?.diff} error={diffError} />
      {sent && <p className={styles.sent}>Sent to the lead.</p>}
      <div className={styles.chat}>
        <TextForm
          label={`Chat about the edit to ${file.path}`}
          placeholder="Ask about this edit…"
          submit="Send"
          busy={busy !== undefined}
          onSend={async (content) => {
            const done = await run("Message", () =>
              actions.chat(file.path, content),
            );
            setSent(done);
            return done;
          }}
        />
        {error && (
          <p role="alert" className={styles.error}>
            {error}
          </p>
        )}
      </div>
    </details>
  );
}

function DiffLines({ diff, error }: { diff?: FileDiff; error?: string }) {
  if (error !== undefined) {
    return <p className={styles.diffNote}>The diff cannot be read: {error}</p>;
  }
  if (diff === undefined) {
    return <p className={styles.diffNote}>Reading the diff…</p>;
  }
  if (diff.binary) {
    return (
      <p className={styles.diffNote}>A binary file has no lines to show.</p>
    );
  }
  return (
    <div aria-label={`Diff of ${diff.path}`} className={styles.diff}>
      {diff.lines.some((line) => line.uncommitted) && (
        <span className={styles.legend}>
          <span aria-hidden="true" className={styles.swatch} />
          Not committed yet
        </span>
      )}
      {diff.lines.map((line, index) =>
        line.kind === "hunk" ? (
          <span key={index} className={styles.hunk}>
            {line.text}
          </span>
        ) : (
          <span
            key={index}
            className={`${styles.line} ${styles[line.kind] ?? ""} ${
              line.uncommitted ? styles.uncommitted : ""
            }`}
          >
            {line.uncommitted && (
              <span className="visually-hidden">not committed: </span>
            )}
            <span aria-hidden="true" className={styles.number}>
              {line.old_line}
            </span>
            <span aria-hidden="true" className={styles.number}>
              {line.new_line}
            </span>
            <span aria-hidden="true" className={styles.marker}>
              {line.kind === "added" ? "+" : line.kind === "removed" ? "−" : ""}
            </span>
            <span className={styles.text}>{line.text}</span>
          </span>
        ),
      )}
      {diff.truncated && (
        <span className={styles.hunk}>
          Only the first lines of the diff are shown.
        </span>
      )}
    </div>
  );
}
