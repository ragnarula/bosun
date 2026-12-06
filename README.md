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

Bosun is written in Rust. Sessions run on your control plane, tool calls execute
on the node the session works on, and you drive sessions through the client API.
People sign in through an identity provider, and each person works in their own
team, with the team's own model keys, model connections and machines. The React
web front end, served by the control plane, has two places. Work starts
sessions, lists every tree, and opens a session's chat with the lead, its crew,
its questions, its decisions and its edits. Setup shows the machines, the
agents, the models with their connections and keys, the skill repositories, the
MCP servers, the secrets and this device's notifications. Over HTTPS it
installs as an app that opens offline.

## Status

One control plane serves several people. Each person has a personal team of
one, and a team's sessions, keys, secrets and machines are hidden from every
other team. Shared teams and shared sessions are not built yet. The operator
can read every team's transcripts, which are not sealed at rest.

Shipped so far:

- **Teams and sign-in.** People sign in through OpenID Connect or GitHub, and
  Bosun keeps no password. A first sign-in needs an invitation from the
  operator. Every client route that reads or changes team data is under
  `/api/v1/teams/{team}/`, and the store keeps every team's rows apart with
  row-level security in one Postgres database.
- **Model keys per team.** Each team adds its own key for each model provider
  in Setup, Models. Every model call uses the team's key, and no route returns
  it. Keys and secrets are sealed at rest with a key for each team.
- **Team model connections.** The operator defines the model slots that
  agents name, with or without a default endpoint. A team can add its own
  connections, each a provider kind, a base URL and a key, and map each slot
  to a connection and a model name in Setup, Models. A team's base URL must
  reach a public address, unless the operator sets
  `allow_private_model_urls`. A call through a team model without prices has
  an unknown cost.
- **Machines per team.** A team enrols a machine with a one-time token, and
  the machine runs only that team's sessions.
- **Sessions that outlive the client.** A session runs on the control plane and
  its node, so it keeps running when a client disconnects, and a client can
  reconnect to it through the client API.
- **Sessions in a tree.** A session spawns children and names the node and
  directory each one runs on, and a child can spawn its own. A child reports to
  its parent by ending its turn. The reader talks to the root only. The control
  plane serves the tree as a crew at `/api/v1/teams/{team}/sessions/{id}/crew`:
  the chain of command and the orders, reports and questions between agents.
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
- **Forks.** `POST /api/v1/teams/{team}/sessions/{id}/fork` forks a session's
  conversation into a new root session. The fork keeps the same model, persona,
  permission, MCP servers and thread, and gets its own clone of the same
  repository; the original is left as it was.
- **Context control.** The transcript states the session's context size once a
  turn, from half the window up, so the session can see how close it is to
  compaction. A session can also clear its own context, giving a reason, and
  continue from a fresh prompt; the reader's transcript keeps everything. The
  reader can clear the session's context too, with
  `POST /api/v1/teams/{team}/sessions/{id}/clear`: the session waits for the
  reader's next message, which starts the new thread.
- **Remote skill packages.** Skills come from GitHub repositories the operator
  manages through `/api/v1/teams/{team}/skills/repos`, and reach sessions
  through the `skill` tool.
- **MCP support.** The control plane connects to external MCP servers over HTTP.
  The team manages the server list through `/api/v1/teams/{team}/mcp/servers`
  and chooses each session's servers when it is created, and the chosen servers'
  tools reach the model beside the canonical tools.
- **Secrets by name.** The reader stores secrets through
  `/api/v1/teams/{team}/secrets` or in Setup. A shell command names the secrets
  it needs and gets their values as environment variables. Before a tool result
  is stored or sent to the model, the control plane replaces each stored value
  with `[secret NAME]`. Values are sealed at rest; see
  [the secrets ADR](docs/adrs/2026-12-04-secrets-by-name.md) for the limits.
- **Session summaries.** Each session's own model writes a one-line description
  of what the session is for and what it is doing now. The session's loop
  refreshes it once the session goes idle.
- **Push notifications.** The control plane sends a Web Push notification to
  every browser subscribed in a team when one of the team's session trees asks a
  question or completes its tasks. Turn them on in Setup, under "Notifications
  on this device". A notification opens the tree, and the app's icon shows how
  many trees need you.
- **Updates.** Nodes converge on the control plane's version, and a deployment
  re-issues the call each working session had in flight, once. The CLI
  self-updates from GitHub Releases.

The current sprint and the planned roadmap are tracked in
[docs/sprints](docs/sprints/).

## How it works

- **Control plane** (`bosun serve`) runs one agent loop per session, keeps the
  session store in Postgres, signs people in, manages skill repositories and
  MCP servers, and holds one shared connection per enabled MCP server.
- **Nodes** (`bosun node`) dial out to the control plane, one node per machine.
  Each node belongs to one team and sends its node token on every request.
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

A working setup has a Postgres database, a control plane and at least one
node. Config files are TOML; commented templates live in
[`cmd/bosun/settings/`](cmd/bosun/settings/), and
[docs/developer/config.md](docs/developer/config.md) describes every field.

The control plane needs:

- `database_url`: a Postgres database, reached as the `bosun_app` role, and
  `database_owner_url` for the role that owns the tables, so boot applies the
  migrations.
- `master_key`: an environment variable that holds 32 random bytes in base64,
  made with `openssl rand -base64 32`.
- `public_url` and at least one `[[identity_providers]]` entry, OpenID
  Connect or GitHub, so people can sign in.
- At least one model slot and one persona. A slot holds no API key: each
  team adds its own in Setup, Models.

```sh
# 1. Control plane.
export BOSUN_DATABASE_URL=postgres://bosun_app:<password>@<host>/bosun
# The first boot applies the migrations with database_owner_url: uncomment it
# in serve.toml, and set the role that owns the tables.
export BOSUN_DATABASE_OWNER_URL=postgres://<owner>:<password>@<host>/bosun
# Make the master key once and keep it: a changed key cannot open the
# stored keys and secrets.
export BOSUN_MASTER_KEY=<the key from openssl rand -base64 32>
bosun serve --config cmd/bosun/settings/serve.toml

# 2. An invitation link for the first person. Their first sign-in with it
#    creates their account and their personal team.
bosun serve --config cmd/bosun/settings/serve.toml admin invite

# 3. A node on the machine that does the work. The token comes from Setup,
#    Machines, Add machine. Later starts need no --join.
bosun node --config cmd/bosun/settings/node.toml --join <token>

# 4. Update this binary to the control plane's version.
bosun update
```

A node's `cp_url` must be `https`, or `http` only to `localhost`, `127.0.0.1`
or `::1`. Nodes update themselves to the control plane's version. Setup,
Machines in the web front end sends an update to a node.

`bosun update` reads the control-plane URL from `--cp-url`, then
`BOSUN_CP_URL`, then `cp_url` in `~/.config/bosun/config.toml`, then the default
`http://127.0.0.1:8090`.

To move a single-user release that kept its data in SQLite to this one, follow
[Upgrading from a single-user release](docs/developer/config.md#upgrading-from-a-single-user-release).
For a local setup in Docker, see [deploy/dev/README.md](deploy/dev/README.md).

## Repository layout

| Path | Purpose |
|---|---|
| `cmd/bosun` | The `bosun` binary: control plane, node daemon, and updater |
| `crates/bosun-control` | Control plane: agent loops, session API |
| `crates/bosun-node` | Node daemon: session and executor management, polling |
| `crates/bosun-agent` | Agent loop and model-provider streaming |
| `crates/bosun-executor` | Per-session executor and its tool set |
| `crates/bosun-common` | Shared types, config, and protocol framing |
| `crates/bosun-store` | Postgres store: one team's rows, the service tables and the migrations |
| `web` | The web front end: React, TypeScript and Vite |

## Build and test

```sh
cargo build --release
# Tests that use a store need Postgres: see deploy/dev/README.md.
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
