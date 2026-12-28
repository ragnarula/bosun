# PRD — Workspaces the agents set up as they work

Status: **draft**, 2026-12-28.

This document says what Bosun must do for one experience: a person starts a conversation with an agent, and the agents set up the places they need to do the work, as they go, and hand parts of the work to each other. It does not say how to build it. The design comes after it.

It changes parts of `docs/prds/sandboxes.md`: see "Changes to the sandbox requirements" below.

## The experience

A person opens Bosun and writes what they want, as they would to a colleague: "the client times out against the service; find out why and fix it". They do not choose a repository, a folder or a machine first.

The agent starts by talking. When the work needs a place to read or change code, it makes a workspace: a directory on a sandbox it provisions, or on a machine the person named. It clones the repositories it needs into the workspace, and writes a note on the workspace saying what it is for. When it needs a second place, such as a clean machine to reproduce the fault, it makes that too. When it does not know which repository or machine the person means, it asks. When the person has said it, it does not ask.

When the work splits, the agent hands parts to other agents. Every agent in the conversation sees the same list of machines, workspaces and clones, with each workspace's note, and who made each entry and when, as it sees its tasks and its tools. So an agent picks up where another left off, or makes a workspace of its own, without being handed anything. The person sees the same list, and what changed in each clone, and can review, push and open pull requests from there.

When the conversation ends, the sandboxes it made go away. The work that lasts is what was pushed.

## Problem

Today the person must choose one repository or folder, and one machine, before the session starts, and the session keeps that one place for its whole life. So:

- The person must know where the work happens before the work starts. Often they do not.
- Work that spans repositories, or needs more than one machine, does not fit in one session.
- A conversation that only answers a question or makes a plan still needs a repository and a machine to start.
- Agents in one conversation cannot see where the others are working, or why.

## Users

- **Team member.** Starts conversations, answers the agents' questions, and reviews the work.
- **Agent.** Does the work through tools. Makes machines, workspaces and clones, and hands work to other agents.
- **Team admin.** Writes the team's templates and enrols the team's machines.

## Terms

- **Conversation.** One piece of work: the goal, the messages, and every agent that worked on it. A session and its children in the code.
- **Machine.** Something tools run on. It is either a **sandbox**, which an agent provisions from one of the team's templates for this conversation and which goes away with it, or a **persistent machine**, one the team enrolled, which many conversations can use and which stays.
- **Workspace.** A path on a machine where the work happens. A machine can hold several workspaces.
- **Clone.** A repository cloned into a workspace, as a subdirectory of the workspace's path. A workspace can hold several clones.
- **Note.** Free text an agent writes on a workspace, saying what it is being used for.

## Requirements

### Starting

- **R1.** A person starts a conversation with a goal, and with the agent and MCP servers they want. They choose no repository, folder or machine.
- **R2.** A conversation that never needs a machine uses none.
- **R3.** A program can still start a conversation with a repository and a machine, for work that arrives from a script, an issue tracker or a schedule.

### Machines, workspaces and clones

- **R4.** An agent whose tools include `provision` can provision a sandbox when the work needs one, and more than one when it needs more. Every persona has `provision`, the read-only ones included: a sandbox is new compute, not a write to a repository.
- **R5.** An agent uses a persistent machine only when the person named it. On a persistent machine, every path is inside that machine's browse roots.
- **R6.** An agent can make a workspace at a path it chooses on a machine the conversation can use. A machine can hold any number of workspaces.
- **R7.** An agent can clone a repository, at the branch or commit it needs, into a workspace. The clone is a subdirectory of the workspace's path. A workspace can hold any number of clones.
- **R8.** An agent can give back a sandbox, and remove a workspace or a clone, when the work no longer needs it.
- **R9.** A sandbox clones private repositories with the team's credentials. A persistent machine clones with its own.
- **R10.** An agent asks when it cannot tell which repository or machine is meant, and does not ask when the person said it.

### What every agent sees

- **R11.** Every agent in the conversation sees the conversation's machines, workspaces and clones, as a hierarchy: each machine, the workspaces on it, and the clones in each workspace. It sees them as it sees its tasks and its tools.
- **R12.** Each entry shows the agent that made it and when. A workspace also shows its note. A clone also shows its repository and branch. A machine also shows whether it is a sandbox or a persistent machine.
- **R13.** Any agent in the conversation can write or change the note on any workspace in it.
- **R14.** The list comes late in each request to the model, after the parts that stay the same, so that a change to the list does not make the provider read the whole conversation again.
- **R15.** The list is current at each request: what an agent made or removed shows in the next request of every agent.

### Working in them

- **R16.** Every tool call that works on a machine names the machine and an absolute path. There is no default machine and no default directory.
- **R17.** Each tool's description says what it needs, such as a machine and a path. The agent knows which tools it has.
- **R18.** Secrets keep today's rules.

### Handing work to other agents

- **R19.** An agent can hand a part of the work to another agent. The other agent sees the same list, and works in any workspace in it or makes its own.
- **R20.** Bosun does not decide how agents share a workspace or a clone. The agents decide, using the notes, as they decide the rest of the work.

### Seeing and reviewing

- **R21.** The person sees the same hierarchy, with each workspace's note, who made each entry and when, and its state. They can give back a sandbox.
- **R22.** The person can review the changes in each clone, and push and open a pull request for each.

### Lifecycle and limits

- **R23.** When a conversation ends, every sandbox it made is destroyed. Workspaces and clones on persistent machines stay until someone removes them.
- **R24.** A restart of the control plane or of a machine keeps every machine, workspace and clone, and every note. A sandbox that is lost is shown as lost.
- **R25.** A conversation can have at most 3 sandboxes at once, counted across all its agents. A provision call past the limit fails with an error that lists the conversation's sandboxes and who made each.
- **R26.** A team cannot see or reach another team's machines, workspaces or clones.
- **R27.** A session made before this change keeps working after it. It shows as one machine, its node; one workspace on it, its directory; and, for a session that cloned a repository, one clone of that repository. Its directory is the clone itself, so for these sessions only, the clone's path is the workspace's path, not a subdirectory of it. Its earlier tool calls stay in its history as they were, and its next calls name that machine and path.

## Decisions so far

These came from the discussion of this document. The design must follow them:

- A workspace is a path on a machine. A clone is a subdirectory of a workspace.
- A tool call names the machine and an absolute path.
- On a persistent machine, every path of every call is inside its browse roots. A path outside them is refused with an error that names them.
- Setting up has one tool for each action: provision a sandbox, give it back, make a workspace, clone, remove, and write a note.
- No agent is given a workspace. Every agent reads the list of what exists, as it reads its tasks, and chooses.
- The model works out what to do from its tool list, from the tool descriptions, which say what each tool needs, and from the list. No prompt text depends on which tools a persona has.

## Changes to the sandbox requirements

This document replaces R6, R8, R10 and R12 of `docs/prds/sandboxes.md`. There, a session has one sandbox, gets the repository it named, or works in one folder from its start. Here, agents make machines, workspaces and clones as the work needs them.

## First version

The first version is recorded in `docs/adrs/2026-12-28-workspaces.md`. It builds:

- R1 to R27, with these limits:
  - A clone's own skills are not offered (R13 lists the clone, not its skills).
  - The Edits routes take the clone as a query parameter, `clone`, not as a part of the path.
  - Each setup tool's call is in the agent's transcript, which is where the person sees who set up or removed what (R21). There is no separate event for it.
  - A call to a persistent machine needs a workspace on it; the `workspace` tool is where the person's naming of the machine is checked (R5).

## Non-goals for the first release

- Moving a workspace from one machine to another.
- Keeping a sandbox's workspaces after the sandbox is gone.
- Choosing a machine by cost or speed.

## Prior art

- **Coder.** A workspace is one machine that can hold several repositories.
- **VS Code multi-root workspaces and Dev Containers.** One window works in several folders.
- **OpenHands and SWE-agent runtimes.** One sandbox for each agent run, with the repository cloned into it.
- **CI matrix jobs.** One run sets up several machines, and each job names the machine it runs on.
