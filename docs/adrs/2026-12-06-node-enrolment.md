# ADR: Nodes enrol in one team, and every node request carries a node token

**Date:** 2026-12-06
**Author:** Raghav

> Extended by `2026-12-27-sandboxes-from-templates.md`: the control plane also makes an enrolment token for each sandbox when a provisioner claims its apply job. `enrolment_tokens.sandbox_id` and `nodes.sandbox_id` record the sandbox, and a destroy that succeeds deletes that node's row.

## Context

A node runs on a machine and dials the control plane only: it long-polls `POST /node/v1/poll` for commands and holds one tunnel at `GET /node/v1/tunnel/{node}` for tool calls (`2026-08-21-nodes-dial-out-only.md`, `2026-09-03-one-tunnel-per-node.md`). Before this decision a node named itself in the poll, and the control plane believed it. Anyone who could reach the control plane could poll as any node name, take its commands and answer its sessions' tool calls.

One control plane now serves several teams (`2026-12-06-shared-postgres-with-row-level-security.md`). Each team runs its sessions on its own machines. A tool call carries the session's secret values to the node (`2026-12-04-secrets-by-name.md`). Two teams may each have a machine named `alpha`.

## Decision Drivers

- Only a machine a team administrator added can run that team's work.
- A team's sessions never run on another team's machine, and its machines never run another team's sessions.
- The control plane knows a node's team from what the node sends, not from a name the node chooses.
- Adding a machine needs no secret typed into a config file, and the secret it gets can be revoked from Setup.
- A secret value never crosses the network in plain text.
- A removed node stops for good and does not restart in a loop.
- A copy of the database holds nothing that lets someone pose as a node.

## Options Considered

### How a node proves which node it is

**1. A one-time enrolment token, exchanged for a long-lived node token that every request carries. (chosen)**

A team administrator makes the enrolment token in Setup, and it works once and for one hour. The node exchanges it for a node token and keeps that in a file. The control plane keeps only hashes of both.

**2. A shared token per team in `node.toml`. (rejected)**

Every machine of a team would hold the same secret, so removing one machine would mean changing the token on every other. The administrator would copy a long-lived secret by hand, and it would sit in a config file that people copy between machines.

**3. Mutual TLS with a client certificate per node. (rejected)**

It needs a certificate authority, a way to issue and revoke certificates, and TLS ended at the control plane itself, not at a proxy in front of it. A bearer token over TLS gives the same proof with the HTTP stack Bosun already has.

**4. The node name alone, inside a trusted network, as before. (rejected)**

Any team that can reach the control plane could pose as another team's node.

### How the control plane keeps a node's team

**1. Key the node registry, the command queue and the tunnel registry by `(team_id, name)`, with the team taken from the node token. (chosen)**

Two teams can use the same name, and a lookup that has no team cannot compile.

**2. Make node names unique across the control plane. (rejected)**

Teams would see each other's names when one is taken, and an imported team could not keep the names its sessions already refer to.

### TLS between nodes and the control plane

**1. A node refuses a `cp_url` that is plain `http` unless its host is `localhost`, `127.0.0.1` or `::1`. (chosen)**

**2. Allow plain `http` anywhere, as before. (rejected)**

The node token and every secret value a tool call carries would cross the network readable by anyone on the path.

**3. Encrypt the tunnel frames inside Bosun. (rejected)**

It would build a second TLS. A control plane serves HTTPS with `tls_cert` and `tls_key`, or sits behind a proxy that does.

### Updating nodes

**1. Nodes update themselves to the control plane's version, and Setup, Machines sends a forced update. (chosen)**

**2. Keep `bosun update <node>` in the CLI. (rejected)**

The CLI would need to sign in as a team administrator to call a team route. The front end already signs in, and a forced update is an administrator's action in Setup, Machines.

## Decision

- The service tables `enrolment_tokens` (`token_hash`, `team_id`, `created_by`, `expires_at_secs`, `used_at_secs`) and `nodes` (`team_id`, `name`, `token_hash` unique, `enrolled_at_secs`, primary key `(team_id, name)`) are in `0005_nodes.sql`. They have no row-level security, because the control plane reads them before it knows the team. Both keep only the SHA-256 hash of a token (`crates/bosun-store/src/nodes.rs`).
- `POST /api/v1/teams/{team}/nodes/enrolment` needs the `Admin` extractor and answers `{token, expires_at_secs, command}`: an enrolment token of 128 random bits, valid for one hour (`ENROLMENT_TOKEN_SECS`), and the command `bosun node --join <token>`. The front end shows it once.
- `POST /node/v1/enrol` with `{token, node_name}` checks and uses the token in one statement, so two enrolments with one token enrol one node. It refuses a name the team has already enrolled, writes the `nodes` row with the hash of a new node token of 256 random bits, and answers `{node_token, team_id}`. The codes are `enrolment_token_invalid`, `node_name_invalid` and `node_name_taken`.
- `bosun node --config node.toml --join <token>` sends the token and `node_name` to `cp_url`, writes the node token to `<work_dir>/node-token` with mode `0600`, and starts the node (`crates/bosun-node/src/node_token.rs`). A start without the file exits with a message that says to run `--join`. A start with `--join` when the file exists skips the enrolment.
- Every poll and tunnel request carries `Authorization: Bearer <node token>`. The `AuthenticatedNode` extractor in `crates/bosun-control/src/extract.rs` hashes the token and finds the node's `(team_id, name)` with `Directory::node_by_token_hash`. A request with no token, an unknown token, or a `PollRequest.node_name` or `{node}` path segment that is not the enrolled name gets `unauthenticated`.
- `NodeRegistry`, `CommandQueue` and `TunnelRegistry` key nodes by `(TeamId, String)`. A session runs only on a node of its own team: `node_for` and `least_busy` see only the team's nodes, and a session that names another team's node gets `node_not_found`, the same answer as for a name that does not exist. The tool dispatch looks up the tunnel by the session's team and node. `GET /api/v1/teams/{team}/nodes` lists the team's enrolled nodes, with those that are down.
- `DELETE /api/v1/teams/{team}/nodes/{name}` needs `Admin`. It deletes the `nodes` row, drops the node from the registry and closes its tunnel.
- When the control plane answers `unauthenticated`, the node logs an error that says it was removed or its token is wrong, and exits with status 2 (`UNAUTHENTICATED_EXIT_CODE` in `cmd/bosun/src/main.rs`). A service manager can be told not to restart on that status, such as `RestartPreventExitStatus=2` in systemd.
- `NodeConfig::validate` refuses a `cp_url` whose scheme is `http` unless its host is `localhost`, `127.0.0.1` or `::1`, and the node does not start.
- `bosun update` updates only the CLI. A forced node update goes through `POST /api/v1/teams/{team}/nodes/{name}/update` from Setup, Machines. A node downloads its update from the release feed, not from the control plane, and that request carries no node token.

## Consequences

- A team's work runs only on machines its administrator enrolled, and a machine runs only one team's work.
- A copy of the database holds token hashes, which let no one pose as a node.
- Anyone who reads `<work_dir>/node-token` on the machine can pose as that node until it is removed in Setup. The file's mode limits it to the node's user.
- A node token does not expire and is not rotated. Removing the node in Setup is the only way to end it.
- A machine serves one team. A person who wants the same machine for two teams runs two nodes with two work directories.
- A removed node exits with status 2 and stays stopped. To bring it back, the administrator makes a new enrolment token and runs `--join` again after deleting the old `node-token` file.
- A node of an earlier release sends no token and is refused. Every machine needs the new release before it can enrol, and the operator installs it by hand once.
- The control plane must be reached over HTTPS from any machine other than its own. A setup that ran over plain HTTP on a private network needs a certificate, `ca_cert` on each node for a private CA, or a proxy that serves HTTPS.

## Revisit When

- One machine should serve several teams, such as a shared build machine.
- Node tokens need to expire or rotate, or a stolen token must be detected.
- Nodes run on machines the team does not control, which would call for proof of the machine itself, such as hardware attestation.
- The CLI signs in, so it could send a forced node update itself.
