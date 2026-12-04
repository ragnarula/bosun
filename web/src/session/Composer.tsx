import { useId, useState, type FormEvent } from "react";
import type { CrewView, Question, ReaderAnswer } from "../api/types";
import { Markdown } from "../markdown/Markdown";
import { useApi } from "../platform/context";
import { failureText, sessionActions } from "./actions";
import styles from "./Composer.module.css";
import { openQuestion, type QuestionItem } from "./openQuestion";
import { PartCount, RecommendedMark } from "./QuestionParts";

/** Where the reader writes to the lead. While the lead asks the reader a
 * question, it is the question with its options. `onSend` runs as the reader
 * sends a message or an answer. */
export function Composer({
  crew,
  onSend,
}: {
  crew: CrewView;
  onSend?: () => void;
}) {
  const question = openQuestion(crew);
  // The stream closes the question a moment after the answer is sent; until
  // then the card stays closed for the question already answered.
  const [answered, setAnswered] = useState<string>();
  if (question && question.id !== answered) {
    return (
      <QuestionCard
        key={question.id}
        crew={crew}
        question={question}
        onSend={onSend}
        onDone={() => setAnswered(question.id)}
      />
    );
  }
  return <MessageBox rootId={crew.root_id} onSend={onSend} />;
}

function MessageBox({
  rootId,
  onSend,
}: {
  rootId: string;
  onSend?: () => void;
}) {
  const api = useApi();
  const [text, setText] = useState("");
  const [sending, setSending] = useState(false);
  const [error, setError] = useState<string>();

  async function submit(event: FormEvent) {
    event.preventDefault();
    if (sending || text.trim() === "") return;
    onSend?.();
    setSending(true);
    setError(undefined);
    try {
      await sessionActions(api, rootId).send(text);
      setText("");
    } catch (failure) {
      setError(failureText(failure));
    } finally {
      setSending(false);
    }
  }

  return (
    <form className={styles.box} onSubmit={(event) => void submit(event)}>
      {error && (
        <p role="alert" className={styles.error}>
          {error}
        </p>
      )}
      <div className={styles.row}>
        <label className={styles.field}>
          <span className="visually-hidden">Message the lead</span>
          <textarea
            rows={1}
            placeholder="Message the lead…"
            value={text}
            onChange={(event) => setText(event.target.value)}
            onKeyDown={(event) => {
              if (event.key === "Enter" && (event.metaKey || event.ctrlKey)) {
                void submit(event);
              }
            }}
          />
        </label>
        <button
          type="submit"
          className={styles.primary}
          disabled={sending || text.trim() === ""}
        >
          Send
        </button>
      </div>
    </form>
  );
}

const LETTERS = "ABCDEFGHIJKLMNOPQRSTUVWXYZ";

/** The reader's choice for one part: an option by its index, or their own
 * words, which win over an option. */
interface Choice {
  option?: number;
  text: string;
}

function readerAnswer(choice: Choice, question: number): ReaderAnswer | null {
  if (choice.text.trim() !== "") return { question, text: choice.text };
  if (choice.option !== undefined) return { question, option: choice.option };
  return null;
}

function QuestionCard({
  crew,
  question,
  onSend,
  onDone,
}: {
  crew: CrewView;
  question: QuestionItem;
  onSend?: () => void;
  onDone: () => void;
}) {
  const api = useApi();
  const parts = question.questions;
  const [choices, setChoices] = useState<Choice[]>(() =>
    parts.map(() => ({ text: "" })),
  );
  const [sending, setSending] = useState(false);
  const [error, setError] = useState<string>();
  const origin = crew.question?.origin ?? question.author;
  const asker =
    crew.members.find((member) => member.id === origin)?.name ?? origin;
  const answers = choices.map(readerAnswer);
  const answered = answers.filter((answer) => answer !== null).length;
  const complete = answered === parts.length;

  function choose(index: number, choice: Choice) {
    setChoices((current) =>
      current.map((each, at) => (at === index ? choice : each)),
    );
  }

  async function act(action: () => Promise<void>) {
    setSending(true);
    setError(undefined);
    try {
      await action();
      onDone();
    } catch (failure) {
      setError(failureText(failure));
      setSending(false);
    }
  }

  const actions = sessionActions(api, crew.root_id);
  return (
    <form
      aria-label={`Question from ${asker}`}
      className={styles.question}
      onSubmit={(event) => {
        event.preventDefault();
        if (complete) {
          onSend?.();
          void act(() =>
            actions.answer(answers.filter((answer) => answer !== null)),
          );
        }
      }}
    >
      <span className={styles.head}>
        {parts.length > 1
          ? `${asker} asks ${parts.length} questions`
          : `${asker} asks you`}
      </span>
      {parts.map((part, index) => (
        <QuestionPart
          key={index}
          name={`question-${question.id}-${index}`}
          part={part}
          index={index}
          total={parts.length}
          choice={choices[index] ?? { text: "" }}
          onChoose={(choice) => choose(index, choice)}
        />
      ))}
      {error && (
        <p role="alert" className={styles.error}>
          {error}
        </p>
      )}
      <div className={styles.row}>
        <button
          type="submit"
          className={styles.primary}
          disabled={sending || !complete}
        >
          {parts.length > 1 ? "Send answers" : "Send answer"}
        </button>
        <span className={styles.progress}>
          {parts.length > 1 && `${answered} of ${parts.length} answered`}
        </span>
        <button
          type="button"
          className={styles.quiet}
          disabled={sending}
          onClick={() => void act(actions.reject)}
        >
          Dismiss
        </button>
      </div>
    </form>
  );
}

function QuestionPart({
  name,
  part,
  index,
  total,
  choice,
  onChoose,
}: {
  name: string;
  part: Question;
  index: number;
  total: number;
  choice: Choice;
  onChoose: (choice: Choice) => void;
}) {
  const messageId = useId();
  const ownWords = choice.text.trim() !== "";
  return (
    <fieldset className={styles.fieldset} aria-labelledby={messageId}>
      {/* A legend holds no block content, and the question is Markdown. */}
      <div id={messageId} className={styles.legend}>
        <PartCount index={index} total={total} />
        <Markdown text={part.message} />
      </div>
      {part.options.map((option, optionIndex) => (
        <div key={optionIndex} className={styles.option}>
          <label className={styles.optionLabel}>
            <input
              type="radio"
              name={name}
              value={optionIndex}
              checked={choice.option === optionIndex && !ownWords}
              onChange={() => onChoose({ option: optionIndex, text: "" })}
              className="visually-hidden"
            />
            <span aria-hidden="true" className={styles.letter}>
              {LETTERS[optionIndex] ?? "•"}
            </span>
            <span>
              {option.label}
              {option.recommended && <RecommendedMark />}
            </span>
          </label>
          {option.detail && (
            <details className={styles.detail}>
              <summary>More context</summary>
              <Markdown text={option.detail} />
            </details>
          )}
        </div>
      ))}
      <label className={styles.other}>
        <span className={styles.otherLabel}>
          {part.options.length > 0
            ? "Other: answer in your own words"
            : "Your answer"}
        </span>
        <textarea
          rows={2}
          placeholder="Type an answer…"
          value={choice.text}
          onChange={(event) =>
            onChoose({ option: choice.option, text: event.target.value })
          }
        />
      </label>
    </fieldset>
  );
}
