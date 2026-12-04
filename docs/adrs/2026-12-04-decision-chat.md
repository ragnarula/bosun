# ADR: A chat about a decision is a read-only session cut at the decision

**Date:** 2026-12-04
**Author:** Raghav

## Context

`2026-12-04-decisions-as-records.md` gives every key decision of a tree a record the reader can keep or change. Each decision's card also had a chat box: `POST /api/v1/decisions/{id}/messages` appended a message that named the decision to the root's own thread and woke the root. A question about a decision therefore became a turn of the lead's work. The lead read it in the middle of whatever it was doing, the answer landed in the lead's transcript and not on the card, and the agent that made the decision may have been a subagent, so the lead could only guess at its reasons.

The store already copies a session's window into a new session (`2026-09-27-fork-session.md`), a child already runs as a session of its own in its parent's working copy (`2026-09-03-agent-tree.md`), and the executor already refuses every writing tool for a read-only session (`2026-08-30-executor-per-session.md`). The `decide` tool's call is a row of the maker's thread, written before the call runs, and the answer that makes a decision with the reader is recorded on the ask block's row.

## Decision Drivers

- The reader asks about a decision and reads the answer on the decision's card, without moving to the transcript.
- The agent that answers knows the reasons the maker had when it decided, and nothing the maker did after.
- A chat changes nothing: no file, no session, no decision, and no turn of the tree's work.
- The lead hears about the chat only when the reader asks for a change, and then has the whole context in one message.
- The decision rules stay on the control plane, and the front end reuses the session routes it already reads.

## Options Considered

**1. A read-only session of its own, with the maker's thread cut at the decision, that the decision names. (chosen)**

**2. Keep the chat in the root's thread.** Rejected: the drivers above are what this did not do. The root's model reads the reader's question as an instruction in the middle of its work, its answer is part of the lead's transcript, and the lead answers for a subagent's decision from that subagent's report only.

**3. A chat in the maker's own thread.** Rejected: the maker is often running or stopped, and a child is watch-only (`2026-10-10-reader-talks-to-the-lead.md`). A turn about a decision in its thread would also enter its window and its summary, and could change files.

**4. A fork with `POST /api/v1/sessions/{id}/fork`.** Rejected: a fork copies the whole window up to now, clones a new working copy, keeps the maker's write permission and becomes a tree in Work. The chat needs the thread up to the decision, the working copy as it is, no writing, and no place in Work.

**5. A one-shot model call with no session.** Rejected: it would need its own transcript store, stream and tool loop, where a session already has all three, and it could not read the files the decision names.

**6. Copy the maker's window as it stood when the decision was made, through later compactions and clears.** Rejected: a compaction archives a prefix of the rows and writes its summary as a new row, and the store does not record which prefix each compaction archived, so the past window cannot be rebuilt exactly. The chat copies the window as it stands now, which is exact unless the maker compacted or cleared after the decision.

## Decision

- `decisions` has two more columns. `at_message_id` is the row of the maker's thread the decision was made at: the `decide` call's own row, found by the call's id, or the ask block's row when the reader's answer makes it. A message another writer appends while the call runs comes after the cut. `chat_session_id` names the chat. `Decision.chat_session_id` carries it to the client.
- `POST /api/v1/decisions/{id}/messages` with `{content}` writes in the decision's chat. The first message opens the chat: the node starts a read-only executor for a new session in the maker's working copy (`NodeCommand::Start` with the maker's directory, so the node's browse roots must cover that directory, as they must for a child placed in its parent's copy), and `Store::open_decision_chat` writes, in one transaction, the chat's row, the maker's window cut by `bosun_common::decision::chat_window`, the tool-call rows those messages name, the chat's instructions from `chat_instructions`, the reader's message, the chat's id on the decision and the decision's event. Then the chat's loop starts and wakes. A decision has at most one chat: the transaction refuses a second one, and a first message that lost that race goes to the chat that won. Every path that started an executor for a chat that does not exist asks the node to stop it: a refused open, a node that timed out, and a node that answered without a directory. Later messages go to the same chat and wake it.
- `chat_window` keeps the maker's active rows up to `at_message_id`, the results of the calls among them, and no call without a result. A decision recorded before the column has no cut, and its chat copies the whole window less any call without a result.
- The copied rows and the instructions are written with no events, so the chat's own events, and its crew stream, start with the reader's first message. The chat's model reads every row.
- The chat runs as a root of its own: no parent, its own id as `owner_id`, the maker's node, model and persona, permission `read_only`, no MCP servers, and the maker's allowed tools narrowed to `DECISION_CHAT_TOOLS` (`file_read`, `grep`, `glob`, `history_read`, `webfetch`, `skill`). It cannot ask, decide, spawn or write.
- `Store::list_work_sessions` leaves out every session a decision names. The session list, the tree cards, Since you left, the node session counts and the push notifications read it, so a chat appears in none of them. Its tree has no other member, so it is in no crew.
- `POST /api/v1/decisions/{id}/change` calls `Store::change_decision`, which writes in one transaction the changed state, its event, the chat's `stopped` state and the root's message: the decision, the instruction, and the text lines of the chat, the newest `MAX_CHAT_CHARS` characters, less the loop's `ACTION_NUDGE`, which the reader did not write. The handler wakes the root, stops the chat's loop by the id the change returned, so a chat opened during the change ends too, and asks the node to stop the chat's executor. A failure there is logged: the change is already written. The loop stops only after the change is written, so a refused change leaves an open chat that still answers. The chat's rows stay, so its transcript stays readable. A message to a changed decision is `decision_changed`.
- Keeping a decision does not end its chat: a kept decision can still change, and the chat can still lead to that.
- `Store::remove_session` returns the chats about the decisions it deletes, and stopping a session removes those chats too, including one the reader opened while the stop waited for the nodes. Removing a chat clears `chat_session_id`.
- The front end reads the chat with `useCrew` on the chat's id and draws it with `Thread` inside the decision's card, with the chat box under it. The card's change action reads "Revise…" when the decision has a chat. Every chat is folded until the reader opens it or writes in it, because each open chat holds a stream, and a browser holds about six connections to one origin over HTTP/1.1.

## Consequences

- The reader asks and reads in one place, and the lead's thread holds no question it cannot answer well.
- The chat answers with the maker's knowledge at the decision, including a subagent's, not the lead's summary of it.
- A chat is a model call per message, plus the summary every idle root writes. Its cost counts in the global cost of Since you left, and in no tree's cost.
- The chat reads the working copy as it is now, not as it was at the decision. A file the tree changed since then reads in its new form.
- When the maker compacted or cleared its context after the decision, the chat copies only the rows of the current window that came before the decision, and may know less than the maker did. The instructions row still names the decision, its reasons and the other options.
- A chat that ends is a session row with no executor and a stopped state, kept until its tree is stopped.

## Revisit When

- Readers want to chat about a decision with the lead itself rather than with the agent that made it.
- Makers compact or clear often enough between a decision and its chat that the chat lacks the reasons; the store would then have to keep which rows each compaction archived.
- Several readers chat about one decision and each needs a chat of their own.
- A chat should be able to propose the change itself, which would need a tool that writes to the decision.
