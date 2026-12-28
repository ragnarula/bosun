# PRD — Sandboxes

Status: **draft**, 2026-12-27.

This document says what sandboxes must do. It does not say how to build them. `docs/prds/workspaces.md` replaces R6, R8, R10 and R12: there, the agent chooses its machines and working copies. The design comes after it. The sprint plan in `docs/sprints/020-sandboxes.md` is one design for one platform, and it changes to match this document.

## Problem

An agent's tools run directly on the node, in a working copy. So an agent can:

- read and change files on the host outside its working copy,
- reach the host's network, the LAN and the cloud metadata address,
- affect other sessions on the same machine,
- not use Docker safely: it has the host's engine or none.

Operators already run platforms that could isolate this work, such as Docker, Kubernetes, Proxmox and Coder. Bosun can use none of them.

## Users

- **Operator.** Runs the machines and the platforms, and sets up nodes.
- **Team admin.** Writes the team's templates and chooses where they run.
- **Team member.** Starts sessions and reviews their work.
- **Agent.** Does the work through tools.

## Terms

- **Sandbox.** An isolated environment where a session's tools run.
- **Platform.** The system a sandbox runs on, such as Docker, Kubernetes or Proxmox.
- **Template.** An OpenTofu module, with a description, that makes one kind of sandbox on one platform. A team keeps its templates on the control plane.
- **Provisioner.** A node that runs template jobs. It applies a template to start, stop or destroy a sandbox.
- **Label.** A name a node carries, such as `proxmox` or `london`. A template names the labels a provisioner must have to run it.
- **Job.** One run of one template version for one sandbox: start, stop or destroy.
- **Isolation level.** How a sandbox is separated from the host: process (none), container (shared kernel) or VM (its own kernel).

## Direction

These choices come from the discussion that led to this document. The design must follow them, or say why not.

- A sandbox is made by a template, in the way Coder makes a workspace. Bosun has no code for each platform. Bosun runs templates with OpenTofu only, the MPL-licensed fork of Terraform. It does not support Terraform, which is under the Business Source Licence. A platform that has an OpenTofu provider, which includes the Terraform providers, can host sandboxes.
- Templates are edited on the control plane. Templates run on a team's own nodes, never on the control plane, because a template run can execute any command on the machine that runs it.
- A node can work, provision or do both. A node works by default. Provisioning is turned on for each node. A node that only provisions runs no sessions.
- A job goes to a provisioner that carries every label the template names, as Coder sends a job to a provisioner whose tags match.
- A session runs on the control plane only, with no compute, until it needs compute. The model then provisions a sandbox with a tool.

## Requirements

### Isolation

- **R1.** Every tool call that needs compute runs in a sandbox, except in a session in a folder on a machine (R10). A sandbox cannot read or change the host, another sandbox, or another session's work.
- **R2.** A sandbox can reach the internet and the control plane. It cannot reach the host, the LAN or the cloud metadata address. A template that cannot give this says so, and the sandbox shows it.
- **R3.** Every sandbox shows its isolation level, so a team knows what it has.
- **R4.** A team cannot see or reach another team's sandboxes, templates, jobs or provisioners.

### Sessions and compute

- **R5.** A session starts on the control plane with no compute. Until it has a sandbox, it uses only the tools that need no compute, such as `decide`, the question tool, `spawn`, `skill` and the tools of the session's MCP servers, which the control plane reaches over HTTP.
- **R6.** When the agent needs compute, it provisions a sandbox with a tool, naming a template. The first sandbox a session provisions is where its tool calls run unless a call names another.
- **R7.** A tool that needs compute, called when the session has no sandbox, fails with an error that tells the model to provision one and names the templates it may use.
- **R8.** When a session that names a repository provisions a sandbox, the sandbox gets the repository at the session's branch.
- **R9.** A sandbox keeps nothing when it stops, restarts or is lost. Work that must last is pushed to the branch. When a sandbox is lost, its session is told, and calls that name it fail with an error that says so, so the agent can provision another.
- **R10.** A session in a folder on a machine has that machine's compute from its start, as today. It needs no sandbox.

### What the agent can do

- **R11.** An agent can build and run containers inside its sandbox, with no access to the host's container engine, when its template allows it.
- **R12.** An agent can provision sandboxes and remove them, within limits it cannot change. A child session shares its parent's sandbox or gets its own.
- **R13.** An agent sees the templates it may use, with their descriptions, and chooses one when it provisions a sandbox.
- **R14.** Secrets keep today's rules. A secret is set for one command only, and its value is replaced in every result that is stored or sent to the model.

### Templates

- **R15.** Team admins create and edit templates on the control plane. Each save is a new version.
- **R16.** A sandbox keeps the template version that started it. Stop and destroy use that version, so editing a template never stops the team from cleaning up older sandboxes.
- **R17.** A template's credentials can be environment variables on the provisioner, or team secrets that the control plane sends to the provisioner for one job only.
- **R18.** Adding a platform needs a template only. It changes nothing in the control plane, the tool protocol or the agent's tools.

### Provisioners

- **R19.** A node runs in one of three modes: work, provision, or both. A node works and does not provision unless its operator turns provisioning on for that node. A node that only provisions runs no sessions. The control plane never places a session on it, and the start box does not offer it.
- **R20.** A provisioner advertises the kinds of provisioning it offers: its OpenTofu version, and each platform it can reach, such as a Docker engine, KVM, a Kubernetes cluster or a Proxmox host. Team members see them in Setup, Machines, and a template can require them as it requires labels.
- **R21.** A node carries labels. The control plane sends a job only to an up provisioner of the team that carries every label the template names. With no such provisioner, it answers with a clear error.
- **R22.** A provisioner checks each template version it is given and reports pass or fail, with the reason. Jobs go only to provisioners that passed for that version.
- **R23.** A provisioner keeps nothing between jobs. The template version, the state and the variables come with each job, and the state goes back to the control plane after it.
- **R24.** A provisioner restart does not affect sandboxes that are running. A job that was running when the provisioner stopped ends as failed, and the team can run it again.
- **R25.** A provisioner runs a limited number of jobs at once. Further jobs wait for a free place.

### Platforms and machines

- **R26.** A machine with no sandbox platform works as it does today. A session in a folder on a machine works as it does today.

### Operations

- **R27.** Setting up a provisioner needs at most one documented step after OpenTofu and the platform's credentials are in place.
- **R28.** The Bosun parts of a sandbox and a provisioner update with the control plane's version. A release needs no work on each machine.
- **R29.** A restart of the control plane or a provisioner leaves no orphaned sandboxes, and it does not stop sandboxes that still run.
- **R30.** Credentials are sealed at rest. A team's credentials reach only that team's provisioners, for one job.

### Work and review

- **R31.** Edits, push and pull requests work as they do today when the work is in a sandbox.
- **R32.** Team members see each session's sandboxes, with state, template, version, isolation level and age, and can remove any of them.
- **R33.** Team members see each job's log and result.
- **R34.** Team members see each template's versions, the provisioners that can run it, and each provisioner's check result.

## First version

The first version is recorded in `docs/adrs/2026-12-27-sandboxes-from-templates.md`. It builds:

- **Team isolation.** R4: every new table has row-level security, and the isolation tests cover the new routes.
- **Sessions with no compute.** R5 to R10, with one sandbox per session. A session starts with no compute only when it asks to (`sandbox: true`); other sessions run on a machine as before.
- **The agent's side.** R13 and R14.
- **Templates.** R15, R16 and R18, and R17 with credentials in the provisioner's environment only.
- **Provisioners.** R19 to R24, and R25 with one job at a time. A template is checked on save without running it, each provisioner with its labels runs `tofu validate` on the newest version (R22), and an admin can try a template, which makes a sandbox, waits for it to join and destroys it.
- **Operations.** R26 to R31.
  - A sandbox's `bosun` is a copy of the provisioner's, and it updates itself as any node does.
  - Edits works because a sandbox is a node.
- **The front end.** R32 and R33: a session's screen lists its sandboxes, with each one's status, template and version, and its last job's log. Setup, Templates lists and edits templates. Setup, Machines shows each provisioner's labels, OpenTofu version, platforms and problem, and marks sandbox nodes. The start box offers a sandbox when the team has a template, and never offers a node that runs no sessions.
- **The Docker template** in `deploy/templates/docker/main.tf`.

It does not yet build:

- **R1, R2 and R11 where the template does not give them.** The Docker template shares the host's kernel, can reach the LAN on the default network, and has no Docker inside.
- **R3.** The isolation level is shown on the template, not yet on each sandbox.
- **R12.** Several sandboxes per session, removing one with a tool, and a child with a sandbox of its own.
- **R17's team secrets.** Team secrets as template credentials.
- **R34.** Setup, Templates shows only the newest version of each template and its checks.

## Non-goals for the first release

- Snapshots, and starting from a warm sandbox.
- Keeping a sandbox's work when it stops, restarts or is lost.
- Hosted sandbox services as a built-in platform. A template may still use one.
- Egress allowlists for each team.
- Billing, and cost for each sandbox.
- Running templates on the control plane.

## Open questions

1. **Start time.** How fast must a sandbox start? The template now decides most of it. Does Bosun need a limit, after which `sandbox_create` gives up?
2. **Approval.** Can a team require a person to approve a provisioning call before it runs, as with a question, for templates that cost money?
3. **Docker inside.** Must every template allow Docker inside, or is it a property the agent reads before it chooses?
4. **Installing OpenTofu.** Does the provisioner download a pinned OpenTofu version, as the node downloads its own binary, or expect one on `PATH`?
5. **When a template cannot block the LAN.** Does Bosun check the network rules from inside the sandbox when it starts, and refuse a sandbox that fails?
6. **Removing the last sandbox.** Does the session return to the control plane only? Does Edits still show the branch it pushed?

## Prior art

- **Coder.** Templates are Terraform modules, edited and versioned in Coder. Provisioner daemons run them, built into `coderd` or external, with tags that must match a template's tags. Credentials usually stay where the provisioner runs. The Terraform state is stored in Coder's database with each build. A workspace's stop and delete use the version of its last build.
- **Agents that dial out with a token for one job:** Jenkins inbound agents, GitHub Actions just-in-time runners, Buildkite agents, the Coder workspace agent.
- **Small driver interfaces:** GitLab Runner executors and its custom executor, Nomad task drivers, Vagrant providers.
- **Isolation at the runtime layer:** Kubernetes RuntimeClass with Kata Containers or gVisor.
- **Sandboxes for agents:** SWE-ReX, OpenHands runtimes, kubernetes-sigs/agent-sandbox.
- **Describing an environment once for many backends:** the Dev Containers spec.
