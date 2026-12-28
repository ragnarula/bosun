# ADR: Sandboxes are made by OpenTofu templates on a team's provisioners, and join as nodes

**Date:** 2026-12-27
**Author:** Raghav

> Superseded in part by `2026-12-28-workspaces.md`: a sandbox belongs to a conversation, which has at most 3. `provision` answers the sandbox's machine name and places nothing; the agents make workspaces and clones on it, and stopping the root destroys every sandbox of the conversation. `CreateSessionRequest.sandbox` is gone, and a trial makes and removes its directory through the executor.

## Context

A session's tools run on a node, in a working copy on the node's own machine. An agent can read and change the machine outside its working copy, reach its network, and affect the other sessions there. Teams already run platforms that could isolate this work, such as Docker, Kubernetes, Proxmox and libvirt, and Bosun could use none of them.

The requirements are in `docs/prds/sandboxes.md`. Fixed going in:
- Nodes only dial out (`2026-08-21-nodes-dial-out-only.md`).
- A team's machines and credentials are the team's own (`2026-12-06-node-enrolment.md`).
- Tool calls reach an in-process executor over the node's one tunnel (`2026-09-05-in-process-executors.md`).
- A team's rows are kept apart by row-level security (`2026-12-06-shared-postgres-with-row-level-security.md`).

## Decision Drivers

- Any platform a team runs should be able to host sandboxes, with no Bosun code for each platform.
- Platform credentials stay on machines the team owns, and no team's code runs on the control plane.
- The setup on a machine is one documented step after the platform itself.
- A restart of the control plane or a provisioner leaves no orphaned sandbox, and stops none that runs.
- The tunnel, the tool protocol, the clone and Edits do not change.

## Options Considered

- **A driver in Bosun for each platform, such as Docker, Firecracker and Kubernetes.** Rejected. Each platform is code Bosun writes, tests and keeps up to date, and a team with another platform waits for Bosun. `docs/sprints/020-sandboxes.md` planned one such driver, Firecracker microVMs. It needed a root setup step for the network, a kernel, disk images and a VMM on every machine.
- **Templates applied by Terraform.** Rejected. Terraform is under the Business Source Licence. OpenTofu runs the same language and the same providers under the MPL.
- **Templates applied on the control plane, as Coder's built-in provisioners do.** Rejected. A template run can run any command on its machine, through `local-exec`, the `external` data source or a provider. A team's template on the control plane would run beside `master_key` and every other team's rows. The control plane would also hold every team's platform credentials, and would need to reach each team's private platform APIs.
- **A sandbox the node reaches over a platform-specific stream, such as vsock or a Docker exec.** Rejected. Every platform would need its own transport on the node, and a sandbox on another machine would need inbound access.
- **OpenTofu templates edited on the control plane and run by the team's provisioner nodes, with each sandbox joining as a node (chosen).**

## Decision

- **Templates.** A template is an OpenTofu module in `sandbox_templates` (`0008_sandboxes.sql`), with a description, an isolation level (`process`, `container` or `vm`) and the labels a provisioner must carry.
  - Each `PUT /api/v1/teams/{team}/templates/{name}` writes the next version; only admins may save or delete.
  - A sandbox keeps `template` and `template_version`, and a foreign key stops a template being deleted while a sandbox it made exists.
- **Provisioners.** A provisioner is a node with `[provisioner] enabled`.
  - At start it finds its OpenTofu version (`tofu version -json`) and its platforms, and sends them, its labels and `only` in `PollRequest.provisioner`. They are shown in `NodeHealth.provisioner`.
  - It claims jobs in a loop of its own (`crates/bosun-node/src/provision.rs`), apart from the poll, so a long job never stops the heartbeat.
  - `POST /node/v1/jobs/claim` gives it the oldest queued job whose template's labels it all carries (`labels <@ $1`, `FOR UPDATE SKIP LOCKED`). It runs `tofu init` and then `tofu apply` or `tofu destroy` in `<work_dir>/provision/<job id>`, and reports on `POST /node/v1/jobs/{id}`.
  - It runs one job at a time, and stops one after 15 minutes. A job it claimed and did not report is failed when it next asks for one.
- **State.** The job carries the template, the variables and the sandbox's last state, so the provisioner keeps nothing between jobs.
  - The state comes back with the outcome and is stored in `sandboxes.tofu_state`, sealed with the team's key.
  - A destroy runs from that state with the version that made the sandbox.
- **A sandbox is a node.** An apply job gets a `join_token`, an enrolment token made at claim time for the sandbox (`enrolment_tokens.sandbox_id`), so no token waits in the store. It also gets `cp_url` (the control plane's `public_url`), `node_name` (`sandbox-<id>`), `sandbox_id`, `bosun_version`, and `bosun_binary` from the provisioner.
  - The template starts something that runs `bosun node --join`, and the node row records `nodes.sandbox_id`.
  - When that node is up with a tunnel, the control plane sends it `Clone` (or `Start` for a session with no repository) and moves the session onto it with `place_session`. `place_session` changes only a session whose `node` is empty.
- **Sessions with no compute.** `CreateSessionRequest.sandbox` starts a session with an empty `node` and `dir`. Until it has a sandbox:
  - A tool that needs compute answers `NO_COMPUTE`, which tells the model to call `provision`.
  - The loop reads no working-copy skills or standards.
- **The `provision` tool.** It is advertised when a provisioner is attached, and dropped from read-only sessions.
  - It refuses a session that has compute already.
  - With no template, it lists the templates. With one, it writes the sandbox and its apply job, and waits up to 20 minutes for the sandbox to join. It then waits for the clone, and answers where the tools now run.
  - A sandbox of the session that is still provisioning is waited for again instead of making a second one.
- **Placement.** `NodeHealth::runs_sessions` is false for a sandbox and for a node with `only`.
  - `least_busy` skips such nodes.
  - A named one is refused with `node_runs_no_sessions`.
  - A fork of a session in a sandbox or with no compute is refused with `fork_needs_machine`.
- **Ending.** Stopping a session queues a destroy of each of its sandboxes.
  - A destroy that succeeds, and an apply that fails, delete the sandbox's node row, so its node token stops working, and close its tunnel.
  - A boot of the control plane queues a destroy for every sandbox whose session is gone.
- **Checking a template.** A template is checked three ways:
  - **On save, on the control plane.** `check_module` parses `main.tf` with `hcl-rs`. It refuses a variable with no default that no job passes, and a module that never uses `var.join_token`. The control plane does not run `tofu init` or `tofu validate`, because they start the provider binaries the module names.
  - **A validate job on the provisioners.** When a provisioner has no sandbox job to run, `claim_check` gives it the newest version of a template whose labels it carries and that it has not checked. It runs `tofu init` and `tofu validate`, and the outcome is a row in `template_checks`. A provisioner whose check of a version failed gets no job of that version, and `provision` counts only provisioners that did not fail it. A check the provisioner did not report is run again.
  - **A trial.** `POST .../templates/{name}/trials` makes a sandbox with `purpose = 'trial'` from the newest version. A task on the control plane waits for it to join, has it make and remove a working directory, and destroys it. A trial that reached `ready_at_secs` passed. A boot destroys every trial that is not destroyed.
- **The first template.** `deploy/templates/docker/main.tf` starts a container on the provisioner's Docker engine and copies `bosun_binary` into it.

## Consequences

- **Any platform.** Any platform with an OpenTofu provider can host sandboxes with a template only, and nothing in the control plane, the tool protocol or the agent's tools changes for it.
- **Nothing new on the node side.** A sandbox uses the tunnel, the executor, the clone and Edits unchanged, because it is a node.
- **Credentials stay with the team.** Platform credentials stay in the provisioner's environment, and team code runs only on team machines.
- **The control plane must be reachable.** It must have a `public_url` that each sandbox can reach. A sandbox on a network that cannot reach it never joins, and `provision` fails after 20 minutes.
- **One sandbox per session.** It is the session's working copy, and it keeps nothing when it ends: work that must last is pushed to the branch. Creating several sandboxes, and naming one per tool call, is not built.
- **Isolation is the template's.** Bosun does not check it. The Docker template shares the host's kernel, and on the default bridge it reaches the host's LAN.
- **Release order.** A provisioner and a sandbox must run a release that knows the job routes and `PollRequest.provisioner`. An older node sends no provisioner info, and gets no jobs.
- **The token in the environment.** The enrolment token is in the container's environment, where `docker inspect` shows it. It works once and for one hour, and the sandbox uses it at start.
- **An apply the control plane forgets.** An apply job that finishes after the control plane forgot the session is destroyed only by the boot-time cleanup, or by the next stop of that session.
- **A checked version can still fail.** A check proves the module is valid on that provisioner, not that the platform accepts it: an image that does not exist, or credentials that do not work, show only in a trial or a real sandbox. A trial costs a real sandbox for as long as it runs.
- **Checks on old versions.** Only a template's newest version is checked, so a sandbox of an older version is destroyed by a provisioner that may never have checked that version.
- **Approval.** No person approves a provisioning call. A model can make sandboxes, one per session, on any template its team has.

## Revisit When

- A session needs more than one sandbox, or a tool call needs to name the sandbox it runs in.
- A team needs Bosun to check a sandbox's network isolation, such as no route to the LAN or to the metadata address.
- A template's provider needs credentials that the team wants to keep in Setup, Secrets instead of the provisioner's environment.
- Provisioning a sandbox costs money a team wants a person to approve.
- A provisioner needs to run several jobs at once.

## Notes

- 2026-12-27: a sandbox has no credentials of its own, so the clone changed after all. `NodeCommand::Clone` carries an `env` of secrets for `git clone` only. A sandbox's clone turns a GitHub SSH address into its https form (`github_https_url` in `crates/bosun-common/src/edits.rs`) and sends the team's `GITHUB_TOKEN`, which git gives to `https://github.com` only, through the credential helper `git_push` already used (`GITHUB_CREDENTIAL_ARGS`). A session on a machine sends no `env` and clones with the machine's own credentials.
