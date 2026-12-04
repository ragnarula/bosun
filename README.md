# Bosun

A persistent, distributed harness for AI coding jobs.

Bosun runs coding jobs on any infrastructure. A job arrives from an issue
tracker, from a change waiting for review, from a schedule, or from a person
typing a request. Bosun runs it on one of your machines, gives the agent the
standards you have set, and reports what happened. The job runs in the
background on that machine, so closing your terminal does not stop it, and each
job gets its own agent, working copy and permission, so one job does not disturb
another.

Capacity grows with the machines you add: each one runs its own node and dials
out to the control plane, so no machine needs an open inbound port.

Bosun is written in Rust. Sessions run on your control plane, tool calls
execute on the node the session works on, and you drive sessions through the
client API. The React web front end, served by the control plane, has two
places. Work starts sessions, lists every tree, and opens a session's chat
with the lead, its crew, its questions, its decisions and its edits. Setup shows the machines, the
agents, the skill repositories, the MCP servers, the secrets and this
device's notifications. Over HTTPS it installs as an app that opens offline.

## Status

Single-user MVP. One control plane holds every session: there is no security
model, no scheduler, and no automatic placement yet, so run it on a network you
trust and name the node each job runs on.

Shipped so far:

- **Sessions that outlive the client.** A session runs on the control plane and
  its node, so it keeps running when a client disconnects, and a client can
  reconnect to it through the client API.
- **Sessions in a tree.** A session spawns children and names the node and
  directory each one runs on, and a child can spawn its own. A child reports to
  its parent by ending its turn. The reader talks to the root only. The
  control plane serves the tree as a crew at `/api/v1/sessions/{id}/crew`: the
  chain of command and the orders, reports and questions between agents.
- **Decisions as records.** An agent records a key decision it made alone with
  the `decide` tool, and an answered question is kept as a decision made with
  the reader. The reader keeps or changes each decision, or writes to the lead
  about it, from the session's Decisions view.
- **Edits.** The session's Edits view shows the branch, its commits and each
  changed file's diff, with the pull request's checks. The reader pushes and
  opens a pull request from there with the `GITHUB_TOKEN` secret, and writes
  to the lead about any file.
- **Machine choice.** A new session runs on the machine the reader names, or,
  when the reader names none, on the up machine with the fewest sessions. A
  session in an existing folder runs on the folder's machine.
- **Forks.** `POST /api/v1/sessions/{id}/fork` forks a session's conversation
  into a new root session. The fork keeps the same model, persona, permission,
  MCP servers and thread, and gets its own clone of the same repository; the
  original is left as it was.
- **Context control.** The transcript states the session's context size once a
  turn, from half the window up, so the session can see how close it is to
  compaction. A session can also clear its own context, giving a reason, and
  continue from a fresh prompt; the reader's transcript keeps everything. The
  reader can clear the session's context too, with
  `POST /api/v1/sessions/{id}/clear`: the session waits for the reader's next
  message, which starts the new thread.
- **Remote skill packages.** Skills come from GitHub repositories the operator
  manages through `/api/v1/skills/repos`, and reach sessions through the
  `skill` tool.
- **MCP support.** The control plane connects to external MCP servers over
  HTTP. The operator manages the server list through `/api/v1/mcp/servers` and
  chooses each session's servers when it is created, and the chosen servers'
  tools reach the model beside the canonical tools.
- **Secrets by name.** The reader stores secrets through `/api/v1/secrets` or
  in Setup. A shell command names the secrets it needs and gets their values
  as environment variables. Before a tool result is stored or sent to the
  model, the control plane replaces each stored value with `[secret NAME]`.
  Values are stored in plain text; see
  [the secrets ADR](docs/adrs/2026-12-04-secrets-by-name.md) for the limits.
- **Session summaries.** Each session's own model writes a one-line description
  of what the session is for and what it is doing now. The session's loop
  refreshes it once the session goes idle.
- **Push notifications.** The control plane sends a Web Push notification to
  every subscribed browser when a session tree asks a question or completes
  its tasks. Turn them on in Setup, under "Notifications on this device". A
  notification opens the tree, and the app's icon shows how many trees need
  you.
- **Updates.** Nodes converge on the control plane's version, and a deployment
  re-issues the call each working session had in flight, once. The CLI
  self-updates from GitHub Releases.

The current sprint and the planned roadmap are tracked in
[docs/sprints](docs/sprints/).

## How it works

- **Control plane** (`bosun serve`) runs one agent loop per session, keeps the
  session store, manages skill repositories and MCP servers, and holds one
  shared connection per enabled MCP server.
- **Nodes** (`bosun node`) dial out to the control plane, one node per machine.
  Each session runs its tools in-process on the node, scoped to the session's
  working copy and permission.
- **The client API** is under `/api/v1/`, with errors as JSON codes and a JSON
  Schema at `/api/v1/schema.json`; see
  [the client API ADR](docs/adrs/2026-11-12-client-api.md) and
  [error handling](docs/developer/error-handling.md).
- **Sessions** hold their own transcript, store, and model calls. Tool output
  streams back to the client live; assistant text renders as markdown.
- **Skills** are packages fetched from GitHub repositories the operator adds
  through the client API, stored in the session store, and loaded on demand
  through the `skill` tool beside the working copy's own skills. Versions are
  commit SHAs; an update re-resolves the tracked ref and replaces the packages.

## The crew

A session and the sessions it spawns are a crew. The root session is the lead.
You give the lead its instructions, and the lead gives orders to the agents it
spawns. Each of those agents can spawn its own. Every agent reports to the
agent that spawned it. A question climbs the chain to you, and your answer goes
straight back to the agent that asked it. A question can have several parts.
Each option says why it matters, and the agent marks the one it recommends.

- **Chat** is your conversation with the lead. It shows the lead's orders as
  cards, with one row for each agent and its state, and each report from an
  agent as one line. A question that came up the chain names the agent that
  asked it and the path to you. The message box sends to the lead only.
- **Crew** shows the chain of command as a tree. Each agent has its name,
  its persona, its state and what it is doing now. Below the tree, Flow lists
  every order, report, question and answer between the agents, newest first.
- **A crew member's screen** opens from the tree, an order row or Flow. It
  shows that agent's own thread and its Log. It has no message box: to change
  an agent's work, tell the lead. **Ask Lead** opens Chat with the agent's name
  in the message box.

The control plane builds the crew and serves it on one stream that a client
draws; see [the client API ADR](docs/adrs/2026-11-12-client-api.md). The crew
holds the newest 500 messages of the tree; each agent's Log holds its whole
history.

## Requirements

- [Rust](https://rustup.rs/) stable, with edition 2024 support, to build from
  source.
- [Node.js](https://nodejs.org/) 22.12 or later, with npm, to build from
  source. The build compiles the web front end in `web/` and puts it in the
  binary.
- Rust nightly, for formatting. The options in `rustfmt.toml` are nightly-only,
  so the pre-commit hook runs `cargo +nightly fmt`.

## Install

Each release publishes one archive per platform, with a `.sha256` file beside
it:

- Linux: `x86_64` and `aarch64`, statically linked against musl
- macOS: `x86_64` and `aarch64`
- Windows: `x86_64`

Download the archive for your platform from the
[latest release](https://github.com/ragnarula/bosun/releases/latest), unpack
it, and put `bosun` on your `PATH`. `bosun update` then updates the binary to
the control plane's version. To run from source instead, see
[Build and test](#build-and-test).

## Run

A working setup has a control plane and at least one node. Clients drive
sessions through the client API. Config files are TOML; commented templates live in
[`cmd/bosun/settings/`](cmd/bosun/settings/). A control plane also needs at
least one model and one persona, as
[`cmd/bosun/settings/serve.toml`](cmd/bosun/settings/serve.toml) describes.

```sh
# 1. Control plane. Models and their API keys are configured here.
bosun serve --config cmd/bosun/settings/serve.toml

# 2. A node on the machine that does the work.
bosun node --config cmd/bosun/settings/node.toml

# 3. Update this binary to the control plane's version, or ask nodes to update.
bosun update
bosun update node-1
```

`bosun update` reads the control-plane URL from `--cp-url`, then
`BOSUN_CP_URL`, then `cp_url` in `~/.config/bosun/config.toml`, then the default
`http://127.0.0.1:8090`.

## Repository layout

| Path | Purpose |
|---|---|
| `cmd/bosun` | The `bosun` binary: control plane, node daemon, and updater |
| `crates/bosun-control` | Control plane: agent loops, session API |
| `crates/bosun-node` | Node daemon: session and executor management, polling |
| `crates/bosun-agent` | Agent loop and model-provider streaming |
| `crates/bosun-executor` | Per-session executor and its tool set |
| `crates/bosun-common` | Shared types, config, and protocol framing |
| `crates/bosun-store` | SQLite session store |
| `web` | The web front end: React, TypeScript and Vite |

## Build and test

```sh
cargo build --release
cargo test
cargo clippy --workspace
cargo +nightly fmt --check
```

`cargo build` runs `npm ci` and `npm run build` in `web/`, and the control
plane serves the result at `/`. The front end has its own checks:

```sh
cd web
npm run lint
npm test
```

The browser checks in `web/e2e/` run in Chromium against the real router; see
[docs/developer/workflows/running-tests.md](docs/developer/workflows/running-tests.md).

The binary lands at `target/release/bosun`. The repository also ships
pre-commit hooks that run formatting, clippy, and `cargo deny`; see
[docs/developer/workflows/setup.md](docs/developer/workflows/setup.md).

## Documentation

- [Developer standards](docs/developer/README.md): the rules to follow while
  writing code here, and the procedures around it.
- [Architecture decisions](docs/adrs/): the ADRs behind the current design.
- [Sprint notes](docs/sprints/): how the project got here and where it is
  going.

## Contributing

Set up a development environment with
[docs/developer/workflows/setup.md](docs/developer/workflows/setup.md), then
read [docs/developer/README.md](docs/developer/README.md) before you change
code.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT](LICENSE-MIT) at your option.
