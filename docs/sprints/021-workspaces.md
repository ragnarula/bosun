# Sprint 021 — Workspaces the agents set up as they work

A person starts a conversation with a goal only. The agents provision sandboxes, make workspaces on them or on a machine the person named, clone repositories into the workspaces, and hand work to each other. Every agent in the conversation sees the same list of machines, workspaces and clones, late in each request, with each workspace's note and who made each entry and when. Every tool call that works on a machine names the machine and an absolute path.

The requirements are in `docs/prds/workspaces.md`. This plan is one design for them.

Status: **complete**.

## Confirmed decisions

From the PRD:

- **A workspace is a path on a machine.** A clone is a subdirectory of a workspace. A machine is a sandbox or a persistent machine.
- **A tool call names the machine and an absolute path.** There is no default machine and no default directory. `shell` names the directory the command runs in.
- **A persistent machine is used only when the person named it.** On it, every path of every call, and every workspace and clone, is inside its browse roots. A path outside them is refused with an error that names them.
- **The agent chooses the paths.** A workspace at a path that does not exist is made; at an existing directory it is that directory. A clone into a name that already exists in the workspace is refused.
- **Every persona has `provision`**, the read-only ones included, with the setup tools. A read-only persona's file tools still refuse writes.
- **At most 3 sandboxes per conversation**, counted across all its agents.
- **Notes are on workspaces only.** Any agent in the conversation can write one.
- **Bosun does not decide how agents share a workspace.**
- **Old sessions are converted** (PRD R27).

Design choices this plan makes:

- **A conversation is a root session and its descendants.** Machines, workspaces and clones belong to the root session's id, `conversation_id`. Every agent in the tree reads and writes the same rows.
- **One executor per session per machine.** It starts on the session's first call on that machine and serves every path there. Its root is `/` on a sandbox, and the browse roots on a persistent machine. It replaces the executor per session that runs in one directory.
- **The tunnel routes a call by session and machine.** A call goes to the named machine's tunnel, to that session's executor on it.
- **The list is part of the session context block**, which is appended after the thread (`session_context` in `crates/bosun-agent/src/prompt.rs`), as the todo list and the live children are. It is rebuilt from the store at each request. The system prompt keeps no place line.
- **Setup tools, one per action:** `provision`, `release`, `workspace`, `clone`, `remove` and `note`. `provision` with no template lists the templates and the persistent machines that are up.
- **`remove` deletes only what Bosun made.** It deletes a clone's directory, and a workspace's directory when the workspace tool made it. A workspace at an existing directory is only forgotten. On a sandbox, `release` destroys the whole machine.
- **Edits works per clone.** Each clone has its own branch, changes, push and pull request.
- **`sessions.node` and `sessions.dir` stay for one release**, written by the conversion and read by nothing new, then a later migration drops them.

## Tools

The tools that work on a machine, with their new required arguments:

| Tool | Machine argument | Path arguments |
|---|---|---|
| `shell` | `machine` | `dir`: where the command runs |
| `file_read`, `file_write`, `edit` | `machine` | `path`: the file |
| `grep` | `machine` | `path`: the file or directory to search |
| `glob` | `machine` | `dir`: the directory the pattern starts in |
| `history_read` | `machine` | `path`: a directory inside the repository |
| `webfetch` | `machine` | none |

The setup tools:

| Tool | Arguments | What it does |
|---|---|---|
| `provision` | `template` (optional) | Makes a sandbox and answers its machine name. With no template, lists the templates and the persistent machines that are up. |
| `release` | `machine` | Destroys a sandbox of the conversation, and forgets its workspaces and clones. |
| `workspace` | `machine`, `path`, `note` | Makes a workspace at `path`, or uses the directory already there. |
| `clone` | `machine`, `workspace`, `repo`, `ref` (optional), `name` (optional) | Clones `repo` into `<workspace>/<name>`. `name` defaults to the repository's name. |
| `remove` | `machine`, `path` | Removes the workspace or clone at `path`. |
| `note` | `machine`, `path`, `text` | Replaces the note of the workspace at `path`. |

## What the agent sees

The session context block gains a section like this, for every agent of the conversation:

```
Workspaces of this conversation:
- machine sandbox-3f2a (sandbox, template lanyard-vm, made by architect s-41 at 2026-12-28 10:02 UTC)
  - /home/dev/fix-timeout (made by architect s-41 at 10:03 UTC)
    note: reproduce the client timeout against the service
    - lanyard-rs: github.com/ragnarula/lanyard-rs at main (made by builder s-52 at 10:05 UTC)
    - client: github.com/ragnarula/lanyard-client at main (made by builder s-52 at 10:06 UTC)
- machine egadd (persistent, named by the person)
  - /home/rag/code/active/lanyard-rs (made by architect s-41 at 10:08 UTC)
    note: compare with the local checkout
Sandboxes: 1 of 3.
```

A conversation with none says: `This conversation has no machines yet.`

## User stories in implementation order

### Phase 1 — Store

- [x] **S1 — Machines, workspaces and clones in the store**

As an agent, I want the conversation's machines, workspaces and clones recorded, so every agent and the person see the same place, and a restart keeps it.

- Migration 10 adds `workspaces (team_id, id, conversation_id, machine, path, note, made_dir, created_by, created_at_secs)` and `clones (team_id, id, workspace_id, name, repo_url, git_ref, created_by, created_at_secs)`, each a team table with row-level security, and both in the `TEAM_TABLES` test list.
- `sandboxes` gains `conversation_id`. `created_by` on every row is the session id of the agent that made it; the list resolves it to the persona.
- `workspace` is unique on `(team_id, conversation_id, machine, path)`, and a clone on `(workspace_id, name)`.
- Store functions: `conversation_place(conversation_id)` returns machines, workspaces and clones in one read; `create_workspace`, `create_clone`, `remove_workspace`, `remove_clone`, `set_workspace_note`.
- Tests: the place of one conversation never shows another's; two teams cannot see each other's rows; the unique keys refuse a second workspace at one path and a second clone with one name.

- [x] **S2 — At most 3 sandboxes per conversation**

As a team, I want a conversation to have at most 3 sandboxes at once, so one conversation cannot run up the team's compute.

- `create_sandbox` counts the conversation's sandboxes that are provisioning or ready, in the same statement as the insert, and refuses a fourth.
- The refusal names each sandbox and the agent that made it.
- Tests: a fourth is refused; after a release, a new one is allowed; two calls at once cannot pass the limit.

- [x] **S3 — Old sessions converted**

As a person with sessions running today, I want them to keep working, so the change does not end my work.

- Migration 10 writes, for each session with a node: a workspace on that node at its `dir`, with no note and `made_dir` false, made by the session at its creation time; and for a session with a `repo_url`, a clone with name `.`, so its path is the workspace's path (PRD R27).
- A child session's rows go to its root's conversation.
- Tests: a clone session, a folder session and a child session each convert to the expected rows; a session with no node converts to nothing.

### Phase 2 — Node and executor

- [x] **S4 — One executor per session per machine**

As an agent, I want my calls on one machine to run in one executor that serves any path there, so I can work in several workspaces on it.

- `NodeCommand::Start` with no directory starts an executor for the session with the machine's root: `/` on a sandbox node, the browse roots on a persistent one. A sandbox node knows it is one from its enrolment.
- The executor resolves every path as absolute. It refuses a relative path, and on a persistent machine a path outside the browse roots, with an error that names them.
- `shell` takes `dir` and runs there. `glob` takes `dir`. `grep` and `history_read` take `path`.
- The node restores an executor per session after a restart, as now, with its root.
- Tests: absolute paths inside and outside the roots; a symlink out of a browse root is refused; two directories on one machine in one executor.

- [x] **S5 — Workspaces, clones and removal on the node**

As an agent, I want the node to make workspaces and clones where I say, so the work has a place.

- New executor operations, not model tools: `make_workspace(path)` makes the directory when it does not exist and answers whether it made it; `clone(workspace, repo, ref, name, env)` clones into `<workspace>/<name>` with today's credentials (`GITHUB_CREDENTIAL_ARGS` for a sandbox); `remove(path)` deletes a directory.
- `clone` refuses a name that exists, a name with `/` or `..`, and, on a persistent machine, a workspace outside the browse roots.
- Tests: a clone into a workspace; a clone with an existing name; a remove of a clone; a remove outside the roots is refused.

### Phase 3 — Control plane

- [x] **S6 — Tool calls go to the machine they name**

As an agent, I want each call to run on the machine it names, so I can work on several machines in one turn.

- `call_tool` reads `machine` from the arguments, checks it is one the conversation can use (its sandboxes, and persistent machines it has a workspace on or the person named), starts the session's executor there if it has none, and opens the tunnel to it.
- A call that names no machine, or one the conversation cannot use, fails with an error that lists the machines it can use. A call to a lost sandbox says so.
- `call_tool` no longer reads `sessions.node`.
- Tests: two calls to two machines in one turn; a call to another conversation's sandbox is refused; a call naming no machine.

- [x] **S7 — The setup tools**

As an agent, I want to provision, release, make workspaces, clone, remove and write notes, so I set up what the work needs.

- `provision`, `release`, `workspace`, `clone`, `remove` and `note` as in the tools table, handled by the control plane in the agent loop, as `provision` is now.
- `workspace` on a persistent machine is refused unless the person named that machine in a message of the conversation; the error says to ask the person.
- `provision` answers the sandbox's machine name. It no longer clones anything or places the session.
- Each tool records the row with the calling session as `created_by`, and appends an event to the conversation's history, so the person sees who set up or removed what, and when (PRD R21).
- Tests: each tool's success and refusal; `clone` with and without `GITHUB_TOKEN` on a sandbox; `release` forgets the machine's workspaces.

- [x] **S8 — Spawn without placement**

As an agent, I want to hand work to another agent, which sees the same list, so it can pick up a workspace or make its own.

- `spawn` takes the persona and the instructions. `node` and `dir` go: a child starts with no executor, as every session does, and works on the conversation's machines.
- A child's tool calls are checked against its root's conversation.
- Tests: a child calls a tool on its parent's sandbox; a child provisions a sandbox, which counts toward the conversation's 3.

### Phase 4 — What the model sees

- [x] **S9 — Tool schemas name the machine and the path**

As an agent, I want each tool to say it needs a machine and an absolute path, so I call it right the first time.

- The schemas in `crates/bosun-common/src/tool.rs` gain the arguments in the tools table, required. Each description says the path is absolute and, on a persistent machine, inside its browse roots.
- `MACHINE_TOOLS` and the sentence each description ends with change to say the tool needs a machine of the conversation.
- `provision`, `workspace`, `clone`, `remove`, `release` and `note` are kept for read-only sessions. Every persona in `deploy/local/` and in egadd's `serve.v0.10.toml` lists them.
- Tests: every machine tool requires `machine`; a read-only session's tools include the setup tools and exclude `shell`, `file_write` and `edit`.

- [x] **S10 — The list late in every request**

As an agent, I want to see the conversation's machines, workspaces and clones with their notes, so I know where the work is and why.

- `session_context` gains the list, built from `conversation_place` at each request, in the form shown above. A conversation with none says so.
- The environment line in the system prompt, and the repo-standards line, go. A clone's entry says which of `AGENTS.md` and `CLAUDE.md` it holds, read when it is cloned.
- Tests: the list's text for a conversation with two machines; the system prompt stays the same when the list changes; a request after a clone shows it.

### Phase 5 — API and front end

- [x] **S11 — Starting with a goal only**

As a person, I want to start a conversation with a goal only, so I do not choose where the work happens.

- `POST /api/v1/teams/{team}/sessions` takes `source` and `node` as optional. With neither, the session starts with no executor. With both, the control plane makes the machine's workspace and clone, as the conversion does, before the first turn (PRD R3). The `sandbox` field goes.
- The start box keeps the goal, the agent and the MCP servers. The Source and Machine choices and the folder browser go, with their tests and stored choices.
- Tests: a create with neither; a create with both makes the rows; the start box sends only the goal, agent and servers.

- [x] **S12 — The conversation's workspaces on its screen**

As a person, I want to see the conversation's machines, workspaces and clones, so I know where the agents are working and why.

- `GET .../sessions/{id}/place` answers the conversation's place, for any session of it. The session screen shows it as the same hierarchy, with notes, who made each entry and when, and each sandbox's state, and gives back a sandbox with a confirm.
- The "Sandboxes" panel and the "No machine yet" header text are replaced by it.
- Tests: the hierarchy renders; give back calls `release`; a conversation with nothing shows that.

- [x] **S13 — Edits per clone**

As a person, I want to review, push and open a pull request for each clone, so work across repositories can be reviewed.

- The changes, diff, push and pull-request routes take a clone id: `.../sessions/{id}/clones/{clone}/changes`, and so on. The routes without a clone answer for the conversation's only clone, and refuse with a list when there are several.
- The Edits view lists the clones and shows one at a time.
- Tests: two clones with different changes; push of one clone; the isolation tests cover the new routes.

### Phase 6 — Lifecycle and checks

- [x] **S14 — Ending, restarting and losing machines**

As a team, I want a conversation's sandboxes gone when it ends, and everything kept across restarts.

- Stopping the root session destroys every sandbox of the conversation. Stopping a child destroys nothing.
- A restart keeps every row and every executor. A sandbox whose node is gone shows as lost in the list and on the screen, and calls to it say so.
- Tests: stop with two sandboxes; a restart of the control plane mid-conversation; a lost sandbox in the list.

- [x] **S15 — End-to-end proof**

As the team, I want the whole experience proved on real machines.

- An ignored e2e test, as `cmd/bosun/tests/sandbox_e2e.rs`, with a scripted model: a session with a goal only provisions two sandboxes, makes a workspace on each, clones two repositories into one, spawns a child that edits one clone, sees the list in the child's request, and stops; both sandboxes are destroyed.
- Run it with the Docker template and with egadd's lanyard-vm template.

- [x] **S16 — Records**

- An ADR for workspaces, which supersedes the one-directory parts of `2026-08-30-executor-per-session.md` and `2026-12-27-sandboxes-from-templates.md`, and notes in each.
- `docs/developer/config.md` and `CLAUDE.md` describe the new start, tools and list.
- `docs/prds/workspaces.md` gains a "First version" section, as the sandbox PRD has.

## Changes from the plan

- **S7.** A setup tool's call and result are in the agent's transcript, which the person reads; no separate history event is written.
- **S6.** A call to a persistent machine needs a workspace of the conversation on it. The `workspace` tool checks that the person named the machine.
- **S9.** The node learns it is a sandbox from its enrolment answer, kept as the file `sandbox` in its work directory. The node's `Start` command is gone: a session's first call on a machine starts its executor, and a decision's chat reads a copy of its maker's workspace rows.
- **S13.** The Edits routes take the clone as the query parameter `clone`, on the routes that exist, instead of a `clones/{clone}` part of the path.
- **S15.** The test ran with the Docker template. The lanyard-vm template is checked on egadd with a trial after the release.

## Out of scope

- Moving a workspace between machines.
- Working-copy skills from clones. The `skill` tool keeps remote packages; skills in a clone's `.claude/skills` are not offered until a later sprint.
- Dropping `sessions.node` and `sessions.dir`.
- Choosing a machine by cost or speed.
- A per-team setting for the sandbox limit.
