# ADR: The model reads the time of each wake input and where its session works

**Date:** 2026-12-21
**Author:** Raghav

> Superseded in part by `2026-12-28-workspaces.md`: the system prompt says nothing about where a session works. The conversation's machines, workspaces and clones are listed at the end of the session context block, at each request.

## Context

The model reads its request and nothing else. Before this decision the request did not say the date, how much time had passed between inputs, which directory the session works in, the node's platform, or whether the working copy is a git repository. A model without the date assumes its training cutoff, which is wrong for versions, dependency ages and changelogs. A model without its directory or platform guesses paths and commands.

`2026-09-26-session-context-after-the-thread.md` requires the start of the request to stay the same from one request to the next, so the provider can cache it. The system prompt is the start of the request. `2026-09-03-agent-tree.md` keeps the contents of repository files on the node, so the control plane learns about the working copy only through the node's executor.

## Decision Drivers

- The provider's cached prefix must hold: nothing that changes during a session may enter the system prompt or change a message already sent.
- The model must see the current date, and when each input arrived.
- Each token sent on every request costs on every request for the rest of the session.
- A node older than the control plane must keep working.

## Options Considered

- **The date in the system prompt.** Rejected: the date changes once a day, and each change makes the provider read the whole thread again at full price.
- **The date in the session context block.** Rejected: the block would be present on every request. The block joins the last message, so the previous request's last message would then differ, and the provider would read it again at full price on every request, also in sessions that have no todos and no children today and are fully cached. It also tells the model only the date, not when each input arrived.
- **A time on every message.** Rejected: tool results arrive many to a turn, seconds apart, so their times say almost nothing, and each costs tokens on every later request. A time on the model's own messages invites the model to write times itself.
- **A time on each wake input, taken from the stored row (chosen).** A user's message and a child's event open with the minute they were written, such as `[2026-12-21 14:03 UTC]`. The time is stored with the row, so the message is the same on every request.
- **The environment through a new executor call.** Rejected: the loop already makes the `repo_standards` presence call once per session, and a second call would add a round trip and a second failure path for facts that hold for the whole session.
- **The environment in the `repo_standards` answer (chosen).** The answer is a JSON object, so new fields reach a newer control plane and an older one ignores them.

## Decision

`messages.created_at_ms` holds the time each message row was written (migration `0007_message_times_and_effort.sql`). Rows from before it hold NULL. A fork and a decision chat copy the time of each row they copy, so a copied thread keeps the times its inputs arrived.

Before each request, the loop reads the times of the window's wake inputs with `TeamStore::message_times` and `stamp_wake_inputs` in `crates/bosun-agent/src/prompt.rs` opens each one's text with the time in UTC to the minute (`bosun_common::time::utc_minute`). A wake input is a `Text` block from the user role or a `ChildEvent`. Tool results, the model's own messages and rows without a time carry none. The serializers do not change.

The executor's `repo_standards` answer carries `os`, `arch` and `git` beside `present`. `WorkingCopyFacts` in `crates/bosun-agent/src/standards.rs` reads them, each optional. `system_prompt` adds one line after the persona role, built from the session's `dir` and `node` and those facts: `Working directory: /work/s1 on node egadd (linux, x86_64, git repository).` A fact the node did not send is left out, and a session without a directory gets no line.

The harness contract says that the harness writes the bracketed labels and the times, and that the user did not write them.

## Consequences

- The model knows the date and the time between inputs without a cache cost.
- Each wake input costs about ten more tokens on every later request.
- The loop reads the store once more before each request. The query reads only the window's wake inputs by id.
- A session that is running when this ships misses the cache once: its stored inputs now serialize with a time.
- A long run of tool calls across midnight shows no new date until the next wake input.
- The scripted provider in the loop's tests records each request with the times taken off, so those tests compare the text they wrote. One test checks the times as sent.
- A node older than this decision gives a line without platform or git facts until it is updated.

## Revisit When

- A provider supports explicit cache breakpoints that Bosun uses, so a date in the system prompt no longer costs the thread.
- The model needs the time within a turn, for example to judge how long a command ran.
- The model treats the times as part of what the user wrote.
