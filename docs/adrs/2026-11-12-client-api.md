# ADR: The control plane builds each crew and serves a versioned client API

**Date:** 2026-11-12
**Author:** Raghav

> Superseded in part by `2026-12-03-api-first-one-binary-react-front-end.md`: the pane is removed, with `/ui`, `/ui/...`, `/manifest.webmanifest`, `/sw.js` and `POST /api/v1/viewport-report`. `RESERVED_PATH_PREFIXES` holds `/api/`, `/node/` and `/assets/`, and the OAuth callback also refuses `/`, the front end's built files and its client-side routes. A path outside `/api/` and `/node/` that no route serves belongs to the React front end, which serves its file or its page.

> Superseded in part by `2026-12-03-api-first-one-binary-react-front-end.md`: the project map is removed, with `/api/v1/projects`, `/api/v1/projects/{id}`, `/api/v1/projects/{id}/events` and `ProjectFrame`. Those paths answer `not_found`.

> Superseded in part by `2026-12-03-api-first-one-binary-react-front-end.md`: persona avatars are removed. A `Member` and a spawn's `Party::Persona` have no `avatar`, the avatar routes answer `not_found`, and `ApiBytes` and `invalid_body` are removed with the avatar upload, the one route that read a raw body.

> Extended under `2026-12-03-api-first-one-binary-react-front-end.md`, where the control plane holds every rule a client would otherwise compute: `CrewView` carries `cost`, the summed cost of every member from `tree_cost`, which `tree_cards` also uses. The crew stream sends a `cost` frame after each `members` frame that changes it.

> Superseded in part by `2026-12-03-api-first-one-binary-react-front-end.md`: the terminal client is removed, with `bosun open` and `bosun list`. The crew stream and its frame rules stand for any client.

> Extended under `2026-12-03-api-first-one-binary-react-front-end.md`: `CreateSessionRequest.node` is optional. With none, the control plane picks the up node with the fewest sessions that have not stopped, the first name on a tie, and answers `no_node_available` (409) when no node is up. A `dir` source names a folder on one node, so with no `node` it answers `folder_needs_node` (400).

## Context

A session tree is a root session and the sessions it spawned, at any depth. Every member carries the root's id in `sessions.owner_id` and its parent's id in `parent_id`. The store keeps each session's durable events in the `events` table, ordered by one `seq` across all sessions, and serves each session row with an overview: cost, newest activity, `asking` and task counts (`2026-10-08-crew-state-for-clients.md`). The root's task list is `sessions.todos`. Each loop broadcasts its live output on `state.loops.subscribe(id)`.

Two clients draw a tree as a crew: the web pane, in JavaScript modules with no build step (`2026-09-29-pane-as-embedded-modules.md`), and the terminal client `bosun open`, in Rust. A crew is the tree's members with their state and caption, the thread items between them (messages, orders, reports, questions, answers, folded tool calls and diffs), the task list, the changed files, the leading edit and the reader's open question (`2026-10-10-reader-talks-to-the-lead.md`).

Each client built its crew itself. It read the raw events of the whole tree from one stream (`2026-10-08-one-stream-per-tree.md`), polled the session list for members and states, and applied its own rules: it found orders in `spawn` and `message_child` calls, read child ids from tool results, walked `parent_id` to find who asked a question, and turned loop phases into captions. The pane's rules and the terminal's rules were two copies, and they disagreed in several places. The client routes sat at the root of the path space beside the node routes, errors were plain text, and nothing described the shapes a client receives.

The client routes, the node routes and the stored data have no compatibility constraint. Bosun serves one user, with no authentication.

## Decision Drivers

- A client draws what it receives. It does not need to know tool names, loop phases or the tree's rules.
- One copy of the crew rules, tested once.
- One connection for a crew screen, and no polling while it is open.
- A frame that a client applies wrong, or a connection that drops, leaves the client wrong only until the next frame for the same thing.
- A bounded cost per connection.
- A fact the crew needs is complete, however old the event that made it.
- A client can be written from the routes, the error codes and a schema, without reading the server.

## Options Considered

### Where the crew is built

**1. The control plane builds the crew from the tree's events, session rows, task list and files. (chosen)**

The reducer is plain functions over plain data in `bosun_common::crew`. The control plane runs it and serves its result. Both clients draw the result.

**2. Each client runs its own reducer, as before. (rejected)**

The two copies, one in Rust and one in JavaScript, already disagreed. Every change to a stored shape, such as a tool's result, had to be made in both, and a third client would write a third copy.

**3. One reducer in Rust, compiled to WebAssembly for the pane. (rejected)**

It gives one copy of the rules, but the pane would need a build step and a WebAssembly bundle in the binary, which the pane's module design rules out. The reducer would still read raw events in each client, so a client would still need the whole tree's raw events and the session list.

**4. One crew per tree, shared by every connection to it, as `ProjectHub` does for projects. (rejected for now)**

It runs the reducer once per tree instead of once per connection. It needs a hub with a lifetime, subscribers, and a rule for a slow subscriber. A crew has few watchers, and a crew built per connection shares no state, so a fault in one connection does not reach another.

### Which rules

**1. The pane's rules. (chosen)**

They are the newer copy, and they follow `2026-10-10-reader-talks-to-the-lead.md`: a child's question goes to its parent, so the child shows "waiting", not "needs you"; a member stopped by the reader shows "ready" or "done", not "stopped"; two members of one persona are "Builder 1" and "Builder 2".

**2. The terminal client's rules. (rejected)**

They predate that ADR, and several of them contradict it, such as a child asking its parent showing "needs you".

### What a frame carries

**1. Each frame carries the complete current value of what it names, and the client replaces its copy. (chosen)**

A client never computes state from earlier frames. A frame lost or applied wrong is corrected by the next frame for the same thing.

**2. Patches, such as "member X changed state" or JSON Patch operations. (rejected)**

A client must apply every patch in order to reach the right state, and a missed or wrong one stays wrong until the client reloads.

**3. One frame per member. (rejected)**

A removal would need its own frame type, and a client would merge members by id. A crew has few members, so the whole list is a few kilobytes, and one `members` frame after each poll replaces the list. A member that is gone is absent from it.

**4. Live output as items with their own ids. (rejected)**

The live output is not stored, so its ids would name nothing in the store, and a snapshot could not reproduce them. The member's next `text` item holds the same words, complete.

### How a client reconnects

**1. A snapshot on every connection. (chosen)**

The crew is derived from several sources: events, session rows polled every 2 seconds, `tree_files` and live output. A snapshot is the same reducer run over the same reads that a first connection does, so a reconnect needs no other code path.

**2. Resume from `Last-Event-ID`. (rejected)**

Only event frames have a `seq`. A `members` frame from a session poll, a `file` frame from `tree_files` and a `delta` have no position in the event log. Resuming would need the server to keep each client's sent state, or to rebuild the crew up to the client's point and send the difference. Either costs more than a snapshot of the newest 500 messages, and the second is a reducer in reverse.

### How much history a crew holds

**1. The newest `HISTORY_PAGE_MAX` (500) messages of the tree, with no scroll-back. (chosen)**

The cost of opening a crew does not grow with the tree's age. The session's Log keeps the full history with paging.

**2. The whole tree's events. (rejected)**

Opening a long-lived tree replays everything it ever did, and the cost grows without bound.

**3. Pages read back by `seq`. (rejected for now)**

An item from an older page would not receive later changes, such as an order's outcome set by a report in the tail, so a paged-back crew would hold items that are wrong in a way the client cannot tell.

### Where the crew's facts come from

**1. Record each fact when it is written. (chosen)**

`Block::Ask` stores `origin`, the session whose own question it is. `Event::State` stores `interrupt_cause` on the event that interrupts a session. The store keeps each tree's changed files in `tree_files`, written in the same transaction as the tool result.

**2. Derive them from older events. (rejected)**

A question's origin came from an earlier `ChildEvent`, which can be older than the tail. A crash cause came from the session row, which the stream reads only every 2 seconds, so a crash showed late. The file list came from every tool result in the tree, which the tail leaves out. A fact recorded when it is written is complete however short the tail, and the reducer reads it from one place.

### Routes

**1. `/api/v1/` for the client routes and `/node/v1/` for the node routes, with resource rules. (chosen)**

A noun names a resource. `GET` reads, `POST` on a collection creates, `PATCH` changes fields, `DELETE` removes, and a `POST` to a named action is only for an action that is not a field change. The prefix gives authentication, CORS and a later version one place to go, and keeps node traffic apart from client traffic.

**2. Keep the old routes beside the new ones. (rejected)**

A node of an earlier release could then still poll and receive the update command. But every old route would need its own tests, would keep the plain-text errors and the raw-event frames, and both clients ship in the same release as the control plane. Bosun runs on one operator's machines, so installing the node and the CLI by hand once costs less.

**3. No prefix. (rejected)**

Client routes, node routes, the pane's files and the OAuth callback would share one path space, and authentication and CORS would have no single prefix to apply to. A second version of a route could not sit beside the first.

### Errors

**1. `{"error": {"code", "message"}}`, with `code` the `ApiError` variant in snake case. (chosen)**

A client branches on `code`. The message is for a person.

**2. RFC 9457 problem details. (rejected)**

Its `type` is a URI per error type. With `about:blank` as the type, a client branches on an extension member, so `code` would still be needed. The two-field shape carries the same with less.

**3. Plain text, as before. (rejected)**

A client could branch only on the message text, which changes when a message is reworded.

### Describing the API

**1. A JSON Schema of every type, from `schemars`. (chosen)**

The types already exist in Rust. Deriving `JsonSchema` on them keeps the schema in step with what the server serializes.

**2. OpenAPI, through `aide` or `utoipa`. (rejected)**

It would also list the routes, but it needs the router wrapped by `aide` or every handler annotated for `utoipa`. The route list is short enough to read in `router`.

## Decision

### The crew

- `bosun_common::crew` holds the model and the reducer, with no drawing code. `Crew::apply(seq, session_id, event)` applies one event and records a `CrewChange`: the items added or changed, and whether `now`, `tasks`, `question` or a member changed. `Crew::set_sessions`, `set_tasks` and `set_files` take the session rows, the task list and the `tree_files` rows.
- An `Item` has `id`, the `seq` of the event that created it as a string; `author`; `threads`, the members whose threads draw it; `at_ms`; `type`; and its fields. The types are `received`, `text`, `tools`, `diff`, `order`, `question`, `report`, `answer`, `rejected` and `cleared`. An event that changes an earlier item, such as a report that sets an order's `outcome`, sends that item again with its `id`. Orders, reports, answers, questions put to the reader and the reader's messages to the root carry `from` and `to`, and Flow is exactly those items.
- A `Member` carries the session's fields a client draws (`id`, `parent_id`, `persona`, `name`, `avatar`, `node`, `dir`, `model`, `permission`, `summary`, `brief`, `cost`, `created_at_secs`, `session_state`, `interrupt_cause`), its `status` and `latest` as `{kind, text}`: the newest order the member received or report it sent, and for the root the reader's newest message.
- `status` is `{state, word, caption, since_ms}`. `state` is `needs_you`, `working`, `waiting`, `idle` or `stopped`, and picks the ring and colour. `word` is the pill's text. `caption` is what the member does now. `since_ms` is the stamp of its newest activity. One function, `member_status`, computes it, and the crew, `GET /api/v1/trees` and `GET /api/v1/sessions` all call it.
- The reader's open question comes from the root's newest message with `open_question`. The crew, the Home cards and the push loop read it the same way. When that message is older than the tail, the crew applies it before the tail, so the question is always complete.

### The crew resource and stream

- `GET /api/v1/sessions/{id}/crew` returns the crew of the tree that session `id` belongs to: `root_id`, `members`, `items` from the newest 500 messages, `tasks`, `files` newest first, `now` and `question`.
- `GET /api/v1/sessions/{id}/crew/stream` sends `snapshot` with the same resource, then one frame per change: `members`, `item`, `tasks`, `file`, `now`, `question`, `delta` and `ended`. Every frame carries the complete current value of what it names, and the client replaces its copy, except `delta`, which adds text to the member's live paragraph.
- Frames carry no SSE id, and the server ignores `Last-Event-ID`. Every connection starts with a snapshot.
- Each connection builds its own crew in `CrewFollower`. It reads the tree's events every 500 ms and the session rows every 2 seconds. After each read it sends one `members` frame when the list differs from the one it last sent. After a tool result of `edit`, `file_write` or `shell` it reads `tree_files` and sends a `file` frame for each path that changed. When the root's row is gone it sends `ended` and closes the stream.
- Each member has one live paragraph. The stream subscribes to every member's loop at start, to a child's when the `spawn` result names it, and on each poll to any member without a receiver. A client clears the paragraph at the member's next `text` item, and at a `members` frame in which the member is no longer working or is gone.
- The store skips an event whose payload does not parse, logs it at `warn` with `session_id` and `seq`, and moves the cursor past it.
- The pane and `bosun open` apply frames by these rules and run no reducer. A member's Log, the pane's activity console and the terminal's debug console open the session's `/events` only while they are shown.

### Stored facts

- `Block::Ask.origin` is the asking session for its own question, and the pending-ask binding's origin leaf for one it passes on. `record_ask_answer` keeps it. An ask stored without it is read as from the child it names, or from the asker.
- `Event::State.interrupt_cause` is set by `mark_interrupted` and left out of every other state change.
- `tree_files` holds one row per `(root_id, path)`. `Store::append_tool_result` appends the result and merges each changed path with `record_file` in one transaction, and trims the root's rows to `MAX_FILES` (500). `remove_session` deletes a root's rows with the root.

### Every stream names its frames

- Every SSE stream names each frame's type in the SSE `event:` field, and the frame's `data:` is its JSON body. Each stream has one frame type: `CrewFrame` for the crew stream, `SessionEventsFrame` for `/api/v1/sessions/{id}/events` (`event`, `delta`, `history`) and `ProjectFrame` for `/api/v1/projects/{id}/events` (`project`, `gone`). The server builds frames from these types, and the terminal client parses them by type.
- A session's `/events` keeps `after=`, `tail=` and resume from `Last-Event-ID`: an `event` frame is `{seq, event}` with the `seq` as its SSE id.

### Routes

- `router` in `crates/bosun-control/src/api.rs` nests the client routes under `/api/v1` and the node routes, `poll` and `tunnel/{node}`, under `/node/v1`. `POST /api/v1/sessions` creates a session from `source: {clone: {repo_url, ref}}` or `source: {dir: {path}}`. `PATCH /api/v1/sessions/{id}` changes `persona` and `permission`. `DELETE /api/v1/sessions/{id}` stops a session and its subtree. `PATCH` changes `enabled` on skill repos and MCP servers.
- Every route an earlier ADR names moves under `/api/v1/` or `/node/v1/`.
- `GET /api/v1/trees` returns one card per tree for Home, with its members, `group`, question, task counts and cost.
- The pane keeps `/`, `/ui`, `/ui/...`, `/manifest.webmanifest` and `/sw.js`. The OAuth callback path comes from `oauth_redirect_uri`, and `oauth_callback_path` refuses `RESERVED_PATHS` and any path below `RESERVED_PATH_PREFIXES` (`/api/`, `/node/`, `/ui/`) at boot.

### Errors and the schema

- Every error from a route is `{"error": {"code": "...", "message": "..."}}`, `ErrorBody` in `bosun_common::types`. `ApiError::code` gives the code. Each conflict has its own variant and code. Every internal failure has code `internal` and a message that names the step that failed. axum's rejections answer through `ApiJson`, `ApiPath`, `ApiQuery` and `ApiBytes` in `extract.rs` as `invalid_json`, `invalid_path`, `invalid_query` or `invalid_body`. A path under `/api/` or `/node/` that no route serves is `not_found`, and a method a path does not take is `method_not_allowed`. A pane path that no route serves keeps a bare `404`.
- `GET /api/v1/schema.json` serves one JSON Schema document from `client_api_schema` in `schema.rs`, with every request, response, item and frame type under its name in `$defs`. A frame type is `{event, data}`.

## Consequences

- A client draws what it receives. A change to the crew rules is one change in `bosun_common::crew`, and both clients show it.
- A crew screen holds one connection. It holds a second only while a Log or a console is shown.
- A wrong or lost frame lasts until the next frame for the same thing, and a reconnect replaces everything.
- Each connection runs its own reducer and its own polls. Two clients on one crew cost twice.
- A crew holds the newest 500 messages of the tree, and the crew views have no scroll-back. An item whose source is older than the tail is left out, such as a diff whose call is older or an answer whose question is older. Tasks, files and the open question are complete. The Log keeps the full history.
- A `members` frame carries every member on any change. A crew has few members, so it is a few kilobytes.
- Frames are bounded: at most `MAX_CHAT_ENTRIES` (5,000) items held, `MAX_FILES` paths, `MAX_ITEM_DIFF_LINES` (30) diff lines per item and `MAX_DIFF_LINES` (100) per file, each line cut to 200 characters.
- No route keeps its earlier path. A node of an earlier release polls `/poll`, gets `404` and never receives the update command. A terminal client of an earlier release reads the control plane's version from `GET /nodes`, gets `404`, and `bosun update` fails.
- Stored data is not migrated. A session kept across the upgrade keeps asks with no `origin`, read as from the child they name or from the asker, and has no `tree_files` rows until a tool changes a file.
- An `oauth_redirect_uri` below `/ui/` fails boot.
- A client branches on error codes. A message can change wording without breaking a client.
- The schema lists types, not routes. A client learns the routes from `router`.

## Revisit When

- Several clients watch one crew and the reducer's cost shows in the control plane's load: keep one crew per tree, as `ProjectHub` does for projects.
- A reader needs to scroll a crew view back past the tail: page items by the first `seq` of a page with a `more` flag, and state that a page from history does not receive later changes.
- Polling Home costs too much, or Home must update at once: add a stream of tree cards.
- A client is built by someone who needs generated bindings for the routes: add OpenAPI with `aide`.
- Authentication or a second user arrives: it goes on the `/api/v1` and `/node/v1` prefixes.

## Notes

- 2026-12-06: Every client route that reads or changes team data is under `/api/v1/teams/{team}/` and needs the `bosun_session` cookie: see `2026-12-06-identity-providers-and-invitations.md`. `router` builds the client routes from two tables, `api_routes` and `team_routes`, and `client_routes` lists them for `tests/isolation.rs`. The new error codes are `unauthenticated`, `forbidden`, `team_not_found`, `invitation_required`, `invitation_invalid`, `provider_not_found`, `sign_in_failed`, `provider_unknown`, `provider_key_invalid`, `provider_key_not_found`, `provider_key_missing`, `enrolment_token_invalid`, `node_name_invalid`, `node_name_taken`, `node_not_found` and `credential_env_not_allowed`. The node routes gain `POST /node/v1/enrol`: see `2026-12-06-node-enrolment.md`.
- 2026-12-06: The team routes gain `GET /connections`, `PUT /connections/{name}` and `DELETE /connections/{name}` for a team's model connections: see `2026-12-06-team-model-connections.md`. The new error codes are `connection_not_found`, `connection_name_invalid`, `connection_kind_unknown`, `connection_key_invalid`, `connection_key_missing`, `connection_in_use` and `model_url_refused`.
- 2026-12-06: The team routes gain `GET /models`, `PUT /models/{slot}` and `DELETE /models/{slot}` for a team's mapping of the operator's model slots, each slot answered with its `state` (`team_model`, `default`, `default_without_key` or `not_set_up`): see `2026-12-06-team-model-connections.md`. `GET /api/v1/personas` moves to `GET /api/v1/teams/{team}/personas`, because each persona's answer gains the `state` of its slot for the team. The new error codes are `model_not_found` and `team_model_invalid`.
- 2026-12-06: Session creation, forks, decision chats and persona switches answer `model_not_set_up` when the slot has neither a team model nor a default for the team: see `2026-12-06-team-model-connections.md`. A turn that cannot call its model records an error event with `provider_key_missing`, `model_not_set_up` or `model_url_refused`. `ModelCall` gains `model_name`, the name sent to the endpoint, and `connection`, the team connection the call went through; its `model` is the slot and its `cost` is null when the prices are unknown. `ModelCall` rows and `model_call` events from before `0006_team_models.sql`, imported ones too, hold the provider's model name in `model`.
- 2026-12-06: The team routes lose `GET /keys`, `PUT /keys/{provider}` and `DELETE /keys/{provider}`, and the error codes `provider_unknown`, `provider_key_invalid`, `provider_key_not_found` and `provider_key_missing` are gone. A slot's `state` is `team_model` or `not_set_up`, and `DELETE /models/{slot}` removes the team's mapping: see `2026-12-06-team-model-connections.md`.
