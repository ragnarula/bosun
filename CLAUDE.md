# CLAUDE.md

## Vision

Bosun sends software work to AI agents and runs them on machines you own. Work arrives from an issue tracker, from a change waiting for review, from a schedule, or from a person typing a request. Bosun finds a machine, starts an agent there, gives it the standards you have set, and reports what happened. Each agent works on its own machine, so no agent affects another.

This repository builds Bosun in Rust. The current sprint targets a single user, with no security and no scalability: Bosun runs one agent loop per session on the control plane, executes tools on the node the session works on, and the user drives sessions through the client API.

Current state: Sprint 017 is complete. Bosun is an API with one client. The `bosun` binary has three commands: `serve`, `node` and `update`. Sessions run on the control plane: a per-session agent loop drives the provider API, and tool calls execute on the node through the executor. The client routes are under `/api/v1/` and the node routes under `/node/v1/`, every error is JSON with a code, and `/api/v1/schema.json` describes what the client routes take and send. The React front end in `web/` gets its TypeScript types from that schema (a test keeps it in `web/src/api/schema.json`), `cargo build` builds it with npm, and the control plane embeds it and serves it at every path outside `/api/` and `/node/`. Its platform code is behind `Platform` in `web/src/platform/`, and `cors_origins` in `serve.toml` lets a front end on another origin call the API. The front end has two places. Work has a start box (goal, a repository or a folder on a machine, the machine or any free machine, the agent and the MCP servers), a Since you left card, a search, and every tree grouped as Needs you, Running, To review or Parked (no activity for `parked_after_days`). A session that names no node runs on the up node with the fewest sessions that have not stopped; a folder needs its node. A session's screen draws its tree's crew from `/api/v1/sessions/{id}/crew` and its stream: the lead's thread, the crew, questions with several parts and recommended options, each agent's thread and Log, Decisions and Edits. Agents record decisions made alone with the `decide` tool, answered questions become decisions made with the reader, and the reader keeps or changes each one. Edits shows the root's branch, commits and diffs, and pushes and opens pull requests with the `GITHUB_TOKEN` secret. Setup shows machines with their versions and updates, agents, skill repositories, MCP servers, secrets and push notifications. Secrets live in the store by name: a `shell` call names the ones it needs, the node sets them as environment variables of that command only, and stored values are replaced with `[secret NAME]` before a tool result is kept or sent to the model. Sessions also have summaries, forks, clear context, remote skill packages through the `skill` tool and MCP tools from the servers chosen at creation. The front end installs as an app, works offline from its kept shell, and shows push notifications when a root asks a question or a tree's tasks are done. The front end follows the mobile-first principles in `docs/developer/web-ui-principles.md`. The sprint plan is in `docs/sprints/017-api-first-react-front-end.md`.

## Development

Use the `bosun-development` skill before designing a solution or writing any code. It points at the engineering principles and coding standards that govern the change.

## Communication

Use simple, direct language. Use the active voice. Avoid metaphors. Keep the English simple enough for non-native speakers. Do not dramatise.

This applies everywhere: written docs, code, comments, commit messages, and replies to the user.
