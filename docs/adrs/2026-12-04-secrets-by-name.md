# ADR: Agents use secrets by name, and the control plane redacts every value

**Date:** 2026-12-04
**Author:** Raghav

## Context

An agent's commands need credentials: a token to push to GitHub, a token to publish a crate. Before this decision a command could only use what the node's own environment held, and a value the command printed reached the model, the transcript and every client.

The control plane runs each session's agent loop and keeps the SQLite store (`2026-11-12-client-api.md`). Tool calls run on the node through the executor: the control plane sends a `ToolOp::Call` over the node tunnel, and `run_call` in `bosun-executor` runs it. The `shell` tool starts `sh -c` in `start_shell`, and its output streams back as `ToolMsg::Event` frames, which the loop forwards to the session's live view before it records the result. The loop stores each tool result twice: in `tool_calls` (`Store::complete_tool_call`) and as a `Block::ToolResult` message, whose insert also writes a `message` event that the streams carry. Each turn reads its window back from the stored messages before it asks the model.

There is one user and no authentication. MCP credentials are already stored in plain text in `mcp_servers`.

## Decision Drivers

- The model never sees a secret's value, in a request or in a result.
- No transcript, event, stream or tool call row holds a value.
- A command uses a secret without the model knowing the value.
- The node's behaviour for commands that use no secret does not change.
- A client can manage secrets through the API alone, and never reads a value back.

## Options Considered

### How a command gets a value

- **Chosen: the call names the secrets, and the node sets them for that command.** The `shell` tool takes `secrets: string[]`. The control plane reads the values from the store and sends them in `ToolOp::Call.env`, and `start_shell` sets each with `Command::envs` on top of the environment the node inherited. The model writes `$NAME` in the command. Only the command that asked gets the values.
- **Put the values in the node's environment.** Every command would get every secret, and the node would need to be told of each change. Rejected: it widens each value's reach to every command on the machine.
- **Replace `$NAME` in the command text on the control plane.** The value would be in the command the node runs and in the process list, and the tool call row would store it unless it was rewritten. Rejected: the value would leave the environment boundary the shell already gives.

### The node's own environment

- **Chosen: the shell keeps inheriting the node's environment.** A command sees what the node process sees, as before, plus the secrets it named.
- **Start each shell with a minimal environment.** A command would see only `PATH`, `HOME` and the secrets it named, so a token in the node's environment would not reach the model through `env`. Rejected by the user: builds and tools on the node rely on its environment, and the node's environment is the operator's to manage.

### Where redaction happens

- **Chosen: in the store, where a tool result is written, and in the loop for live output.** `insert_message` replaces every stored value in a `Block::ToolResult` before it writes the message and its event, and `complete_tool_call` does the same for the `tool_calls` row. Every tool's result passes through these two writes, so a new tool needs no redaction of its own. The loop reads the model's window back from the store each turn, so the model receives the redacted rows. Live output never reaches the store, so `run_tool_call` and `run_mcp_call` pass it through a `StreamRedactor` before the delta sink.
- **In the tool executor on the control plane.** It would cover node tools only, not MCP results, `skill` results or results the loop builds itself. Rejected: each new source of results would need its own redaction.
- **Only on the node.** The node knows only the values the call sent, not a stored value that a command found elsewhere, such as in a file. Rejected as the only place. The node still redacts the values of the call's own secrets, because it writes output the control plane never sees: a result too large to send inline is written to `tool-output/` in the working copy (`spill_to_file` in `bosun-node`). The node redacts the live `ToolMsg::Event` text, the spilled file, its preview, and an error and its log line with the call's `SecretEnv`, and writes `tool-output/.gitignore` holding `*`, so a commit of the whole working copy leaves the spills out.

### How a value is matched

- **Chosen: exact values, longest first.** `Redactor` replaces each occurrence of each stored value with `[secret NAME]`. A value that contains another is replaced whole. `StreamRedactor` holds back the end of a chunk that could be the start of a value until the next chunk shows whether it is one, so a value split across two chunks is still found.
- **Also match encodings (base64, URL encoding).** Rejected for now: each encoding adds cost to every result and still leaves others.

### Short values

- **Chosen: a value is at least 8 characters.** A short value such as `test` would replace ordinary words in every result. `PUT /api/v1/secrets/{name}` refuses a shorter value with `secret_value_invalid`. A value is at most 8 KiB, which bounds the work the live redaction does per chunk.

### How the model learns the names

- **Chosen: the loop appends the stored names to the `shell` tool's description each turn.** The tool list is built for every turn, so a secret added during a session is offered at its next turn. The fixed description in `canonical_tools` tells the model to list a name in `secrets` and write `$NAME`.
- **In the system prompt.** Rejected: the names belong to one tool, and the system prompt layers are about the session and its standards.

## Decision

- The `secrets` table holds `name` (`[A-Z][A-Z0-9_]*`, at most 64 bytes), `value`, `created_at_secs`, `updated_at_secs`, `last_used_at_secs` and `uses`.
- `GET /api/v1/secrets` lists `SecretInfo` rows: name, times and uses, never a value. `PUT /api/v1/secrets/{name}` with `{value}` creates or replaces a secret. `DELETE /api/v1/secrets/{name}` removes one. The codes are `secret_name_invalid`, `secret_value_invalid` and `secret_not_found`.
- A `shell` call's `secrets` names are resolved by `Store::use_secrets`, which counts a use on each in one transaction. An unknown name fails the call before it reaches the node, with an error that names it. `ToolOp::Call.env` carries the values, and its `Debug` prints names only.
- `start_shell` sets the values for that command only, on top of the inherited environment.
- The store replaces every stored value in each tool result it writes, and returns the message as stored, which is what the loop keeps in its window. The loop replaces every stored value in live tool output and in the errors it logs. The node replaces the values of the call's own secrets in what it sends, spills and logs, and git ignores `tool-output/`.
- Setup lists the secrets with their uses and last use, and adds, replaces and removes them. The value field is a password field, and no screen shows a value.

## Consequences

- The model, the transcript, the events, the streams and the tool call rows hold `[secret NAME]` where a command printed a stored value.
- A command can still send a value it uses anywhere it can reach: to a server, into a file it commits, or changed so that it no longer matches, such as reversed or split. Redaction stops a value reaching the model by accident. It does not stop a command that sets out to leak it.
- Redaction matches exact values only. An encoded value, or part of one, passes through.
- A large output that the node writes to a file in the working copy holds `[secret NAME]` for the call's own secrets, but a stored value the command did not name and found elsewhere stays raw in that file. The model reads the file through `file_read`, whose result the control plane redacts.
- Rows stored before a secret existed are not redacted. Redaction runs when a result is written, not over the history.
- A secret added while a call runs is not redacted in that call's live output: the loop reads the values once, when the call starts. The stored result is redacted.
- The values cross the network to the node inside the tool frame. Without TLS on the node tunnel they cross it in plain text.
- The shell still inherits the node's environment, so a value set there is not a secret in this sense and is not redacted.
- Values are stored in plain text in the SQLite file, as MCP credentials are. Anyone who can read the control plane's data directory can read them.
- Each tool result write reads the `secrets` table. The table is small, and the read is one prepared statement.
- The live view can hold back up to one value's length of output until the next chunk arrives.
- A node of an earlier release drops `env`, so a command that names a secret runs without it until the node updates.

## Revisit When

- Bosun has more than one user, or authentication: values then need encryption at rest and access rules.
- Credentials such as `github_token`, model keys or MCP credentials move into this table.
- A leak through an encoded value is seen, which would make matching encodings worth the cost.
- The node runs commands for more than one operator, which would make the inherited environment a leak to close.

## Notes

- 2026-12-06: Secrets belong to a team: the `secrets` table is keyed by `(team_id, name)` and the routes are under `/api/v1/teams/{team}/secrets`. Values are sealed at rest with the team's key, and so are MCP server tokens: see `2026-12-06-team-model-keys-sealed-at-rest.md`. Every secret is shared by the whole team; secrets for one person only are not built.
