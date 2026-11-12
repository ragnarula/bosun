# Sprint 016 — Client API

Before this sprint, a client that draws a crew rebuilds it from the store's raw event log. The terminal client reads `tree-events` and polls `GET /sessions` for names and states. It finds orders in `spawn` and `message_child` tool calls, reads each child's id from a tool result's JSON, walks `parent_id` to find who asked a question, turns loop phases into a caption, and keeps a live paragraph from deltas. The pane does the same work again in JavaScript, and also opens the root's `/events` for the session header. The rules live in `cmd/bosun/src/crew.rs` and again in `crates/bosun-control/src/ui/crew.js`, and the two copies already disagree in several places.

This sprint moves that work into the control plane. The control plane builds each session's crew and serves it as a resource, with one stream of typed changes. Each member carries its status ready to draw, and Home gets its cards from one route. The client routes move under one versioned prefix and follow one set of rules, the node routes get a prefix of their own, every error is JSON with a code, and the control plane serves a JSON Schema of what it sends. A client draws what it receives.

Status: **built**. S1 to S7 are done: the control plane builds each crew and serves it with its stream, both clients draw what they receive, Home reads one card per tree, the routes are under `/api/v1/` and `/node/v1/`, every error is JSON with a code, the control plane serves a JSON Schema, and the docs say so in `docs/adrs/2026-11-12-client-api.md`. Breaking changes are allowed everywhere: the client routes, the node routes and the stored data. Old routes are removed, not kept beside the new ones. Stored data is not migrated: stop every session before the upgrade, and install the release on every node by hand.

In this plan, **the crew** means what the control plane builds for one tree from the tree's events, session rows and files: its members, their thread items, the task list, the changed files and the open question.

## What the control plane already does

- **The crew rules exist in Rust, in the terminal client.** `cmd/bosun/src/crew.rs` holds the model (`Crew`, `Member`, `Entry`, `EntryKind`, `Order`, `TodoItem`, `FileChange`, `NowEdit`) and the reducer: `Crew::apply` takes one durable event and the session that wrote it, `Crew::apply_delta` takes the root's live text, and `crew_members`, `crew_word`, `activity_caption`, `flow` and `tree_order` derive the rest. The structs hold no terminal types, but the file imports ratatui, `StateWord::colour`, `OrderState::colour` and `task_bar` return `Color` or `Span`, and the reducer imports `bosun_control::api::USER_REJECTED_TEXT`.
- **The pane has its own copy, with different rules.** `crew.js` computes states in `crewState` and `stateWord`, captions in `activityCaption` and `memberCaption`, and avatar seeds in `avatarOf`. [The rules](#the-rules) lists where the two copies differ.
- **Before this sprint, members come from the session list, not from events.** `crew_members` builds them from the `SessionView`s of `GET /sessions`, and `Crew::set_members` replaces them on each poll. `map.rs` and `main.rs` also call `crew_members`.
- **One store query serves a tree.** `Store::scoped_events_after` and `Store::scoped_events_page` read events for `EventScope::Tree(root_id)` in `seq` order (`2026-10-08-one-stream-per-tree.md`). `Store::todos` reads the task list from the session row.
- **Each loop broadcasts its live output.** `state.loops.subscribe(id)` returns a `broadcast::Receiver<String>` that carries the model's text and also streamed tool output and MCP progress. It returns `None` before the loop starts. `tree-events` subscribes to the root's only.
- **Home groups trees in the pane.** `treeGroup` in `session-list.js` puts a tree in Needs you when the root asks, in Working when any member is running or creating, and in Idle otherwise. `push::tree_states` computes only `asking` and `tasks_complete`, for notifications.
- **Before this sprint, the clients read two or three streams for one session.** The terminal client reads `tree-events?after=0` and polls `GET /sessions`. The pane reads `tree-events?tail=300`, the root's `/events` for the header and the activity console, each open child's `/events` for its Log, and polls `GET /sessions`. The Projects tab and `activity.js` read the pane's session list.
- **Errors are plain text.** `ApiError::into_response` returns a status and a text body, `McpOAuth` internal errors return no body, and axum's extractor rejections and the router's fallback return their own text.

## Confirmed decisions

### The rules

The control plane uses one set of rules, and both clients draw its result. Where the two copies disagree today, the pane's rule wins, because it is the newer one and it follows `2026-10-10-reader-talks-to-the-lead.md`. The terminal client's output changes to match.

| Fact | Terminal client today | Pane today | The rule |
|---|---|---|---|
| A member stopped by the reader's interrupt | stopped | ready, or done for a child | ready, or done for a child |
| A member interrupted by a crash | stopped | stopped | stopped |
| A root with nothing to do | idle | ready | ready |
| A child with an open question to its parent | needs you | waiting | waiting |
| The leaf of the root's surfaced question | asks you | asks you | asks you |
| The root asking its own question | needs you | needs you | needs you |
| `file_write` | editing | writing | writing |
| `glob` | searching for | looking for | looking for |
| `todowrite`, `history_read` | running todowrite, running history_read | updating tasks, reading history | updating tasks, reading history |
| A tool with no verb | running X | using X | using X |
| Compaction | compacting | tidying its notes | tidying its notes |
| The root passing on a child's question | — | passed a question from X to you | passed a question from X to you |
| A member waiting on the reader's answer | — | waiting for your answer | waiting for your answer |
| Two members of one persona | Builder, Builder 2 | Builder 1, Builder 2 | Builder 1, Builder 2 |
| A child's avatar seed | the persona's seed | the child's session id | the child's session id |
| A folded line of tool calls | read 3 files, ran npm test once | read 3 files · ran 2 commands, a tap lists the calls | read 3 files · ran 2 commands, with each call's name and target |

### Members

Each member is:

| Field | Meaning |
|---|---|
| `id`, `parent_id` | The session and the session that spawned it |
| `persona`, `name` | The persona, and its display name from [the rules](#the-rules) |
| `avatar` | `{seed, picture_url}`: the root's persona seed or the child's session id, and the persona's uploaded picture URL or `null` |
| `node`, `dir` | Where the session works |
| `model`, `permission` | As on the session row |
| `summary` | The session's one-line summary, or `null` |
| `brief` | The first line of the session's prompt, cut to 60 characters, for a member with no summary |
| `cost` | The summed cost of its model calls |
| `created_at_secs` | When the session was created |
| `session_state`, `interrupt_cause` | The session's raw state and why it was interrupted, for controls such as Stop |
| `status` | `{state, word, caption, since_ms}`, ready to draw |
| `latest` | `{kind, text}`: the newest order the member received or report it sent, and for the root the reader's newest message, its first line cut to 120 characters; or `null` |

- `status.state` is one of `needs_you`, `working`, `waiting` or `idle`, which picks the ring and the colour, or `stopped` for a crash.
- `status.word` is the state pill's text: "needs you", "asks you", "working", "waiting", "stopped", "done" or "ready".
- `status.caption` is the line under the name: what the member does now, from [the rules](#the-rules). For a working member it is the caption of its newest activity, for example "editing main.rs", "thinking" or "tidying its notes". A `message_child` caption names the child by its member name, for example "messaging Builder 1", and by its short id when the crew does not list it.
- A child that waits for its parent's answer has the caption "waiting for its parent's answer".
- `status.since_ms` is the `at_ms` of the member's newest activity, for an elapsed counter. It is `null` when the member has none.
- One pure function, `bosun_common::crew::member_status(session, overview, question, live_children, names)`, computes `status`. `question` is the route of the question the root passed to the reader, `{path, leaf_name}`: `path` lists the members from the leaf to the root. The members between the leaf and the root need the path, and the root's caption needs the leaf's name. `names` holds each member's id and name, for captions that name a member. The crew, the Home cards and `GET /api/v1/sessions` all call it, so a member's status has one derivation.
- Raw activity phases are not part of the crew. A client that draws only Chat, Crew, Tasks and Files never reads them.

### Thread items

- **A stored `Ask` names its origin.** `Block::Ask` gains `origin`: the session whose own question it is. It is the asking session itself for its own question, and the pending-ask binding's `origin_leaf` for a question it passes on, as `ChildEvent.origin` already works. The loop writes it when it stores the block, and `record_ask_answer` keeps it on the answered copy. The reducer reads the question's leaf from the block, not from an earlier `ChildEvent`.

Each item has `id`, `author` (the session whose words or calls it holds), `threads` (the members whose threads draw it), `at_ms`, `type`, and the fields of its type:

| `type` | Fields | Built from |
|---|---|---|
| `received` | `text` | A user-role text: the reader's message in the root's thread, an order in a child's |
| `text` | `text` | The member's own text |
| `tools` | `text`, `calls`, `more_calls` | The tool calls folded between two messages, as `fold_text` writes them: "read 3 files · ran 2 commands". `calls` lists the first eight calls as `{name, target}`, and `more_calls` counts the calls after them |
| `diff` | `path`, `added`, `removed`, `failed`, `diff` | An `edit` or `file_write` call. The call creates the item, with no counts, and its result sends it again with `added` and `removed`, or with `failed`, which keeps the lines. `diff` is `{lines, more}`: every non-empty line of the edit's old text, then of its new text, or of a write's content, at most `MAX_ITEM_DIFF_LINES` (30), each cut to 200 characters, and a count of the lines left out. A file entry's `diff` holds at most `MAX_DIFF_LINES` (100) |
| `order` | `child`, `persona`, `text`, `outcome` | A `spawn` or `message_child` call and the child id in its result |
| `question` | `message`, `options`, `raised_from`, `origin`, `path`, `answer` | An `Ask` block. `path` lists the members from `origin` to the root |
| `report` | `child`, `kind` (`report`, `ask` or `failure`), `text`, `origin` | A `ChildEvent` block |
| `answer` | `to`, `text` | The reader's answer and the member it went to |
| `rejected` | — | The reader rejected a question |
| `cleared` | `reason` | A context clear |

- `id` is the `seq` of the event that created the item, as a string. `Crew::apply` takes the event's `seq`, and one event creates at most one item. An event that changes an earlier item, such as a `spawn` result that names the child or a report that sets an order's `outcome`, sends that item again with the same `id`.
- `at_ms` is the creating event's stamp. For a `tools` item it is the stamp of its first call.
- `author` of a `report` is the child that wrote it. The parent's thread holds it.
- `threads` holds the rule `in_thread` applies today: a child's report is in its parent's thread and also in the child's own. A member's screen draws the items whose `threads` holds its id.
- Items of type `order`, `report` and `answer` also carry `from` and `to`. So do a `question` put to the reader, from its origin leaf, and a `received` item that holds the reader's message to the root, from the reader to the root. A child's question to its parent carries neither: the parent's `report` of kind `ask` is its Flow row. Each party is `{kind: "you"}` for the reader, `{kind: "member", id}` for a member, or `{kind: "persona", name, avatar}` for a child that a `spawn` call names before its session exists. Flow is exactly the items that carry `from` and `to`, newest first. A client does not resolve parties.
- An order row's live word is the child member's `status.word`, and "starting" while the order has no `child`. Once a report from the child follows the order, the row shows `outcome`: `done`, `asked` or `failed`.

### Files

- **The store keeps the crew's files.** A new table `tree_files` holds one row per `(root_id, path)`: `op`, `added`, `removed` (both null when only shell commands changed the path), `by_session`, `at_ms` and `diff`. The loop records a tool result with `Store::append_tool_result(session_id, message, files)`, which appends the message and merges each changed path into its row in one transaction. The merge is `bosun_common::crew::record_file`, the rule `crew.rs` applies today, and `diff` comes from `edit_diff`. The root id is the session's `owner_id`.
- `bosun_common::crew::tool_file_changes(by, at_ms, name, args, is_error, content)` reads the paths one tool result changed, as `FileChange`s. The loop passes them to `append_tool_result`, and the reducer builds its `diff` item from the same function.
- After a write, the store deletes the oldest rows beyond `MAX_FILES` (500) for that root. `remove_session` deletes a root's rows with the root.
- No new `Event` variant is added. The session's `/events` Log is unchanged.
- `now` is `{by, path, tail, finished}`: the member, the path, the last two lines it writes, and whether the call has finished. The reducer builds it from the newest `edit` or `file_write` call and its result.

### A session's crew is a resource

- **`GET /api/v1/sessions/{id}/crew`** returns the crew of the tree that session `id` belongs to:
  - `root_id`.
  - `members`: one per session in the tree.
  - `items`: the thread items, oldest first, from the newest `HISTORY_PAGE_MAX` (500) messages of the tree.
  - `tasks`: the root's task list, from `Store::todos`.
  - `files`: one entry per changed path, newest first, from `tree_files`.
  - `now`: the leading edit, or `null`.
  - `question`: the reader's open question, `{item_id, origin, path, caption}`, or `null`. `path` lists the members from the leaf to the root. `caption` is the first line of the question, cut to 120 characters. The question comes from the root's newest message, so it is complete even when the root asked before the tail starts.
- **Items come from a tail, and there is no scroll-back.** An item whose source is older than the tail is left out: a `diff` whose call is older, an order whose `spawn` call is older, an answer whose question is older, and a fold that started before the tail begins with the calls inside it. Tasks, files and the open question are always complete, because they do not come from the tail. The session's Log keeps the full history with paging.
- **The reducer moves to `bosun-common`.** The model and the reducer leave `cmd/bosun/src/crew.rs` for a module `bosun_common::crew`, with `Serialize` and `Deserialize` on every type. The control plane runs it. The terminal client keeps only its drawing code and reads the same types from the wire. The pane's `crew.js` keeps only its drawing code.

### One stream for a crew

**`GET /api/v1/sessions/{id}/crew/stream`** is a Server-Sent Events stream. It sends one `snapshot` frame with the crew resource, then a frame for each change.

**Every frame carries the complete current value of what it names, and the client replaces its copy.** A client never computes state from earlier frames, so a mistake in applying one frame lasts only until the next frame for the same thing.


| Frame | Body | Sent when | The client |
|---|---|---|---|
| `snapshot` | The crew resource | First, on every connection | Replaces everything |
| `members` | Every member of the tree | The list changed: a member joined or left, or any field of any member changed | Replaces the member list |
| `item` | One thread item | An item is added, or an event changes it | Inserts or replaces it by `id` |
| `tasks` | The task list | The root's task list changes | Replaces the task list |
| `file` | One file entry | A tool result changed that path | Inserts or replaces it by `path` |
| `now` | The `now` value | The leading edit changes | Replaces it |
| `question` | The open question, or `null` | The reader's open question changes | Replaces it |
| `delta` | `{member, text}` | A member's loop broadcasts live output | Adds the text to the member's live paragraph |
| `ended` | — | The root's session row is removed. The server then closes the stream | Closes the crew screen |

- **Every connection starts with a snapshot.** Frames carry no SSE id, and the server ignores `Last-Event-ID`. A client that reconnects replaces what it holds with the new snapshot. Within one connection no frame is lost: the stream runs over TCP, and each connection builds its frames from the store, not from a shared channel that can fall behind. Only `delta` frames can be skipped, and the next `text` item replaces them.
- **A removed member is absent from the next `members` frame.** No frame names a removal.
- **Status follows events and the poll.** The stream polls the tree's events every `EVENTS_POLL_INTERVAL` (500 ms) and the tree's session rows and overviews every 2 seconds. After each event poll and each session poll it computes every member again, and sends one `members` frame when the list differs from the last one it sent. A burst of events in one poll gives at most one `members` frame, and an `Activity`, a `State` event or a new question reaches the client within 500 ms, without waiting for the session poll. A crew has few members, so the frame is a few kilobytes.
- **Files follow tool results.** When the stream applies a tool result of `edit`, `file_write` or `shell`, it reads that result's paths from `tree_files` and sends a `file` frame for each.
- **Each member has one live paragraph.** The stream subscribes to a child's loop when the `spawn` result names the child, and to every member at start. On each poll it tries again for any member without a receiver, because `subscribe` returns `None` before a loop starts and a receiver ends with its loop. `delta` frames add to that member's live paragraph. The member's next `text` item clears it, and so does a `members` frame in which the member is no longer working or is gone. A `members` frame does not clear the paragraph of a member that was not working before it, because a delta can arrive before the frame that shows its member working. The paragraph shows what the loop broadcasts, which includes streamed tool output, as the root's live text does today. A lagged receiver skips the deltas it missed. The next `text` item is complete.

### Every stream names its frames

- **Every SSE stream names each frame's type in the SSE `event:` field, and the frame's `data:` is its JSON body.** This holds for the crew stream, a session's `/events` and a project's `/events`. A client dispatches on the `event:` field, never on the shape of `data`. Both clients ignore a frame type they do not know.

### A session's events are its Log

- **`GET /api/v1/sessions/{id}/events`** and **`/events/history`** are today's `/events` and `/history`, with the same events and live output: every durable event with its `seq`, and the session's live output. The Log view, the activity console and debugging read them, and only while one of them is open.
- Every frame of `/events` is named in the SSE `event:` field, as the crew stream's are. A durable event is `event` with `{seq, event}` and its `seq` as the SSE id, so the stream still resumes from `Last-Event-ID`. Live output is `delta` with `{text}`. The read-back marker is `history` with `{before, more}`. Neither carries an SSE id.

### Sessions for Projects and `bosun list`

- **`GET /api/v1/sessions`** returns today's `SessionView`s, each with `status` from `member_status`. `bosun list` reads it. The pane reads no flat session list: Home, the Projects tab, the session screen and the Log find each member in the tree cards.

### Trees for Home

- **`GET /api/v1/trees`** returns one card per tree, newest first by `created_at_secs`:
  - `root`: the root member.
  - `members`: every member, in the shape of [Members](#members).
  - `group`: `needs_you` when the root asks, `working` when any member is running or creating, and `idle` otherwise, the rule `treeGroup` applies today.
  - `question`: the open question's `{origin, caption}`, or `null`.
  - `tasks`: the root's counts, `{total, done, in_progress}`.
  - `cost`: the sum over the members.
- The question leaf for each member's status comes from the root's newest `Ask` block, which now names its origin, so the route needs no reducer. The route reads the sessions and overviews as `GET /sessions` does, and groups them by `owner_id`.
- Home polls it as it polls `GET /sessions` today. Machines polls `GET /api/v1/nodes`. `push::question` becomes public and reads the root's question with `bosun_common::crew::open_question`, as the cards and the crew do, so the question has one derivation.

### Routes follow resources

All client routes move under `/api/v1/`, and the node routes under `/node/v1/`. A noun names a resource. `GET` reads, `POST` on a collection creates, `PATCH` changes fields, and `DELETE` removes. A `POST` to a named action is used only for an action that is not a field change.

| Today | Proposed |
|---|---|
| `GET /sessions` | `GET /api/v1/sessions` |
| `POST /clone`, `POST /dev` | `POST /api/v1/sessions` with `source: {clone: {repo_url, ref}}` or `source: {dir: {path}}` |
| `POST /sessions` (records a session with no node work) | Removed. No client calls it |
| `GET /sessions/{id}` | `GET /api/v1/sessions/{id}` |
| `POST /stop` with `{session_id}` | `DELETE /api/v1/sessions/{id}`. It removes the session's subtree, and returns `204` when the session is already gone |
| `POST /sessions/{id}/permission`, `/persona` | `PATCH /api/v1/sessions/{id}` with `permission`, `persona` or both |
| `POST /sessions/{id}/messages` | `POST /api/v1/sessions/{id}/messages` |
| `POST /sessions/{id}/reject` | `POST /api/v1/sessions/{id}/reject` |
| `POST /sessions/{id}/interrupt`, `/fork`, `/clear` | Same under `/api/v1/` |
| `GET /sessions/{id}/model-calls` | `GET /api/v1/sessions/{id}/model-calls` |
| `GET /sessions/{id}/events`, `/history` | `GET /api/v1/sessions/{id}/events`, `/events/history` |
| `GET /sessions/{id}/tree-events` | `GET /api/v1/sessions/{id}/crew/stream` |
| `GET /sessions/{id}/tree-history` | Removed. No client calls it |
| — | `GET /api/v1/sessions/{id}/crew` |
| — | `GET /api/v1/trees` |
| `GET /nodes`, `/nodes/{name}/dirs`, `POST /nodes/{name}/update` | Same under `/api/v1/` |
| `GET /personas`, `/personas/{name}/avatar` with `PUT` and `DELETE`, `POST /personas/{name}/avatar/shuffle` | Same under `/api/v1/` |
| `GET /projects`, `/projects/{id}`, `/projects/{id}/events` | Same under `/api/v1/` |
| `GET`, `POST /skills/repos`, `DELETE /skills/repos/{repo}`, `POST /skills/repos/{repo}/update` | Same under `/api/v1/` |
| `POST /skills/repos/{repo}/enabled` | `PATCH /api/v1/skills/repos/{repo}` with `enabled` |
| `GET`, `POST /mcp/servers`, `DELETE /mcp/servers/{name}` | Same under `/api/v1/` |
| `POST /mcp/servers/{name}` (edit), `/enabled` | `PATCH /api/v1/mcp/servers/{name}` |
| `POST /mcp/servers/{name}/retry`, `/authorize` | Same under `/api/v1/` |
| `GET /push/key`, `POST`, `DELETE /push/subscriptions` | Same under `/api/v1/` |
| `POST /viewport-report` | `POST /api/v1/viewport-report` |
| `POST /poll` | `POST /node/v1/poll` |
| `GET /tunnel/node/{node}` | `GET /node/v1/tunnel/{node}` |

- **Nodes have their own prefix.** A node on an earlier release polls `/poll`, gets `404`, and never receives the update command, so this release is installed on every node by hand.
- **The pane keeps its paths.** `/`, `/ui`, `/ui/...`, `/manifest.webmanifest` and `/sw.js` do not move.
- **The OAuth callback stays outside the prefixes.** Its path comes from `oauth_redirect_uri`. `RESERVED_PATHS` becomes the pane's paths: `/`, `/ui`, `/manifest.webmanifest` and `/sw.js`. `RESERVED_PATH_PREFIXES` becomes `/api/`, `/node/` and `/ui/`.

### One error format

- Every error body is JSON: `{"error": {"code": "session_not_found", "message": "session 3ea3… was not found"}}`. `code` is the `ApiError` variant in snake case. A client branches on `code`, not on `message`.
- `ApiError::Conflict` splits into one variant per conflict, so each has its own code. An internal error, including the `McpOAuth` internal errors that return no body today, has code `internal` and a message that names what failed.
- axum's extractor rejections return `invalid_body`, `invalid_json`, `invalid_path` or `invalid_query`, with the status the rejection had. A tunnel request that is no upgrade returns `tunnel_upgrade_required`. The router's fallback returns `not_found` for a path under `/api/` or `/node/`, and a method that a path does not take returns `method_not_allowed`. No error from these paths returns an empty body. A pane path that no route serves keeps its bare `404`.

### A JSON Schema of the client API

- `schemars` joins the workspace dependencies. Every request, response, item and frame type derives `schemars::JsonSchema`. **`GET /api/v1/schema.json`** serves one JSON Schema document that holds them all, with each type under its name in `$defs`.
- Each stream has one frame type: `CrewFrame` for the crew stream, `SessionEventsFrame` for a session's `/events`, and `ProjectFrame` for a project's `/events`. In the schema a frame is `{event, data}`: `event` is the SSE `event:` field and `data` the frame's JSON body. The server builds its frames from these types, and the terminal client parses them.
- The replies that were built with `json!` get a type each: `PushPublicKey`, `ShuffledAvatar` and `McpAuthorization`. The project map's `FileOp` is named `ProjectFileOp` in the schema, apart from the crew's `FileOp`.
- An OpenAPI description, which would also list the routes, is out of scope: it needs `aide` or `utoipa` to wrap the router, and the route table above is short enough to read.

## CLI surface

No command or flag changes. `bosun open`, `bosun list`, `bosun map`, `bosun clone`, `bosun dev`, `bosun stop` and `bosun nodes` call the new routes.

- `bosun open` draws the words in [the rules](#the-rules), so some state words, verbs and names change.
- `bosun open`'s Chat and Crew hold the newest 500 messages of the tree instead of the whole tree. Its Log keeps the full history.

## Constraints from the code and the ADRs

- **A new ADR replaces parts of nineteen.**
  - `2026-10-08-one-stream-per-tree.md`: the tree stream becomes the crew stream. It sends the crew's frames instead of raw events, starts with a snapshot on every connection instead of resuming from `Last-Event-ID`, and carries every member's live output.
  - `2026-09-28-transcript-tail-and-read-back.md`: on the crew stream, `tail=` and the `history` frame are replaced by `snapshot`, with no read-back. The session's `/events` keeps them.
  - `2026-10-08-crew-state-for-clients.md`: the driver "a client draws a crew from the stream and the list it already reads" becomes "a client draws the crew it receives", and the driver "old stored events and old clients keep working" is dropped. The facts it records stay, as the reducer's inputs.
  - `2026-10-10-reader-talks-to-the-lead.md`: "the client derives both from the tree stream and the session list" becomes "the control plane derives both". The drawing rules stay.
  - `2026-10-08-pane-crew-view.md`: Chat, Tasks and Files are drawn from the crew stream instead of `tree-events`.
  - `2026-10-08-terminal-crew-view.md`: the reducer moves to `bosun-common`, the terminal client follows the pane's words, members arrive on the stream instead of from the session poll, and the Log opens the session's `/events` while it is shown. That option was rejected there to keep one connection. It is taken here because the crew stream no longer carries raw events, and the second connection is open only while a Log or the console is shown.
  - `2026-09-12-loop-activity.md`: clients draw `status` instead of deriving a waiting indicator from the newest activity. The phases and their storage stay.
  - `2026-08-21-nodes-dial-out-only.md` and `2026-09-03-one-tunnel-per-node.md`: the node routes move to `/node/v1/`.
  - `2026-10-08-pane-kept-by-a-service-worker.md`: the list the pane keeps in `localStorage` comes from `/api/v1/trees`.
  - `2026-09-29-pane-as-embedded-modules.md`: `/ui/` is a reserved prefix, so an `oauth_redirect_uri` below `/ui/` is no longer accepted.
  - `2026-10-08-push-notifications-from-the-control-plane.md`: the push routes move under `/api/v1/`.
  - `2026-09-03-agent-tree.md`: the persona switch is `PATCH /api/v1/sessions/{id}`.
  - `2026-09-06-mcp-support.md`: the MCP selection is chosen through one `POST /api/v1/sessions` with `source`.
  - `2026-09-06-remote-skill-packages.md`: a repo is enabled with `PATCH` and `enabled`.
  - `2026-10-08-persona-avatars.md`, `2026-09-27-fork-session.md`, `2026-09-29-reader-clears-the-context.md` and `2026-08-20-directory-explorer.md`: their routes move under `/api/v1/`.
- **`docs/developer/error-handling.md`** shows the plain-text error response, and changes to the JSON format.
- **Bounded cost.** A connection holds one crew, capped as the terminal client caps it today: `MAX_CHAT_ENTRIES` (5,000) items, `MAX_FILES` (500) paths, `MAX_ITEM_DIFF_LINES` (30) lines per item's diff and `MAX_DIFF_LINES` (100) per file's, each line cut to 200 characters, the oldest dropping first. It holds one `broadcast` receiver per live member, and runs the session poll every 2 seconds. A `file` frame carries one path, never the whole list.
- **Fault isolation.** A crew is built per connection. The store skips an event whose payload does not parse and logs it at `warn` with `session_id` and `seq`, for every reader of events: the crew, `/events` and the history routes. A cursor moves past the skipped row, so it is logged once per read and does not end the stream or touch another crew.
- **The engineering principles.** The reducer stays plain functions over plain data, as in `crew.rs` today, with no service object.
- **The pane principles.** `docs/developer/web-ui-principles.md` is unchanged. The pane draws the same views. The terminal client's words change to the pane's.

## User stories in implementation order

- [x] **S1 — The crew reducer moves to `bosun-common`**

As a developer, I want the crew rules in one crate that the control plane and the terminal client both build, so there is one copy of the rules to change and test.

- A new module `bosun_common::crew` holds the model and the reducer from `cmd/bosun/src/crew.rs`: `Crew`, `Member`, `Entry`, `EntryKind`, `Order`, `OrderOutcome`, `OrderState`, `Party`, `TodoItem`, `TodoStatus`, `FileChange`, `FileOp`, `NowEdit`, `FoldItem`, `DiffLine`, `StateWord`, `FlowKind` with `FlowKind::label`, `Crew::new`, `Crew::set_members`, `Crew::apply`, `Crew::apply_delta`, `crew_members`, `display_name`, `state_word`, `crew_word`, `order_state`, `activity_caption`, `tool_verb`, `in_thread`, `thread_entries`, `newest_exchange`, `path_to_root`, `question_path`, `fold_item`, `fold_text`, `parse_todo`, `task_groups`, `edit_diff`, `record_file`, `short_id`, `clip`, `StateWord::text`, `MAX_CHAT_ENTRIES`, `MAX_FILES` and `MAX_DIFF_LINES`.
- `USER_REJECTED_TEXT` moves from `bosun_control::api` to `bosun_common::crew`, because `bosun-common` cannot depend on `bosun-control`. `bosun-control` imports it from there.
- Every moved type derives `Serialize` and `Deserialize`, with snake-case names on the wire.
- The drawing code stays in `cmd/bosun/src/crew.rs`: `tree_order`, which draws connector lines; `flow`, which S2 replaces with the items' `from` and `to`; `Flag`, `persona_flag`, `tag_text`, `tag_span` and `task_bar`; and `StateWord::colour` and `OrderState::colour`, which become free functions there, because a crate without ratatui cannot hold a method that returns `Color`.
- `map.rs` and `main.rs` call `crew_members` from the new module.
- The reducer's unit tests move with it and pass unchanged. The terminal client behaves exactly as before.
- Note: nothing changes on the wire in this story.

- [x] **S2 — One rule set: items, member status and stored facts**

As a UI implementor, I want each thread item typed, each member's status ready to show, and the facts the crew needs stored when they happen, so I draw what I receive without knowing tool names, loop phases or the tree's rules.

- The reducer takes the pane's rules wherever [the rules](#the-rules) says they differ: the state words, the verbs, the captions, the names of two members of one persona, and the child's avatar seed.
- `member_status(session, overview, question, live_children, names)` returns `{state, word, caption, since_ms}` as [Members](#members) describes. `Member` gains `avatar`, `node`, `dir`, `model`, `permission`, `summary`, `cost`, `created_at_secs`, `session_state`, `interrupt_cause` and `status`.
- `Entry` becomes `Item` with the fields and the ten types in [Thread items](#thread-items). `Crew::apply(seq, session_id, event)` returns what it changed: the item added or changed, and whether `now`, `tasks`, `question` or any member's status changed.
- `Block::Ask` gains `origin`. The loop writes it on every `Ask` block it stores: the asking session for its own question, and the pending-ask binding's `origin_leaf` for one it passes on. `record_ask_answer` keeps it. The reducer reads the question's leaf from the block. An ask stored without `origin` is read as from the child it names, or from the member itself.
- `Event::State` gains `interrupt_cause`, which `mark_interrupted` writes and every other state change leaves out. The reducer sets the member's cause from it, so a crash shows as "stopped" before the next session poll.
- The store gains the `tree_files` table and `Store::append_tool_result(session_id, message, files)`, which merges the paths with `record_file` and trims to `MAX_FILES` in one transaction. The loop calls it for every `edit`, `file_write` and `shell` result. `Store::tree_files(root_id)` reads the rows, newest first, and `remove_session` deletes them with the root. The reducer no longer builds the file list: `Crew::set_files` takes the rows, and S3 calls it. Until S4, `bosun open`'s Files view is empty, because the terminal client does not read `tree_files` yet.
- The terminal client draws the new words, and its view tests change to them.
- Tests: one per item type from a scripted event list. An order's `outcome` set by a later report returns the order again with its old `id`. A child's report has both members in `threads` and the child as `author`. A grandchild's surfaced question gives "asks you" on the leaf, "waiting" on the child between, and "passed a question from Builder 1 to you" on the root. A root's own question gives "needs you" with `origin` set to the root. A child asking its parent gives "waiting". An interrupted member gives "ready" or "done", and a crashed one "stopped". Each verb and the compaction caption. `append_tool_result` merges an edit after a write, trims to 500 paths, and leaves no row when the message append fails. `remove_session` removes a root's rows. The loop writes `origin` on own and passed asks, and `record_ask_answer` keeps it. A `State` event with a crash cause gives "stopped" before any poll.
- Note: sessions stored by an earlier release have no `origin` on their asks and no `tree_files` rows. They are not migrated.

- [x] **S3 — The crew resource and its stream**

As a UI implementor, I want to read a crew in one request and follow it on one stream, so a crew screen needs one connection and no polling.

- `GET /api/v1/sessions/{id}/crew` resolves `id` to its tree root through `sessions.owner_id`. It reads the tail with `Store::scoped_events_page(EventScope::Tree(root), None, HISTORY_PAGE_MAX)`, the members' session rows and overviews, the personas, `Store::todos(root)` and `Store::tree_files(root)`. It runs the reducer and returns the crew resource. An unknown id is `404` with code `session_not_found`.
- `GET /api/v1/sessions/{id}/crew/stream` builds the same resource and sends it as `snapshot`. It then polls `Store::scoped_events_after` every 500 ms, runs each event through the reducer, and sends a frame for each thing the event changed, and one `members` frame when the member list changed.
- Every 2 seconds it reads the tree's session rows and overviews again, computes every member, and sends a `members` frame when the list changed, including when a row is gone. When the root's row is gone, it sends `ended` and closes the stream.
- After it applies an `edit`, `file_write` or `shell` result, it reads those paths from `tree_files` and sends a `file` frame for each.
- It subscribes to every member's live output at start, to a child's when the `spawn` result names it, and on each poll to any member without a receiver. It sends `delta` frames.
- An event whose payload does not parse is skipped by the store and logged at `warn` with `session_id` and `seq`, also for `/events` and the history routes. The cursor moves past it, and the stream continues. A session overview skips an activity that does not parse in the same way.
- Tests: a snapshot of a crew with a child, a grandchild, an order, a report, an open question, tasks and files. One frame per change. An `Activity` event gives a `members` frame before the next session poll, and several events in one poll give one `members` frame. A reconnect gets a new snapshot. A spawned child's deltas arrive from its first one. A stopped subtree gives a `members` frame without its members. A stopped root gives `ended`. A bad event is skipped.
- Note: the crew is built per connection, so two clients on one crew run the reducer twice. See [Revisit when](#revisit-when).
- Note: `/sessions/{id}/tree-events` and `/sessions/{id}/tree-history` stay in this story, because the pane and the terminal client still read them. S4 removes them once both clients read the crew stream.

- [x] **S4 — The pane and the terminal client draw the crew stream**

As a developer, I want both clients to draw the crew they receive, so the rules live only in the control plane.

- The pane's `crew.js` opens `/api/v1/sessions/{root}/crew/stream` and keeps the snapshot and the frames in one object. It loses `handleTreeFrame`'s rules, `track`, `keepMessage`, `crewState`, `stateWord`, `activityCaption`, `memberCaption`, the order and question resolution, and the avatar seed rule. It keeps the drawing functions: `renderTree`, `renderFlow`, `renderBar`, `renderTasks`, `renderFiles`, `renderNow`, `renderMemberHead` and the thread drawing.
- The session header draws from the root in the latest `members` frame: `node`, `dir`, `id`, `persona`, `session_state`, `permission`, `model`, `summary`, `cost`, and an elapsed counter from `status.since_ms`. The activity console opens the root's `/events` while it is open.
- A member's screen draws the items whose `threads` holds its id. Its Log opens `/api/v1/sessions/{id}/events` while the Log is shown, as `member-log.js` does today. The root's Log does the same.
- A crew screen stops polling `GET /sessions`.
- The Projects tab and `activity.js` read `GET /api/v1/sessions`, and `project-map.js` draws each member's `status` instead of importing `crewState` and `activityCaption`.
- `bosun open` reads the same stream and the `bosun_common::crew` types, and applies each frame by the rule in [One stream for a crew](#one-stream-for-a-crew). It runs no reducer and stops polling `GET /sessions`. Its Log opens the session's `/events` while it is shown, and closes it when the reader leaves the Log. It keeps its drawing code and its keys.
- `bosun open <id>` reads `GET /api/v1/sessions/{id}/crew` once to find the tree's root, then follows the root's crew stream. When the crew's `root_id` differs from `id`, it opens on that member's thread. When the stream sends `ended`, `bosun open` exits and prints that the session ended.
- The terminal's Files view draws the crew's `files` and its `file` frames.
- Note: the terminal's status line draws the root member's `status`, with an elapsed counter from `status.since_ms` while the root works, in place of the phase label and the count of live children it derived before. The debug console (^D) reads the root's `/events` while it is open, or the shown Log's session when a Log is open, because the terminal opens one session's events at a time.
- Note: the terminal's own notes, such as a failed request or a lost connection, are drawn in the root's Log among its rows by time.
- `/sessions/{id}/tree-events` and `/sessions/{id}/tree-history` are removed, because no client reads them. `/events` keeps its replay, `tail=`, polling and live deltas, and shares one live-output helper with the crew stream.
- `crates/bosun-control/tests/browser/pane.py` passes with no change to what it checks on screen. The terminal client's view tests pass with the words S2 changed.
- Note: `GET /api/v1/sessions` arrives in this story, beside the old `GET /sessions`, which S6 removes. Until S5, Home reads it too, because Home and the Projects tab share one list. `activity.js` draws the header's label from the root member's `status` and reads no list. Until S5 gives Home its cards, Home and the Projects tab keep their own `treeMembers` and the avatar seed rule in `session-list.js`; they read each session's `status` instead of computing a state or a caption.
- Note: the pane still reads `GET /api/v1/sessions/{id}` when a session opens, only to close a session the control plane does not have. The header draws nothing from it.
- Note: while a session screen covers Home, the pane still reads Home's list every 3 seconds, `GET /api/v1/trees` since S5, but only for the needs-you pill and the app badge. It draws nothing of the crew from it, and it redraws Home when the reader leaves the session.
- Note: every session has a persona at creation, so the header's persona chip always shows. This is an accepted change.

- [x] **S5 — Trees for Home**

As a UI implementor, I want Home's cards from one request, so I do not group sessions into trees or compute a tree's group myself.

- `GET /api/v1/trees` returns the cards in [Trees for Home](#trees-for-home). It reads the sessions and overviews as `GET /sessions` does, groups them by `owner_id`, reads each root's newest `Ask` for the question leaf, and computes each member's status with `member_status`.
- Home draws the cards and polls the route as it polls `GET /sessions` today. `treeGroup` and the grouping code in `session-list.js` go. The pane keeps the route's last reply in `localStorage`, under `bosun.trees`, in place of the session list.
- `push::question` becomes public, and the push loop reads the root's question from the stored `Ask`.
- Tests: two trees, one asking the reader and one working, give two cards in the right groups. A tree that is still being created is in Working. A tree's cost sums its members. `tasks` holds the root's counts.
- Note: the pane reads no flat session list. The Projects tab, the session screen and the Log find a member and its tree in the cards. A member carries `brief`, the first line of its prompt cut to 60 characters, so the Log names a child with no summary as before.
- Note: `push::question` reads the root's newest message event and `bosun_common::crew::open_question` gives its origin and text, as the cards and the crew read them. The push loop still takes `asking` and `tasks_complete` from the overviews, so notifications behave as before.
- Note: `bosun list` still reads `GET /sessions`. S6 moves it.

- [x] **S6 — Routes, errors and the schema**

As a UI implementor, I want one consistent, versioned API with a schema and errors I can branch on, so I can build a client without reading the server code.

- Every route moves to its path in the [route table](#routes-follow-resources), and the old paths are removed in the same change. The pane, the terminal client and the node use only the new paths: `poll.rs` posts to `/node/v1/poll`, and `tunnel.rs` opens `/node/v1/tunnel/{node}`.
- `POST /api/v1/sessions` takes `source: {clone: {repo_url, ref}}` or `source: {dir: {path}}`, with `node`, `persona`, `mcp_servers` and an optional `prompt`, the names `CloneRequest` and `DevRequest` use today, and runs what `POST /clone` or `POST /dev` runs. The record-only `POST /sessions` is removed. Its tests use a store-level helper that inserts the session row instead.
- `PATCH /api/v1/sessions/{id}` applies `persona` and then `permission`, as the two routes do today. `PATCH` on `mcp/servers/{name}` and `skills/repos/{repo}` take the fields they change, including `enabled`.
- `DELETE /api/v1/sessions/{id}` runs today's `stop`.
- `RESERVED_PATHS` and `RESERVED_PATH_PREFIXES` become the lists in [Routes follow resources](#routes-follow-resources).
- `ApiError::into_response` returns `{"error": {"code", "message"}}` with the status it uses today. `Conflict` splits into one variant per conflict. Internal errors use `internal`. Extractor rejections and the fallback return the same shape. A test checks that every `ApiError` variant has a code and a body.
- `schemars` joins the workspace. `GET /api/v1/schema.json` serves the JSON Schema. A test checks that it builds and names every frame type.
- Note: a node on an earlier release cannot reach the new poll path, so it cannot receive the update. The deployment of this release installs it on every node by hand.
- Note: a terminal client on an earlier release reads the control plane's version from `GET /nodes`, so `bosun update` cannot find the version on this release. The deployment installs this release of the CLI by hand too.
- Note: `PATCH /api/v1/mcp/servers/{name}` returns the server's row, also when the request names only `enabled`. A field the request leaves out keeps its stored value. `PATCH /api/v1/sessions/{id}` and `PATCH /api/v1/skills/repos/{repo}` return `204`.
- Note: `/ui/` is a reserved prefix, so an `oauth_redirect_uri` below `/ui/` fails boot. Before, only one segment below `/ui/` was refused.
- Note: the OAuth callback answers its errors in the JSON error format too, because it is a route of the same router. The messages of `mcp_oauth` and `skill_repo_fetch` carry the wrapper's prefix, for example "OAuth authorization failed: …" and "failed to fetch skill repo: …".

- [x] **S7 — The docs that describe the current state say so**

As a contributor, I want the docs to describe the new API, so nobody builds against routes that are gone.

- A new ADR records the crew on the control plane, the rule set, the crew stream and its frames, the rule that each frame carries a complete value that the client replaces, the snapshot on every connection, the live paragraph, member status, the stored `Ask.origin` and `tree_files`, the route rules, the error format and the schema. It names the parts of the nineteen ADRs in [Constraints](#constraints-from-the-code-and-the-adrs) it replaces, and each of those gets a note that points to it.
- `docs/developer/error-handling.md` shows the JSON error response.
- CLAUDE.md and the README describe the crew stream and the `/api/v1/` prefix where they name routes.
- `docs/developer/config.md` uses the new paths for the persona switch and the session routes.
- Note: `tree_files` rows written in development databases before the table took its final shape do not parse.
- Note: the browser check "leaving the field gives the view the whole screen back" in `crates/bosun-control/tests/browser/pane.py` fails on `main` and on this branch.

## Known limits

- The crew holds the newest 500 messages of the tree, and the crew views have no scroll-back. The Log keeps the full history.
- The store skips an event whose payload does not parse as an `Event`, but a stored payload that is not valid JSON at all still makes the SQLite queries that call `json_extract` on it fail.
- `status_changes` in the agent loop reports a path only when a shell command changes its git status. A path that changes again under the same status, or returns to clean, is not reported, so `tree_files` misses it.
- `member.latest` can keep the text of an item that has dropped off the 5,000-item cap.
- Home can show cards up to 3 seconds old after the reader leaves a session, until the next poll of `GET /api/v1/trees`.

## Out of scope

- Authentication and CORS. The `/api/v1/` prefix makes them easier to add later.
- Scroll-back in the crew views.
- A stream for Home and Machines. They poll, as today.
- An OpenAPI description of the routes.
- HTTP/2 and ALPN for TLS.
- Changes to the project map's content.

## Revisit when

- Several clients watch one crew and the reducer's cost shows in the control plane's load: keep one crew per tree, as `ProjectHub` does for projects.
- A reader needs to scroll the crew views back past the tail: page items by the first event `seq` of a page, with a `more` flag, and state that a page from history does not receive later outcomes.
- Polling Home costs too much, or a reader needs Home to update at once: add a stream for trees.
- Another team builds a client and needs generated bindings for the routes: add OpenAPI with `aide`.
