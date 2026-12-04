import { useState } from "react";
import { Link } from "react-router";
import type { CrewView } from "../api/types";
import { useNow } from "../data/useNow";
import { Markdown } from "../markdown/Markdown";
import { paths } from "../routes";
import { DecisionCard } from "./DecisionCard";
import { shownDecisions, type DecisionFilter } from "./decisions";
import styles from "./DecisionsView.module.css";
import { openQuestion } from "./openQuestion";
import { count } from "./threadBlocks";

const MINUTE_MS = 60_000;

const FILTERS: { filter: DecisionFilter; label: string }[] = [
  { filter: "all", label: "All" },
  { filter: "need_you", label: "Need you" },
  { filter: "alone", label: "Without you" },
  { filter: "with_reader", label: "With you" },
];

/** The tree's decisions from its crew: the open question first, on its own,
 * then the decisions that need the reader, then the settled ones. */
export function DecisionsView({ crew }: { crew: CrewView }) {
  const [filter, setFilter] = useState<DecisionFilter>("all");
  const now = useNow(MINUTE_MS);
  const question = openQuestion(crew);
  const rootId = crew.root_id;
  const { decisions, need_you, made_alone } = crew.decisions;
  const { open, settled } = shownDecisions(decisions, filter);
  const showQuestion =
    question !== undefined && (filter === "all" || filter === "need_you");

  return (
    <section aria-label="Decisions" className={styles.view}>
      <Link to={paths.session(rootId)} className={styles.back}>
        ‹ Transcript
      </Link>
      <h2 className={styles.heading}>Decisions</h2>
      <div className={styles.bar}>
        <p className={styles.summary}>
          <b>{count(decisions.length, "decision")}</b> ·{" "}
          <span className={styles.needYou}>{need_you} need you</span> ·{" "}
          {made_alone} made without you
        </p>
        <div role="group" aria-label="Show" className={styles.filters}>
          {FILTERS.map(({ filter: each, label }) => (
            <button
              key={each}
              type="button"
              aria-pressed={filter === each}
              onClick={() => setFilter(each)}
            >
              {label}
            </button>
          ))}
        </div>
      </div>

      {showQuestion && (
        <article aria-label="Open question" className={styles.question}>
          <div className={styles.meta}>
            <span aria-hidden="true" className={styles.dot} />
            The lead asks you
          </div>
          {question.questions.map((part, index) => (
            <div key={index} className={styles.questionText}>
              <Markdown text={part.message} />
            </div>
          ))}
          <Link to={paths.session(rootId)} className={styles.answer}>
            Answer in the session
          </Link>
        </article>
      )}
      {open.map((decision) => (
        <DecisionCard key={decision.id} decision={decision} now={now} />
      ))}
      {!showQuestion && open.length === 0 && settled.length === 0 && (
        <p className={styles.note}>No decisions here yet.</p>
      )}
      {settled.length > 0 && (
        <>
          <h3 className={styles.settled}>Settled</h3>
          {settled.map((decision) => (
            <DecisionCard key={decision.id} decision={decision} now={now} />
          ))}
        </>
      )}
    </section>
  );
}
