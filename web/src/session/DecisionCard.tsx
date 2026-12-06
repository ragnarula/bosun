import { usePaths } from "../account/account";
import { useId, useState, type FormEvent } from "react";
import { Link } from "react-router";
import type { Decision } from "../api/types";
import { ago } from "../data/duration";
import { useCrew } from "../data/useCrew";
import { Markdown } from "../markdown/Markdown";
import { useApi } from "../platform/context";
import { useAction } from "../setup/useAction";
import styles from "./DecisionCard.module.css";
import { decisionActions } from "./decisions";
import { Fold } from "./Fold";
import { Thread } from "./Thread";

/** One decision with what the server allows the reader to do with it: keep
 * it, change it, or, outside the thread, chat about it with the agent that
 * made it. A change after a chat is a revision, and the lead receives the
 * chat with it. The crew stream brings the decision's new state. */
export function DecisionCard({
  decision,
  now,
  compact = false,
  author,
}: {
  decision: Decision;
  now: number;
  /** The thread's short form: no files and no chat. */
  compact?: boolean;
  /** The agent's name, shown in the thread's form. */
  author?: string;
}) {
  const paths = usePaths();
  const api = useApi();
  const actions = decisionActions(api);
  const { busy, error, run } = useAction();
  const [changing, setChanging] = useState(false);
  // The first message's answer names the chat before the crew stream does.
  const [openedChat, setOpenedChat] = useState<string>();
  // Each unfolded chat holds a stream, so a chat unfolds only when the
  // reader opens it or writes in it.
  const [chatShown, setChatShown] = useState(false);
  const optionsId = useId();
  const open = decision.needs_reader;
  const alone = decision.made === "alone";
  const { can_keep: canKeep, can_change: canChange } = decision;
  const chatId = decision.chat_session_id ?? openedChat;

  return (
    <article
      aria-label={decision.title}
      className={`${styles.card} ${open ? styles.open : ""}`}
    >
      <div className={styles.meta}>
        <span
          aria-hidden="true"
          className={open ? styles.dotOpen : styles.dotSettled}
        />
        <span>{metaText(decision, now, author)}</span>
      </div>
      <h3 className={styles.title}>{decision.title}</h3>
      {alone ? (
        <div className={styles.why}>
          <Markdown text={decision.why} />
        </div>
      ) : (
        <p className={styles.why}>You answered: “{decision.why}”</p>
      )}
      {!compact && alone && decision.options_considered.length > 0 && (
        <div>
          <span id={optionsId} className={styles.label}>
            Other options looked at
          </span>
          <ul aria-labelledby={optionsId} className={styles.options}>
            {decision.options_considered.map((option, index) => (
              <li key={index}>{option}</li>
            ))}
          </ul>
        </div>
      )}
      {!compact && decision.files.length > 0 && (
        <p className={styles.files}>
          What it changed:{" "}
          {decision.files.map((file) => (
            <Link
              key={file}
              to={paths.session(decision.root_id, "edits")}
              className={styles.file}
            >
              {file}
            </Link>
          ))}
        </p>
      )}
      {(canKeep || canChange) && !changing && (
        <div className={styles.actions}>
          {canKeep && (
            <button
              type="button"
              className={styles.primary}
              disabled={busy !== undefined}
              onClick={() => void run("Keep", () => actions.keep(decision.id))}
            >
              Keep
            </button>
          )}
          {canChange && (
            <button
              type="button"
              className={canKeep ? styles.secondary : styles.link}
              disabled={busy !== undefined}
              onClick={() => setChanging(true)}
            >
              {chatId ? "Revise…" : "Change…"}
            </button>
          )}
        </div>
      )}
      {changing && (
        <TextForm
          label="What should change?"
          placeholder="Tell the lead what to do instead…"
          submit={chatId ? "Revise" : "Send change"}
          busy={busy !== undefined}
          onCancel={() => setChanging(false)}
          onSend={async (instruction) => {
            const done = await run("Change", () =>
              actions.change(decision.id, instruction),
            );
            if (done) setChanging(false);
            return done;
          }}
        />
      )}
      {!compact && chatId && (
        <Fold
          summary={<span className={styles.label}>Chat</span>}
          open={chatShown}
          onToggle={setChatShown}
        >
          <ChatThread sessionId={chatId} />
        </Fold>
      )}
      {!compact && canChange && (
        <TextForm
          label="Chat about this decision"
          placeholder={open ? "Ask about this decision…" : "Ask or comment…"}
          submit="Send"
          busy={busy !== undefined}
          onSend={(content) =>
            run("Message", async () => {
              const sent = await actions.chat(decision.id, content);
              if (sent.chat_session_id) setOpenedChat(sent.chat_session_id);
              setChatShown(true);
            })
          }
        />
      )}
      {error && (
        <p role="alert" className={styles.error}>
          {error}
        </p>
      )}
    </article>
  );
}

/** The chat about a decision, inline in its card, kept current by the chat
 * session's crew stream. */
function ChatThread({ sessionId }: { sessionId: string }) {
  const { crew, live } = useCrew(sessionId);
  const agent = crew?.members.find((member) => member.id === crew.root_id);
  return (
    <section aria-label="Chat" className={styles.chat}>
      {crew && <Thread crew={crew} live={live} memberId={crew.root_id} />}
      {agent?.status.state === "working" && !live[agent.id] && (
        <p className={styles.working}>
          {agent.name} is {agent.status.word}…
        </p>
      )}
    </section>
  );
}

function metaText(decision: Decision, now: number, author?: string): string {
  const who = author ? `${author} decided` : "Decided";
  const made =
    decision.made === "alone" ? `${who} without you` : `${who} with you`;
  const state =
    decision.made === "alone" && decision.state === "kept"
      ? " · you kept it"
      : decision.state === "changed"
        ? " · you changed it"
        : "";
  return `${made}${state} · ${ago(now - decision.created_at_ms)}`;
}

/** One line of text the reader sends. The text clears once it is sent. */
export function TextForm({
  label,
  placeholder,
  submit,
  busy,
  onSend,
  onCancel,
}: {
  label: string;
  placeholder: string;
  submit: string;
  busy: boolean;
  onSend: (text: string) => Promise<boolean>;
  onCancel?: () => void;
}) {
  const [text, setText] = useState("");
  const id = useId();

  async function send(event: FormEvent) {
    event.preventDefault();
    if (busy || text.trim() === "") return;
    if (await onSend(text.trim())) setText("");
  }

  return (
    <form
      aria-label={label}
      className={styles.form}
      onSubmit={(event) => void send(event)}
    >
      <label htmlFor={id} className="visually-hidden">
        {label}
      </label>
      <input
        id={id}
        type="text"
        placeholder={placeholder}
        value={text}
        onChange={(event) => setText(event.target.value)}
      />
      <button
        type="submit"
        className={styles.primary}
        disabled={busy || text.trim() === ""}
      >
        {submit}
      </button>
      {onCancel && (
        <button type="button" className={styles.link} onClick={onCancel}>
          Cancel
        </button>
      )}
    </form>
  );
}
