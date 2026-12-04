# Sprint 017 — API first, with a React front end

Bosun becomes an API with one web client built on it. The sprint removes the features the new design drops, replaces the web pane and the terminal client with a React front end arranged as Work and Setup, and adds the features the design needs: secrets by name, parked work and Since you left, decisions, edits with push and pull requests, and machine choice. Every feature is a route, a stream or a field in `/api/v1/` first, and a view second.

Status: **complete**.

> The architecture is recorded in `../adrs/2026-12-03-api-first-one-binary-react-front-end.md`. The jobs the sprint serves are in the Jobs to Be Done document. The design is the "Bosun pane redesign" canvas.

## Confirmed decisions

- **API first.** A story that adds behaviour adds the route, field or frame, its type in `client_api_schema` and its tests before any view. A view uses only what `/api/v1/schema.json` describes.
- **One binary.** `bosun` keeps `serve`, `node` and `update`. The other subcommands are removed in Phase 0.
- **React, TypeScript and Vite** in `web/` at the repository root. npm is the package manager, and `web/package-lock.json` is committed.
- **The build embeds the front end.** `crates/bosun-control/build.rs` runs `npm ci` and `npm run build` in `web/` when a file under `web/` changes, and the control plane embeds `web/dist` with the `include_dir` crate. Hashed file names make a hand-written table, as in `ui.rs` today, impractical.
- **The old pane is removed first.** Phase 0 removes it with nothing in its place, and the new front end is served at `/` from S5. Between the two, Bosun has no web client.
- **API types are generated.** A Rust test writes `client_api_schema()` to `web/src/api/schema.json` and fails when the committed file differs. `json-schema-to-typescript` generates `web/src/api/types.ts` from it in the npm build.
- **Push notifications stay as they are**: one when a root asks the reader a question, and one when all of a tree's tasks are done.
- **The directory explorer stays.** A session still starts from a clone or from an existing folder on a node.
- **The node's `git_state` operation stays** for the Edits view. The project map's hub, routes, table, feed and pull request polling go.
- **`GitHubClient`, `github_token` and `resolve_github_token` stay.** Skill repos use them, and the Edits view will.
- **Skills and MCP servers already live only on the control plane**, so a node needs no setup for them. The design's "Setup in sync" for each machine becomes the node's version against the control plane's.

## CLI surface

`bosun clone`, `dev`, `list`, `open`, `map`, `stop`, `nodes` and `config` are removed. `bosun serve`, `bosun node` and `bosun update` stay. `serve.toml` gains `cors_origins` (Phase 1) and `parked_after_days` (Phase 3), and loses `merged_branch_hours` (Phase 0).

## User stories in implementation order

### Phase 0 — Remove what the design drops

- [x] **S1 — The old pane is removed**

As the operator, I want the old pane gone, so no change in this sprint has to keep it working.

- Remove `/`, `/ui`, `/ui/{asset}`, `/ui/fonts/{name}`, `/ui/icons/{name}`, `/ui/mermaid.min.js`, `/manifest.webmanifest`, `/sw.js` and `POST /api/v1/viewport-report` from `router`, with their handlers in `ui.rs`.
- Remove `crates/bosun-control/src/ui/`, the `ASSETS` table, `pane_files` and the source checks in `ui.rs`.
- Remove `tests/browser/pane.py` and the ignored test that runs it. Keep the seeded router in `tests/browser.rs` for S8.
- `RESERVED_PATHS` and `RESERVED_PATH_PREFIXES` lose the pane's paths. `/` stays reserved for S5.
- `2026-09-29-pane-as-embedded-modules.md`, `2026-10-08-pane-crew-view.md`, `2026-10-08-pane-kept-by-a-service-worker.md` and the other ADRs about the old pane gain a superseded note. `CLAUDE.md` and the README stop describing the pane.
- Tests: `/` and `/ui` are a bare `404`; the client API routes still answer.
- Note: the push routes stay with no client until S13.

- [x] **S2 — The project map is removed**

As the operator, I want the project map gone, so its polling, table and routes cost nothing and the new front end has less to port.

- Remove `/api/v1/projects`, `/projects/{id}` and `/projects/{id}/events` from `router`, and the handlers `projects`, `project` and `project_events` in `api.rs`.
- Remove `crates/bosun-control/src/projects.rs` and `AppState.projects`. Remove `ProjectHub::new`, the spawns of `projects::run` and `projects::run_pull_requests` in `cmd/bosun/src/main.rs`, and `run_pull_requests`.
- Remove the tool activity feed that only the hub reads: `activity: Option<UnboundedSender<ToolActivity>>` in `tools.rs` and `tool_activity` in `loops.rs`.
- Remove from `bosun_common::project` the types only the map uses: `Lane`, `MergedLane`, `Overlap`, `FeedEntry`, `FeedKind`, `PrSource`, `ProjectSummary`, `ProjectView` and their `MAX_*` constants. Keep `GitState`, `CommitInfo`, `DirtyFile` and `FileOp` for `git_state`.
- Drop the `merged_lanes` table from `SCHEMA` and remove `merged_lanes`, `prune_merged_lanes` and the insert in `store.rs`. Add a migration that drops the table.
- Remove `merged_branch_hours` from `ControlConfig` and its default and tests. `ControlConfig` ignores unknown keys, so a `serve.toml` that still sets it loads and the key has no effect.
- Remove `seed_project` in `tests/browser.rs` and `ProjectHub` in `tests/concurrent_streams.rs`.
- Tests: `GET /api/v1/projects` answers `not_found`; the schema has no `ProjectView`; a store opened over a database with `merged_lanes` drops it; `git_state` tests in `bosun-executor` still pass.
- Note: a client of an earlier release that opens the map gets `not_found`.

- [x] **S3 — Persona avatars are removed**

As the operator, I want agents shown by name and a letter, so the robot avatars, flags and picture uploads stop costing code in the API and both clients.

- Remove `/api/v1/personas/{name}/avatar` (GET, PUT, DELETE) and `/avatar/shuffle`, the handlers `avatar_picture`, `upload_avatar`, `remove_avatar` and `shuffle_avatar`, `ShuffledAvatar`, and the error variants `AvatarNotFound` and `AvatarInvalid`.
- Remove `crates/bosun-control/src/avatars.rs` and the `image` crate if nothing else uses it.
- Drop the `persona_avatars` table and remove `PersonaAvatar`, `persona_avatars`, `set_avatar_seed`, `set_avatar_picture`, `clear_avatar_picture` and `avatar_picture` from the store.
- Remove `Avatar`, `avatar()`, `persona_avatar()`, `PersonaLook.avatar_seed` and `Member.avatar` from `bosun_common::crew`, and `avatar_seed` and `picture_at_secs` from the `personas` response.
- Tests: the schema has no `Avatar`; a `Member` serializes without `avatar`; the crew reducer tests pass without avatar data.

- [x] **S4 — The terminal client is removed**

As the operator, I want one user client, so every feature is built once.

- Remove the `Clone`, `Dev`, `List`, `Open`, `Map`, `Config`, `Stop` and `Nodes` variants of `Command` and their handlers and argument structs in `cmd/bosun/src/main.rs`.
- Remove `attach.rs`, `map.rs`, `crew.rs`, `crew_state.rs` and `markdown.rs` from `cmd/bosun/src`, and `crossterm` if nothing else uses it.
- Keep what `serve`, `node` and `update` use: `run_serve`, `serve_tls`, `serve_until_stopped`, `shutdown_signal`, `run_node`, `resolve_github_token`, `update.rs` and `cp_client`. Keep `resolve_cp_url` and the stored config file only if `update` reads them; otherwise remove them with `config`.
  - Deviation: the update notice is removed too. Only the removed commands printed it, and `update` never does.
- Update the README's command list.
- Tests: `bosun --help` lists `serve`, `node` and `update` only; the remaining parse tests pass.
- Note: `bosun_common::crew` stays. The control plane runs it for the crew stream.

### Phase 1 — The front end's foundation

- [x] **S5 — The front-end project builds into the binary**

As a developer, I want `cargo build` to produce a binary that serves the React front end, so the release stays one artifact.

- `web/` holds a Vite, React and TypeScript project with strict TypeScript, ESLint and Prettier. `npm run build` writes `web/dist`.
- `crates/bosun-control/build.rs` runs `npm ci` and `npm run build` with `cargo:rerun-if-changed=web/` for the sources, `package.json` and `package-lock.json`. A missing `npm` fails the build with a message that names Node.js and the minimum version.
- `ui.rs` embeds `web/dist` with `include_dir!` and serves it at `/` as the router's fallback for paths outside `/api/` and `/node/`. `index.html` is `no-store` with the build's version in a `bosun-version` meta tag. Files under `/assets/` are `public, max-age=31536000, immutable`. A path with no file serves `index.html`, so client-side routes load directly.
- `RESERVED_PATH_PREFIXES` gains `/assets/`, and the OAuth callback check refuses any path the front end's routes use.
- The release workflow installs Node.js before `cargo` through cargo-dist's `github-build-setup`.
- Tests: `/` serves the page with `no-store` and the version; a hashed asset is `immutable`; `/work` serves `index.html`; `/../Cargo.toml` is `not_found`; an unknown path under `/api/` is still `not_found` JSON; an `oauth_redirect_uri` below `/assets/` fails boot.
- Note: every developer machine and CI runner needs Node.js to build the binary.

- [x] **S6 — API types come from the schema**

As a developer, I want the front end's API types generated from the server's schema, so a change to a type breaks the front-end build instead of the running app.

- A test in `schema.rs` writes `client_api_schema()` as pretty JSON to `web/src/api/schema.json` when `BOSUN_WRITE_SCHEMA=1`, and otherwise fails when the file differs, naming the command that updates it.
- `npm run build` runs `json-schema-to-typescript` over it into `web/src/api/types.ts`, which is not committed.
- `web/src/api/client.ts` wraps `fetch` for every route: it takes the base URL, sends JSON, parses `ErrorBody` into an `ApiError` with `code` and `message`, and returns typed bodies.
- `web/src/api/stream.ts` opens an `EventSource`, parses each named frame by its `event:` type, and reconnects with a backoff.
- Tests: the schema test fails on a changed type; Vitest tests of `client.ts` turn an error body into `ApiError` with its `code`, and of `stream.ts` route frames by type.

- [x] **S7 — The front end can run from another origin**

As a developer, I want the front end to reach a control plane at any address, so the same build can later run inside Tauri.

- `serve.toml` gains `cors_origins: Vec<String>`, empty by default. With entries, a `tower_http::cors::CorsLayer` on `/api/v1` allows those origins, the methods the routes use and the `content-type` header.
- The front end reads its API base from a `Platform` interface in `web/src/platform/`. The browser implementation returns `window.location.origin`. `Platform` also holds `storage` and `notifications`, so a Tauri implementation replaces all three.
- Tests: a preflight from a listed origin gets the allow headers; one from an unlisted origin does not; `/node/v1` never carries CORS headers.

- [x] **S8 — Front-end tests run against the real router**

As a developer, I want component tests and browser checks for the new front end, so its behaviour is held by tests.

- Vitest and React Testing Library run component tests with `npm test`.
- `tests/browser.rs` gains an ignored test that starts the seeded router and runs `npx playwright test` in `web/` with the base URL. Playwright Test, in TypeScript, uses a phone-sized and a laptop-sized Chromium.
- `docs/developer/workflows/running-tests.md` names both commands.
- Tests: one Playwright check loads `/` and finds the app shell.

### Phase 2 — Parity in the new structure

- [x] **S9 — The app shell: sidebar, Work and Setup**

As the reader, I want two places and a tree of every session, so I can reach any work in one step.

- React Router serves `/work`, `/work/s/:id`, `/work/s/:id/decisions`, `/work/s/:id/edits` and `/setup`.
- On a laptop the sidebar shows every tree from `GET /api/v1/trees`: each root, then under it its Agents (members from the crew) and its Edits (files), with a search box and a choice to group by state or by machine. The Setup link at its foot shows how many machines are up, from `GET /api/v1/nodes`.
- On a phone a bottom tab bar holds Work and Setup, with the count of trees that need the reader on Work.
- Polls stop while the page is hidden.
- Tests: Playwright opens each route directly; the sidebar lists the seeded trees; the phone layout shows the tab bar and no sidebar.

- [x] **S10 — The Work list starts and lists work**

As the reader, I want to start work and see all of it grouped by what it needs from me.

- The start box takes the goal, the source (a repository, or a folder through `GET /api/v1/nodes/{name}/dirs`), the machine, the agent and the MCP servers, and sends `POST /api/v1/sessions`. The last choices are remembered through `Platform.storage`.
- Trees from `GET /api/v1/trees` are grouped by `TreeCard.group`, each row with the root's summary, its question or caption, task counts, branch and machine, cost and an action.
- Tests: starting a session posts the request and opens it; the groups match the seeded trees; a choice is remembered after a reload.
- Deviation: rows show the machine but not the branch. No API field holds a session's working branch, and reading it means a `git_state` call through the executor for every tree on every poll. The Edits view (S18) shows the branch for one session.
- Deviation: the repository URL and ref are text fields. The recent list makes a source one tap after its first use.

- [x] **S11 — The session: chat with the lead, crew and questions**

As the reader, I want to talk to the lead, see what its agents do, and answer its questions.

- The session screen opens `GET /api/v1/sessions/{id}/crew/stream` and applies frames as `2026-11-12-client-api.md` states: `snapshot` replaces the crew, each other frame replaces what it names, `delta` adds to the member's live paragraph.
- The header shows the goal, the state, machine, folder and branch, the task count, files changed, cost and time, and active subagents. One chip sets permission through `PATCH /api/v1/sessions/{id}`. A ⋯ menu holds fork, clear context, stop and end.
- The thread shows the root's items. Subagent work and tool calls are folded, and one tap opens each fold. Markdown renders with `react-markdown` without raw HTML, and mermaid fences render as diagrams.
- When the root asks the reader a question, the composer becomes the question with its options, and the reader can answer, reject through `POST .../reject`, or reply in words.
- Each agent's own thread and Log open from the sidebar. The Log reads `/events` and pages back with `/events/history`.
- Tests: Playwright opens a seeded session, sends a message, answers a seeded question, forks and clears; component tests apply a `snapshot` then a `members` frame and a `delta`.
- Deviation: the header shows the machine and folder but not the branch, for the reason given under S10. The Edits view (S18) shows it.

- [x] **S12 — Setup: machines, agents, skills and MCP**

As the operator, I want everything that comes with every session on one page.

- Machines from `GET /api/v1/nodes`: health, sessions and the node's version against the control plane's, with an update through `POST /api/v1/nodes/{name}/update`.
- Agents from `GET /api/v1/personas`, read-only: name, model, permission and description.
- Skills: the repos from `/api/v1/skills/repos`, with add, enable, update and remove.
- MCP servers from `/api/v1/mcp/servers`, with add, enable, sign in, retry and remove.
- Tests: Playwright adds and removes a skill repo and an MCP server against the seeded router.
- Deviation: `NodeHealth` gains `control_plane_version` and `sessions`, the node's sessions that have not stopped, and `PersonaSummary` gains `model` and `permission`, so the page reads them from the API.
- Deviation: the MCP OAuth callback redirects the browser to `/setup` once the server is authorized. A failed callback still answers with the error.
- Deviation: adding a skill repo or an MCP server takes text fields: a repository name, a URL and credentials have no list to choose from.
- Note: `Platform` gains `openUrl`, which sign-in uses to open the server's authorization page in the same tab.

- [x] **S13 — Installable, offline shell and push**

As the reader, I want the app on my phone's home screen with notifications.

- `vite-plugin-pwa` builds the manifest and a service worker that keeps one build and answers only when the control plane does not.
- `Platform.notifications` subscribes through `GET /api/v1/push/key` and `POST` and `DELETE /api/v1/push/subscriptions`. A notification opens `/work/s/:id`.
- The app badge shows the count of trees that need the reader.
- Tests: the manifest names the icons; the worker answers `/` offline after one load; the subscribe call carries the key.
- Once this story is done, `2026-10-08-terminal-crew-view.md` and the other ADRs about the terminal client gain a superseded note, and `CLAUDE.md` and the README describe the new structure.

### Phase 3 — New features from the design

- [x] **S14 — Secrets by name**

As the reader, I want agents to use secrets by name without ever seeing a value, so a secret cannot leak through the model.

- A `secrets` table holds `name` (`[A-Z][A-Z0-9_]*`), `value`, `created_at_secs`, `updated_at_secs`, `last_used_at_secs` and `uses`.
- `GET /api/v1/secrets` lists names, timestamps and uses, never values. `PUT /api/v1/secrets/{name}` sets a value. `DELETE /api/v1/secrets/{name}` removes one. `cors_layer` in `cors.rs` gains `PUT` in its allowed methods.
- The `shell` tool gains `secrets: string[]`, the names its command needs. The control plane resolves them and sends the values with the call. `start_shell` in `bosun-executor` sets each as an environment variable of the command only. An unknown name fails the call with an error that names it.
- Before a tool result is stored or sent to the model, the control plane replaces every secret value it contains with `[secret NAME]`.
- The tool's description tells the model to refer to a secret as `$NAME` in the command.
- Setup lists the secrets with add, replace and remove, and shows where and how often each was used.
- Tests: the list never contains a value; a shell call with `secrets: ["GITHUB_TOKEN"]` sees the variable and one without it does not; output that prints the value is stored with `[secret GITHUB_TOKEN]`; an unknown name fails the call.
- Note: the node still inherits its own environment. Moving `github_token`, model keys and MCP credentials into the table is out of scope.

- [x] **S15 — Parked work, search and Since you left**

As the reader, I want older work kept in view and one summary of what changed while I was away, so nothing goes stale and nothing pings me.

- `TreeGroup` becomes `NeedsYou`, `Working`, `ToReview` and `Parked`. A tree with no activity for `parked_after_days` (in `serve.toml`, default 3) that does not need the reader and is not working is `Parked`. Other idle trees are `ToReview`.
- `GET /api/v1/trees?q=` matches the query against each tree's summary, brief and first prompt.
- A `reader` row stores `seen_at_ms`. `PUT /api/v1/reader` sets it, and `GET /api/v1/reader/since` returns, since that time, how many trees finished, how many need the reader, the decisions made without the reader, and the cost.
- The Work list shows the four groups, the search box and the Since you left card. Opening Work sets `seen_at_ms` once the reader leaves the Work list.
- Tests: a tree idle for 4 days is `Parked` and one idle for 1 day is `ToReview`; the query finds a tree by its summary; `since` counts only what happened after `seen_at_ms`.
- Note: a tree's activity time is the newest loop activity of any member other than a dropped wake, else the root's creation. `PUT /api/v1/reader` takes no body: the control plane stores its own time. The search matches the summary or prompt of any session of a tree. A tree counts as finished when it is `ToReview` or `Parked` now and its activity time is after `seen_at_ms`. `decisions_alone` is always 0 until S17 records decisions.

- [x] **S16 — Questions with several parts and recommended options**

As the reader, I want a question to give each option with its reasons and the agent's recommendation, so I can decide quickly.

- The `ask` tool's arguments become `{questions: [{message, options: [{label, detail?, recommended?}]}], child_id?}`. A single `message` with string `options` is still accepted and read as one question.
- `Block::Ask` stores the questions and one answer for each. The reader answers through `POST /api/v1/sessions/{id}/messages` with `answers: [{question, option?, text?}]`.
- The question card shows "Question 1 of 2", each option with its detail behind "More context", the recommended option marked, and "Other: answer in your own words".
- Tests: an ask with two questions stores both and takes two answers; the old shape is read as one question; the crew item carries the questions.

- [x] **S17 — Decisions as records**

As the reader, I want every key decision recorded with its reasons, so I can decide with the agent up front or correct the course later.

- A `decide` tool records a decision the agent makes alone: `{title, why, options_considered?: string[], files?: string[]}`. Which decisions count is left to the persona and its skills.
- A `decisions` table holds `id`, `root_id`, `session_id`, `title`, `why`, `options_considered`, `files`, `made` (`alone` or `with_reader`), `state` (`open`, `kept`, `changed`) and `created_at_ms`. An answered question is stored as a decision made `with_reader`.
- `GET /api/v1/sessions/{id}/decisions` lists a tree's decisions. `PATCH /api/v1/decisions/{id}` sets `state: kept`. `POST /api/v1/decisions/{id}/change` with `{instruction}` sets `changed` and sends the root a message that names the decision. `POST /api/v1/decisions/{id}/messages` sends the root a message about the decision.
- The crew gains a `decision` item, and `TreeCard` gains the count of open decisions made alone.
- `GET /api/v1/reader/since` counts the decisions made `alone` after `seen_at_ms` in `decisions_alone`.
- The Decisions view filters by need you, made without you and made with you, and each card offers Keep, Change and a chat.
- Tests: `decide` stores a record and a crew item; Keep and Change set the state; Change sends the root a message; an answered question appears as made `with_reader`.
- Note: a decision made with the reader starts `kept`. A question answered part by part gives one decision for each part; one answered in words gives one decision for the whole question. An answer is recorded where the store records it on the ask, so a plain message to the root's own open question, sent without `answers`, records no decision.
- Note: `PATCH /api/v1/decisions/{id}` takes only `kept`. Open becomes kept or changed, kept becomes changed, and any other move is `decision_state_invalid`. An unknown id is `decision_not_found`. Each decision carries `needs_reader`, `can_keep` and `can_change`, and `CrewView.decisions` and `GET /api/v1/sessions/{id}/decisions` carry the decisions with `need_you` and `made_alone`. The open question is counted on its own, not as a decision.

- [x] **S18 — Edits: changes, checks, push and pull request**

As the reader, I want to see a session's changes and ship them from one place.

- `GET /api/v1/sessions/{id}/changes` reads the session's working copy with `git_state` and returns the commits ahead of main with pushed or not, the files not committed, and each changed file with its line counts.
- A new executor operation, `git_diff`, returns one file's diff against the fork point. `GET /api/v1/sessions/{id}/changes/diff?path=` serves it, cut to `MAX_DIFF_LINES`.
- `GET /api/v1/sessions/{id}/pull-request` reads the branch's pull request, its checks and its review through `GitHubClient`.
- `POST /api/v1/sessions/{id}/push` runs `git push` on the node with the `GITHUB_TOKEN` secret from S14. `POST /api/v1/sessions/{id}/pull-request` with `{title, body}` opens one.
- The Edits view shows the counts, the checks, Push and Open PR, each file's diff folded, and a chat about each file that sends the root a message naming the path.
- Tests: `changes` over a seeded `git_state` reply lists commits and files; `diff` cuts a long diff; push without the secret fails with a code that names it.
- Note: push, reading the pull request and opening one all use the `GITHUB_TOKEN` secret; `github_token` stays for skill repos only. The reasons are in `../adrs/2026-12-04-edits-push-and-pull-requests.md`. Push runs through a new executor operation, `git_push`, with fixed arguments and a credential helper scoped to `https://github.com`; the session's permission does not gate it. Without the secret, Open PR and a push to GitHub over HTTPS fail with `github_token_missing`, an SSH `origin` pushes without it, and `GET .../pull-request` answers `unavailable: no_token`. Reading the pull request counts no use of the secret. Open PR is offered once `origin` has the branch. The agent loop now answers any tool name that is neither canonical nor an advertised MCP tool with `unknown tool` instead of sending it to the node, so a model cannot call `git_state`, `git_diff` or `git_push`.
- Note: `bosun_common::project` is now `bosun_common::git_state`, it uses the crew's `FileOp`, and `GitState.changed` became `files`, each with line counts against the fork point. The chat about a file is `POST /api/v1/sessions/{id}/changes/messages` with `{path, content}`. The Edits view polls the changes every 15 seconds and the pull request every minute, only while it is open.
- Deviation: the chat about a file sends the message and says it was sent; the lead's answer comes in the transcript, not under the file. No route keeps a per-file thread.
- Note: the diff is cut to `MAX_DIFF_LINES` (100) from `bosun_common::crew`; a longer diff shows its first lines. The view shows the branch.

- [x] **S19 — Machine choice**

As the reader, I want Bosun to pick a free machine when I do not care which.

- `CreateSessionRequest.node` becomes optional. With none, the control plane picks the up node with the fewest running sessions, and the response names it. With no node up, the request fails with `no_node_available`.
- The start box offers "Any free machine" first.
- Tests: two up nodes with 2 and 0 sessions pick the second; no up node fails with the code.
- Deviation: the count is of sessions that have not stopped, so waiting and interrupted sessions count as well as running ones. It is the same count `NodeHealth.sessions` shows.
- Deviation: a folder source with no node is refused with `folder_needs_node` (400), because a folder belongs to one machine.

## Acceptance measures

| Measure | Before | Target |
|---|---|---|
| User clients | web pane and terminal client | one React front end |
| Top-level screens | eleven tabs | Work and Setup |
| Routes a client needs outside the schema | some, plain types in two clients | none |
| Secret values visible to the model | every value the shell prints | none |
| Work not touched for 3 days | mixed into the idle list | its own Parked group |
| Decisions made alone | in the transcript only | records with keep and change |
| Release artifacts | one binary | one binary |

## Out of scope

- The Tauri app. The front end only keeps its platform code behind `Platform`.
- A spending limit. Cost is shown, not capped.
- Authentication and a second user.
- Moving `github_token`, model keys and MCP credentials into the secrets table.
- A terminal client. One can return later as another client of the API.
- Streaming the Work list. It polls `GET /api/v1/trees`.
