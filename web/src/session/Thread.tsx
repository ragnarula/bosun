import { useMemo, type ReactNode } from "react";
import type { CrewView, Item, Party } from "../api/types";
import { useNow } from "../data/useNow";
import { SetupKeysLink } from "../setup/SetupKeysLink";
import { Markdown } from "../markdown/Markdown";
import { StatusDot } from "../shell/StatusDot";
import { DecisionCard } from "./DecisionCard";
import { Fold } from "./Fold";
import { PartCount, RecommendedMark } from "./QuestionParts";
import styles from "./Thread.module.css";
import {
  count,
  threadBlocks,
  workSummary,
  type Subagent,
  type ThreadBlock,
} from "./threadBlocks";

type ItemOf<T extends Item["type"]> = Extract<Item, { type: T }>;

/** The thread of member `memberId`: its messages, its work folded, and its
 * live paragraph while it writes. The item `hiddenId` names is drawn
 * elsewhere, such as an open question the composer shows. */
export function Thread({
  crew,
  live,
  memberId,
  hiddenId,
}: {
  crew: CrewView;
  live: Record<string, string>;
  memberId: string;
  hiddenId?: string;
}) {
  const blocks = useMemo(() => threadBlocks(crew, memberId), [crew, memberId]);
  const liveText = live[memberId];
  return (
    <div className={styles.thread}>
      {blocks.map((block) =>
        block.kind === "item" && block.item.id === hiddenId ? null : (
          <Block
            key={block.kind === "work" ? `work-${block.id}` : block.item.id}
            crew={crew}
            memberId={memberId}
            block={block}
          />
        ),
      )}
      {liveText && (
        <Post crew={crew} author={memberId}>
          <Markdown text={liveText} live />
        </Post>
      )}
    </div>
  );
}

function nameOf(crew: CrewView, id: string): string {
  return crew.members.find((member) => member.id === id)?.name ?? id;
}

function partyName(crew: CrewView, party: Party | undefined): string {
  if (party === undefined || party.kind === "you") return "You";
  return party.kind === "member" ? nameOf(crew, party.id) : party.name;
}

function Block({
  crew,
  memberId,
  block,
}: {
  crew: CrewView;
  memberId: string;
  block: ThreadBlock;
}) {
  if (block.kind === "work") {
    return (
      <Fold summary={workSummary(block)}>
        {block.items.map((item) =>
          item.type === "order" ? (
            <SubagentFold
              key={item.id}
              crew={crew}
              subagent={
                block.subagents.find((each) => each.order.id === item.id) ?? {
                  order: item,
                  work: [],
                  toolCalls: 0,
                }
              }
            />
          ) : (
            <WorkLine key={item.id} item={item} />
          ),
        )}
      </Fold>
    );
  }
  const item = block.item;
  switch (item.type) {
    case "received":
      if (memberId === crew.root_id) {
        return <div className={styles.you}>{item.text}</div>;
      }
      return (
        <Post crew={crew} author={parentOf(crew, memberId)}>
          <Markdown text={item.text} />
        </Post>
      );
    case "text":
      return (
        <Post crew={crew} author={item.author}>
          <Markdown text={item.text} />
        </Post>
      );
    case "question":
      return <Question crew={crew} item={item} />;
    case "report":
      return (
        <Fold
          summary={
            <span className={styles.foldText}>
              <b>{nameOf(crew, item.child)}</b> {REPORT_WORDS[item.kind]}:{" "}
              {firstLine(item.text)}
            </span>
          }
        >
          <Markdown text={item.text} />
        </Fold>
      );
    case "rejected":
      return <p className={styles.note}>You dismissed the question.</p>;
    case "cleared":
      return (
        <p className={styles.note}>
          {nameOf(crew, item.author)} cleared its context: {item.reason}
        </p>
      );
    case "error":
      return (
        <p role="alert" className={styles.note}>
          {item.text}
          {item.code === "provider_key_missing" && (
            <>
              {" "}
              <SetupKeysLink />
            </>
          )}
        </p>
      );
    // The question shows the reader's own answer, so only the decisions made
    // alone are drawn.
    case "decision":
      return item.decision.made === "alone" ? (
        <ThreadDecision crew={crew} item={item} />
      ) : null;
    default:
      return null;
  }
}

function ThreadDecision({
  crew,
  item,
}: {
  crew: CrewView;
  item: ItemOf<"decision">;
}) {
  const now = useNow(MINUTE_MS);
  return (
    <DecisionCard
      decision={item.decision}
      now={now}
      author={nameOf(crew, item.author)}
      compact
    />
  );
}

const MINUTE_MS = 60_000;

const REPORT_WORDS = { report: "reported", ask: "asked", failure: "failed" };

function parentOf(crew: CrewView, id: string): string {
  return crew.members.find((member) => member.id === id)?.parent_id ?? id;
}

function firstLine(text: string): string {
  return text.trim().split("\n", 1)[0] ?? "";
}

function Post({
  crew,
  author,
  children,
}: {
  crew: CrewView;
  author: string;
  children: ReactNode;
}) {
  const name = nameOf(crew, author);
  return (
    <div className={styles.post}>
      <span aria-hidden="true" className={styles.avatar}>
        {name.charAt(0).toUpperCase()}
      </span>
      <div className={styles.postBody}>
        <div className={styles.author}>{name}</div>
        {children}
      </div>
    </div>
  );
}

function Question({
  crew,
  item,
}: {
  crew: CrewView;
  item: ItemOf<"question">;
}) {
  return (
    <div className={styles.question}>
      <div className={styles.questionHead}>
        {nameOf(crew, item.author)} asks {partyName(crew, item.to)}
      </div>
      {item.questions.map((question, index) => (
        <div key={index} className={styles.part}>
          <PartCount index={index} total={item.questions.length} />
          <Markdown text={question.message} />
          {question.options.length > 0 && (
            <ul className={styles.options}>
              {question.options.map((option, optionIndex) => (
                <li key={optionIndex}>
                  {option.label}
                  {option.recommended && <RecommendedMark />}
                </li>
              ))}
            </ul>
          )}
          {item.answers[index] != null && (
            <div className={styles.answer}>Answer: {item.answers[index]}</div>
          )}
        </div>
      ))}
      {item.answer != null && item.answers.length === 0 && (
        <div className={styles.answer}>Answer: {item.answer}</div>
      )}
    </div>
  );
}

function SubagentFold({
  crew,
  subagent,
}: {
  crew: CrewView;
  subagent: Subagent;
}) {
  const { order, work, toolCalls } = subagent;
  const child = crew.members.find((member) => member.id === order.child);
  const name = child?.name ?? order.persona ?? "Subagent";
  const note = [
    toolCalls > 0 && count(toolCalls, "tool call"),
    order.outcome && OUTCOME_WORDS[order.outcome],
  ]
    .filter(Boolean)
    .join(" · ");
  return (
    <Fold
      summary={
        <>
          {child && <StatusDot state={child.status.state} />}
          <b>{name}</b>
          <span className={styles.foldNote}>{note}</span>
        </>
      }
    >
      <Markdown text={order.text} />
      {work.map((item) =>
        item.type === "tools" || item.type === "diff" ? (
          <WorkLine key={item.id} item={item} />
        ) : null,
      )}
    </Fold>
  );
}

const OUTCOME_WORDS = { done: "done", asked: "asked", failed: "failed" };

function WorkLine({ item }: { item: ItemOf<"tools" | "diff"> }) {
  if (item.type === "tools") {
    return (
      <Fold summary={<span className={styles.foldText}>{item.text}</span>}>
        <ul className={styles.calls}>
          {item.calls.map((call, index) => (
            <li key={index}>
              {call.name}
              {call.target && (
                <span className={styles.target}> {call.target}</span>
              )}
            </li>
          ))}
          {item.more_calls > 0 && <li>and {item.more_calls} more</li>}
        </ul>
      </Fold>
    );
  }
  return (
    <Fold
      summary={
        <>
          <span className={styles.path}>{item.path}</span>
          {item.failed ? (
            <span className={styles.removed}>failed</span>
          ) : (
            item.added != null && (
              <span>
                <span className={styles.added}>+{item.added}</span>{" "}
                <span className={styles.removed}>−{item.removed ?? 0}</span>
              </span>
            )
          )}
        </>
      }
    >
      <pre className={styles.diff}>
        {item.diff.lines.map((line, index) => (
          <span
            key={index}
            className={line.added ? styles.added : styles.removed}
          >
            {line.added ? "+" : "−"}
            {line.text}
            {"\n"}
          </span>
        ))}
        {item.diff.more > 0 && `${count(item.diff.more, "more line")}\n`}
      </pre>
    </Fold>
  );
}
