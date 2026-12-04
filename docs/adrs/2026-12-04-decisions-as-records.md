# ADR: Decisions are records an agent writes with a tool, and the reader's answers are decisions too

**Date:** 2026-12-04
**Author:** Raghav

> Superseded in part by `2026-12-04-decision-chat.md`: `POST /api/v1/decisions/{id}/messages` writes in the decision's own read-only chat, not in the root's thread, and a change after a chat sends the root the chat too.

## Context

Agents make choices while they work: a library, a retry policy, where a check lives. Some they put to the reader with the `ask` tool (`2026-12-04-questions-with-several-parts.md`); most they make alone, and the only trace is the transcript. A reader who comes back later cannot find those choices without reading every turn, and cannot correct one without writing a message that says which choice they mean.

The design gives each session a Decisions view: every key decision of the tree with its reasons, the ones made without the reader marked as needing review, and for each one Keep, Change and a chat with the lead. Work's Since you left card counts the decisions made without the reader since the reader last left.

## Decision Drivers

- The reader sees the key decisions of a tree in one list, with why each was made and what else was looked at.
- The reader can keep a decision, or change it, and the lead learns which decision a change is about.
- Which decisions count is a matter of judgement that belongs to the persona and its skills, not to the control plane.
- Counts (open decisions per tree, decisions made alone since a time) are cheap to read on every Work poll.
- The crew stream shows a decision as it stands now, under the rule that each frame carries the complete current value.

## Options Considered

**1. An explicit `decide` tool that writes a record to a `decisions` table, with the reader's answers stored as decisions made with the reader. (chosen)**

**2. Derive decisions from the transcript.** A model would read each turn, or a set of rules would match tool calls and text, and write out the decisions it finds. Rejected: it costs a model call per turn or gives rules that guess, the result changes when the extraction changes, and the agent that made the choice is the only one that knows it was a choice and why. A record has to be stable for the reader to keep or change it, and a derived list is not.

**3. A decision as a message block in the transcript (`Block::Decision`).** Rejected: the model's thread is compacted and cleared, so a block can leave the window while its decision is still open, and counting open decisions across every tree would mean reading every transcript. A state that the reader changes later also does not fit a message, which the store treats as written once.

**4. Only the agent's own decisions count; answered questions stay in the thread.** Rejected: a question the reader answered is a decision the tree now depends on, made with the reader. Leaving it out would split the list in two places, and a later reader asking "why does it do this?" would have to know which of the two to look in. Storing it as made with the reader gives one list, and its state starts kept because the reader already chose.

**5. Let the control plane decide which choices need a record, for example every new dependency.** Rejected: the right set differs by project and by persona. The tool's description says what a record is for and leaves the choice to the persona's prompt and skills.

## Decision

- `decide` is a canonical tool, `{title, why, options_considered?, files?}`, run by the loop on the control plane and never sent to the node. A read-only session keeps it. `bosun_common::decision::parse_decide_args` checks it: a non-empty title of at most 200 characters, a non-empty `why` of at most 4000, and at most 20 entries in each list. A refused call is a tool error and records nothing. The call does not end the turn.
- The `decisions` table holds `id`, `root_id`, `session_id`, `title`, `why`, `options_considered`, `files`, `made` (`alone` or `with_reader`), `state` (`open`, `kept` or `changed`) and `created_at_ms`. A decision made alone starts `open`; one made with the reader starts `kept`.
- Each `Decision` carries the moves its state allows, from `DecisionState::can_become`: `needs_reader` (made alone and still open), `can_keep` and `can_change`. A client draws these and keeps no decision rules of its own.
- The store writes each record and an `Event::Decision` carrying the whole record in one transaction, on the session that made it. Each later state change appends the record again. The crew turns the first event into a `decision` item of that member and replaces the item's decision on each later event.
- `CrewView.decisions` holds the tree's decisions, newest first and at most 500, with `need_you`, `settled` (the ones that do not need the reader) and `made_alone`, counted by `bosun_common::decision::tree_decisions`. The crew reads them from the store when it is built and keeps them current from the decision events, and the stream sends a `decisions` frame with the whole value on each change. The open question is not a decision: `CrewView.question` holds it, and no decision count includes it.
- Where the store records the reader's answers on an ask, for the root's own question and for a passed-up one, it writes the decisions made with the reader in the same transaction: one per part when the reader answered part by part, else one for the whole ask. The title is the question's message, cut to 200 characters, `why` is the answer, and `options_considered` holds the options the question offered. The decision's `session_id` is the session whose ask block the reader answered.
- `GET /api/v1/sessions/{id}/decisions` answers the same value as `CrewView.decisions`. `PATCH /api/v1/decisions/{id}` with `{state: "kept"}` keeps one. `POST /api/v1/decisions/{id}/change` with `{instruction}` sets `changed` and gives the tree's root a message that names the decision and gives the instruction; the store writes the state, its event and the root's message in one transaction, and the handler then wakes the root. `POST /api/v1/decisions/{id}/messages` with `{content}` writes in the decision's chat (`2026-12-04-decision-chat.md`). A decision made with the reader can be changed too. Open becomes kept or changed, kept becomes changed; any other move is `decision_state_invalid`, and an unknown id is `decision_not_found`.
- `TreeCard.open_decisions` is each tree's `need_you` from `tree_decisions`, and `SinceYouLeft.decisions_alone` counts the decisions made alone after `seen_at_ms`.

## Consequences

- The reader reviews a tree's choices in one list and corrects one without naming it in their own words.
- A decision is only as complete as the agent's use of the tool. An agent whose persona never calls `decide` leaves the list holding only the reader's answers. A persona with an explicit `allowed_tools` list must name `decide` to have it.
- Changing a decision does not undo anything: the lead receives the instruction and does the work again in a normal turn. The record says the reader changed it, not that the change is done.
- A plain message sent to the root's own open question without `answers` records no decision, because the store does not record it as an answer.
- A record and its events stay after the transcript is compacted or cleared, and go when the session or its tree is removed.

## Revisit When

- Readers need to see a decision's history of changes, not only its state now.
- Agents record too many or too few decisions in practice, and a rule on the control plane would do better than the persona's judgement.
- A parent agent needs to keep or change a child's decision without the reader.
