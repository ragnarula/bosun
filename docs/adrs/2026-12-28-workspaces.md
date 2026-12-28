# ADR: Workspaces the agents set up, and tool calls that name the machine

**Date:** 2026-12-28
**Author:** Raghav

## Context

A conversation is a root session and every session below it. Until this decision a session had one place: `sessions.node` and `sessions.dir`, one directory on one node, set when the session was made or when `provision` placed it on a sandbox. Each session had one executor on that node, started in that directory by a `Clone`, `Dev` or `Start` command, and every tool path was relative to it. A child ran in its parent's directory or in one the spawn named. Edits showed the one working copy.

The person now starts a conversation with a goal only. Its agents make one or more sandboxes, use a persistent machine the person named, make workspaces, clone several repositories, and hand work to other agents of the conversation. `docs/prds/workspaces.md` holds the requirements.

## Decision Drivers

- Every agent of a conversation sees the same machines, workspaces and clones, and the list is current at each request.
- A tool call says where it runs. No default place hides which machine a call reached.
- A persistent machine is used only when the person named it, and only inside its browse roots.
- A conversation cannot run up a team's compute: at most 3 sandboxes at once.
- The system prompt does not change during a session, so the provider's cache of the prompt prefix holds.
- Sessions running when this ships keep working.

## Options Considered

- **Keep one place per session, and give each child its own.** Rejected. A conversation that works on two repositories, or on a sandbox and a persistent machine, needs more than one place, and the person would still choose where a conversation starts.
- **Tools name a workspace or clone id, not a machine and a path.** Rejected. The model already knows paths; an id is one more thing to copy without error, and a call outside every workspace, such as reading `/etc/os-release` on a sandbox, has no id.
- **A default machine and directory per session, changed by a tool.** Rejected. A call's meaning would depend on state the model cannot see in the call, and two agents changing their defaults would be hard to read in the transcript.
- **The list of workspaces in the system prompt.** Rejected. It changes whenever an agent makes or removes a workspace, and each change would make the provider read the whole thread again at full price.
- **One executor per workspace.** Rejected. A shell in one workspace often reads another, and each executor is state the node keeps and restores.
- **Rows for machines, workspaces and clones owned by the root session, named in each call by machine and absolute path, with one executor per session per machine (chosen).**

## Decision

- **Store.** Migration `0010_workspaces.sql` adds the team tables `workspaces` (conversation, machine, absolute path, note, `made_dir`, `created_by`) and `clones` (workspace, name, repository, ref, the repo-standard files it held). `sandboxes` gains `conversation_id`. The conversation id is the root session's id, `Session::conversation_id`.
- **Limit.** `create_sandbox` counts the conversation's sandboxes that are provisioning or ready inside the team's write transaction and answers `CreatedSandbox::TooMany` at `MAX_CONVERSATION_SANDBOXES`, 3.
- **Tool calls.** Every machine tool (`MACHINE_TOOLS`) requires `machine`, and every path is absolute: `shell` and `glob` take `dir`, `grep` and `history_read` take `path`. `TunnelToolExecutor` reads `machine`, checks it with `check_machine` (a ready sandbox of the conversation, or a machine where it has a workspace, with a live tunnel), and opens the logical connection on that machine's tunnel. A refusal lists the machines the conversation can use.
- **Executors.** `ToolOp::Call` carries the session's permission, so the store is the one record of it; `ToolOp::SetPermission` is gone. A session's first call on a machine starts its executor there (`NodeManager::executor_for_call`). Each call runs in a `Scope`: on a sandbox the root is `/`; on a persistent machine the roots are the browse roots, the directories of older sessions, and the session's spill directory `<work_dir>/tool-output/<session>`. A node knows it is a sandbox from `EnrolResponse.sandbox`, which `bosun node --join` keeps as the file `sandbox` in its work directory. A spilled result is named by its absolute path. A sandbox's commands run as the user its node runs as, who may write only under its home directory, so each poll carries the node's `HOME` (`PollRequest.home`), and the `provision` answer and the list of workspaces name it (from 0.13.1). `make_workspace` answers why it cannot make a directory, such as `permission denied`.
- **Setup tools.** `provision`, `release`, `workspace`, `clone`, `remove` and `note` run on the control plane (`ConversationSetup`, the agent loop's `SetupTools`). The directory work runs through the session's executor as the operations `make_workspace`, `clone` and `remove`. `workspace` on a persistent machine needs the person to have named it as a whole word in a message to the root (`TeamStore::person_named`). `remove` deletes a clone's directory, and a workspace's when `made_dir` is true; any other workspace is only forgotten. A clone on a sandbox goes over https with the team's `GITHUB_TOKEN`. Every persona keeps the setup tools, read-only ones included.
- **What the model sees.** The loop builds the list from `conversation_place` at each request, with each entry's maker and time and each workspace's note, and puts it at the end of the session context block, after the thread. The system prompt has no place line and no repo-standards line; a clone's entry says which of `AGENTS.md` and `CLAUDE.md` it holds. Skills come from the team's remote packages only.
- **Spawn.** `spawn` takes a persona and instructions. A child has no node and no directory, and works on its conversation's machines.
- **API.** `POST .../sessions` takes `source` and `node` as optional; with a source, the node's `Clone` or `Dev` makes the directory and the conversation gets a workspace at it, with a clone named `.` for a repository. `GET .../sessions/{id}/place` answers the hierarchy, and `DELETE .../sessions/{id}/sandboxes/{sandbox}` gives a sandbox back. The Edits routes take an optional `clone` query parameter; without one they use the conversation's only clone, else answer `clone_required`.
- **Lifecycle.** Stopping the root destroys every sandbox of the conversation, and a stop is sent to each of the conversation's machines for each stopped session. Removing the root removes its workspaces and clones. A decision's chat gets a copy of its maker's workspace rows, with `made_dir` false, and only read tools.
- **Conversion.** Migration 10 writes, for each session with a node that has not stopped, a workspace at its directory in its root's conversation, and for a repository a clone named `.`. `sessions.node` and `sessions.dir` stay, written for programs' starts and read by nothing that places a call.

## Consequences

- A conversation can work on several machines and repositories at once, and every agent reads the same list in each request.
- A tool call shows in the transcript where it ran.
- The control plane reads the conversation's rows before each tool call and at each request. That is two small queries per call and per request.
- A call that a restart cut off and that predates this decision has no `machine`; when it is run again it fails with the list of machines, and the model repeats it with one.
- Working-copy skills are no longer offered.
- On a persistent machine, the file tools of any session may reach the directories of the node's older sessions, because they are among every executor's roots. The shell was never confined to a directory, so this changes what a mistake can reach, not what a session can do.
- Edits takes a clone; a front end that sends none works for a conversation with one clone only.

## Revisit When

- A clone's own skills must be offered again.
- A team needs a sandbox limit other than 3.
- `sessions.node` and `sessions.dir` are dropped.
- A workspace must move between machines.
