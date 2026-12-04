# ADR: A question has several parts, and the reader answers each part

**Date:** 2026-12-04
**Author:** Raghav

## Context

An agent asks with the `ask` tool. The question ends the agent's turn. At the root it reaches the reader; in a child it reaches the parent, which answers, denies or passes it up with `ask` and the child's id (`2026-10-10-reader-talks-to-the-lead.md`). An answer to a passed-up question routes to the session that first asked it, and the store records the answer on the surfaced `Ask` block with an "answered ask" event.

Before this decision a question was one `message` with plain string `options`. The model could not say why an option matters or which option it would pick, and it asked one thing per turn. The design shows one card with several questions, each option with its reasons behind "More context" and one option marked "Recommended".

## Decision Drivers

- Several questions in one turn, each with its own answer.
- Each option says what it costs and gives, and the agent can recommend one.
- Transcripts and stored asks from earlier releases still read.
- The model that asked receives every answer in words it reads without a parser.
- A passed-up question keeps its parts on its way to the reader.

## Options Considered

**1. `questions: [{message, options: [{label, detail?, recommended?}]}]`; the reader answers each part by index; the asking session receives one text. (chosen)**

**2. Keep one question per ask and let the agent ask again.** Rejected: each question costs a turn and a notification, and the reader cannot see how the questions depend on each other.

**3. Answer an option by its label.** Rejected: two options may share a label, and a label can hold any text. An index is unambiguous, and the server turns it into the label.

**4. Deliver the answers to the asking model as structured data.** Rejected: the model reads an answer as a user message. A list of each question with its answer is as clear to it, and the path for a parent's free-text answer stays the same.

**5. Let the passing parent re-type the child's questions.** Rejected: the parent's model would have to copy every label, detail and recommendation, and it could change them. A pass-up that names only the child copies the child's questions.

## Decision

- The `ask` tool takes `{questions: [{message, options: [{label, detail?, recommended?}]}], child_id?}`: at most 5 questions, at most 8 options each, a non-empty message and label, and at most one recommended option per question. The old `{message, options: string[]}` reads as one question. `bosun_common::ask::parse_ask_args` checks the arguments; a refused call is a tool error and asks nothing.
- `Block::Ask` holds an `Ask`: the questions, `answer` (the text the asking session received), `answers` (the reader's answer to each part, when the reader answered them one by one), `child_id` and `origin`. A stored ask with `message` and plain `options` reads as one question.
- `ask` with only `child_id` passes up the child's questions, read from the child's newest `Ask` block. The child's ask event to its parent carries the questions with their options as text, so the parent's model can read them.
- `POST /api/v1/sessions/{id}/messages` takes `answers: [{question, option?, text?}]`, indexes from 0, one per question. A missing answer is `answers_incomplete`; an unknown question or option, a repeated question, or both an option and a text is `answers_invalid`; no open question is `no_question_on_screen`. One question delivers its answer alone; several deliver each question followed by "Answer: …". A plain `content` still answers.
- The store records `answers` on the ask with the "answered ask" event: for a passed-up question when it routes the answer, and for the root's own question after it appends the answer's text to the root's thread.
- The crew's `question` item and its open question carry the questions. The question card answers every part before it sends.

## Consequences

- One card and one notification hold several decisions, with the agent's reasons and its pick.
- The answer text a model receives depends on the number of parts: one part gives the bare answer, as before.
- The root's own answered ask holds its answer twice in the store: on the block and as the following user message. The model reads the block's answer only for a passed-up question, so it reads each answer once.
- A parent answers a child's question in free text with `message_child`. Only the reader answers part by part.

## Revisit When

- A parent model needs to answer a child's parts one by one.
- Readers need to answer some parts now and the rest later.
