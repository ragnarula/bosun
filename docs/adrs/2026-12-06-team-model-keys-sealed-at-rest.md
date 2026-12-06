# ADR: Each team brings its own model keys, and keys and secrets are sealed at rest

**Date:** 2026-12-06
**Author:** Raghav

## Context

The agent loop runs on the control plane and calls the model providers' APIs (`2026-08-30-agent-loop-on-control-plane.md`). Before this decision each `[models.*]` entry in `serve.toml` held the operator's `api_key`, so every session's model calls were billed to the operator. Secrets and MCP server credentials were stored as plain text in the store (`2026-12-04-secrets-by-name.md`).

One control plane now serves several teams, in one shared Postgres database (`2026-12-06-shared-postgres-with-row-level-security.md`). Each team pays for its own model calls. The database and its backups may be kept on other machines than the control plane, and by other people.

The agent loop stays on the control plane. It builds every model request from the transcript and receives every reply, so the control plane holds each team's prompts and outputs in plain text while it works, and its operator can read them.

## Decision Drivers

- No team's work is billed to another team or to the operator.
- A key removed by a team is not used by the next model call.
- A key or secret value is sealed at rest, and no route returns one.
- A copy of the database, or of a backup, reveals no key, secret or MCP token without the master key.
- A sealed value copied to another team, table, column or row does not open there.
- Callers inside the control plane keep handling plain values; sealing happens in the store.
- No new service for the operator to run.

## Options Considered

### Whose key a model call uses

**1. One key per provider for each team, read from the team's store before each model call. (chosen)**

A removed or replaced key takes effect at the next call. The read is one small query per call, next to a model call that takes seconds.

**2. The operator's key in `serve.toml`, as before. (rejected)**

Every team's work would be billed to the operator, and the operator would need a way to charge it back.

**3. One key per user. (rejected)**

A team's work is billed to the team, and a tree started by one member keeps running after that member leaves. Each team has one member today, so a key per user would give nothing more.

**4. Read the key once when a session's loop starts. (rejected)**

A removed key would keep being used by every loop that started before the removal, until the control plane restarts.

### How values are sealed

**1. AES-256-GCM under a key for each team, derived with HKDF-SHA256 from one master key, with the place a value is stored as the associated data. (chosen)**

A team key is derived when a `TeamStore` is made, so no key is stored. `ring` is already in the dependency tree.

**2. Plain text, as before. (rejected)**

Anyone who reads the database or a backup reads every key and secret.

**3. One key for every value, the master key itself. (rejected)**

A value copied from one team's row to another team's row would open there. The associated data could hold the team id, but a key per team also keeps the derivation in one place and lets a later step give a team its own key.

**4. A random data key per team, stored wrapped by the master key. (rejected for now)**

It lets the master key change by re-wrapping only the data keys, not every value. It needs a table of wrapped keys, a way to make a team's key at team creation, and the rotation path that is not built yet. Derivation needs none of that.

**5. An external key management service. (rejected)**

Every operator who runs Bosun would need one, and every value read would wait on it.

**6. `pgcrypto` in Postgres. (rejected)**

The key would travel to the database inside each statement. Postgres can log statements, and `tokio-postgres` logs each statement's parameters at `debug`.

## Decision

### Keys per team

- A `[models.*]` entry holds the provider, the model name, the prices and the limits, and no key. Boot fails when an entry still sets `api_key`.
- `provider_keys` (`0004_provider_keys.sql`) holds one row per `(team_id, provider)`: `label`, the sealed `value`, `created_by`, `created_at_secs` and `last_used_at_secs`. It has the `team_isolation` policy. `model_calls` records `user_id` (the tree's `created_by`) and `provider`.
- `PUT /api/v1/teams/{team}/keys/{provider}` creates or replaces a key and `DELETE` on the same path removes it; both need the `Admin` extractor. `GET /api/v1/teams/{team}/keys` lists `ProviderKeyInfo`: provider, label, times, and the users whose trees made model calls with it. No route returns a value. The codes are `provider_unknown`, `provider_key_invalid`, `provider_key_not_found`, `provider_key_missing` and `forbidden`.
- `Models::connect` in `crates/bosun-agent/src/adapters.rs` reads the provider's key with `TeamStore::provider_key` before each model call and builds the `Anthropic` or `OpenAi` adapter for that call with `provider_for`. With no key, the turn ends with an error event that names the provider, and the session waits for the reader. `POST /api/v1/teams/{team}/sessions` calls `Models::check_key` and fails with `provider_key_missing` before it creates anything.

### Sealing

- `serve.toml` sets `master_key` as `env:VAR`, naming an environment variable that holds 32 bytes in base64. Boot and `bosun serve admin import` fail when it is missing, is not `env:VAR`, or does not decode to 32 bytes.
- `bosun_common::seal` (`crates/bosun-common/src/seal.rs`) holds `MasterKey`, `TeamKey`, `SealedAt`, `Sealed`, `seal` and `open`. `TeamKey::derive` is HKDF-SHA256 of the master key with an empty salt and the `info` `bosun team key v1\0` followed by the team id. The version in `info` lets a later key for another purpose, or a second version, differ from this one under the same master key.
- `seal` uses AES-256-GCM with a random 96-bit nonce per value. The associated data is `SealedAt`: the table, the column and the row's name, as `table.column`, a zero byte, and the name. A value opens only with its team's key at the place it was sealed for. `Sealed` is the nonce followed by the ciphertext and its tag, stored as one `BYTEA`. `MasterKey` and `TeamKey` print `[redacted]` in `Debug`, and the master key's bytes are zeroed on drop.
- `TeamStore::for_team` derives the team key and holds it. `set_provider_key`, `provider_key`, `set_secret`, `use_secrets`, `secret_value`, and the writes and reads of `mcp_servers.bearer_token`, `oauth_client_secret`, `oauth_access_token` and `oauth_refresh_token` seal and open through it, so callers handle plain values. A secret that does not open is left out of the redactor, and an MCP server whose token does not open is left out of the enabled servers; each is logged once per process.
- `0003_sealed_values.sql` changes those columns to `BYTEA` and clears the plain values stored before it, because SQL cannot seal them. `bosun serve admin import` seals each secret and MCP token as it copies it.
- A value a team enters is used exactly as entered. The control plane's environment is shared by every team and holds the master key's variable, so `env:VAR` is read only from the operator's `serve.toml` (`database_url`, `database_owner_url`, `master_key`, the identity providers' `client_secret` and `github_token`). Adding or changing an MCP server whose `bearer_token`, `oauth_client_id` or `oauth_client_secret` starts with `env:` fails with `credential_env_not_allowed` (400) and stores nothing. A stored MCP credential that starts with `env:`, from a row written before this decision, is not resolved: the server does not connect, and its row's error names the field and not the value.

### What sealing protects against, and what it does not

Sealing protects the values in the database and its backups. A person who has a copy of the database, but not the master key, reads no model key, secret or MCP token, and cannot move a sealed value to a place where it opens.

Sealing does not protect against the operator of the control plane. The control plane holds the master key and opens each value to use it: it sends model keys to the providers, secret values to the nodes, and MCP tokens to the MCP servers. The agent loop runs on the control plane, so the operator can also read every team's prompts, transcripts and tool output. The promise to a team is that its keys and secrets are sealed at rest and never returned through the service, not that the operator cannot read them.

Transcripts are not sealed: `messages`, `events`, `tool_calls` and `tree_files` are plain text in the database, and a copy of the database reveals them.

## Consequences

- Each team pays for its own model calls, and Setup, Keys shows who used each key and when.
- A removed key stops at the next model call. Each call costs one more store read.
- A team without a key cannot start a session. An operator upgrading from a single-user release adds the keys in Setup after the first sign-in.
- The master key is the one secret that opens everything. It lives in the control plane's environment, apart from the database. A lost or changed master key leaves every sealed value unreadable: each team enters its keys and secrets again, and sets or authorizes its MCP servers again. There is no rotation.
- The upgrade clears every secret and MCP token stored before `0003_sealed_values.sql`, unless they come through `bosun serve admin import`, which seals them.
- A database copy still shows which teams have keys for which providers, the labels, the secret names, and every transcript.
- `tokio_postgres` logs statement parameters at `debug`, and those parameters hold sealed values and transcripts. The log filter keeps `tokio_postgres` at `info` unless the filter names it (`docs/developer/logging.md`).
- A team that wrote an MCP credential as `env:VAR` for one user enters the value itself again. No value a team enters can name a variable of the control plane's environment, so the master key stays inside the control plane.

## Revisit When

- Transcripts must be sealed at rest: seal `messages`, `events`, `tool_calls` and `tree_files` with the team key.
- The master key must change, or a team must hold its own key: add stored, wrapped data keys.
- A team needs the operator to be unable to read its work: the agent loop must then run where the team controls it, which reverses `2026-08-30-agent-loop-on-control-plane.md`.
- Teams have more than one member and want keys or secrets for one person only.
- Teams need spend limits per key.

## Notes

- 2026-12-06: A `[models.*]` entry is now a slot, and its provider, name, base URL and prices are the slot's default. A team may map a slot to a connection of its own, with a key sealed at `model_connections.key`; `provider_keys` stays and holds the team's keys for the defaults. `Models::connect` resolves the slot before every model call, and `check_key` is now `check_ready`. Setup, Keys is now the Keys for the defaults list in Setup, Models. See `2026-12-06-team-model-connections.md`.
- 2026-12-06: Team provider keys and operator defaults are removed, because every team should do its own setup. Every team sets up each slot through one of its own connections, and a connection's key is the only model key a team stores. `0006_team_models.sql` drops `provider_keys`. The `/api/v1/teams/{team}/keys` routes, Keys for the defaults in Setup, Models, `set_provider_key`, `provider_key` and the codes `provider_unknown`, `provider_key_invalid`, `provider_key_not_found` and `provider_key_missing` are gone. Sealing is unchanged. See `2026-12-06-team-model-connections.md`.
