# ADR: One shared Postgres database, with row-level security for each team

**Date:** 2026-12-06
**Author:** Raghav

## Context

One control plane serves several teams. Each team has its own sessions, transcripts, secrets, skill repositories, MCP servers, decisions, push subscriptions and model keys, and no team may read or change another team's rows. Some data belongs to no team: users, their identities at the identity providers, teams and their members, invitations, browser sign-in tokens, enrolled nodes and the push signing key.

Before this decision the control plane kept every row in one SQLite file, `<data_dir>/store.db`, with no notion of a team (`2026-08-30-sqlite-session-store.md`). The `Store` methods took no team, and every handler read the one store from `AppState`.

The agent loop, the crew streams, the push loop and the parked sweep all read and write the store from one control plane process. A tool result and its changed files are written in one transaction (`append_tool_result` with `record_file`). A session's event stream resumes from `events.seq`, so events must commit in the order their `seq` values were taken.

## Decision Drivers

- A missing `WHERE team_id = …` in one query must not show one team's rows to another.
- A handler cannot reach team data before the caller's membership is checked.
- One schema and one migration run, whatever the number of teams.
- The transactions the store already relies on keep working: a tool result with its files, a decision with its message, a sign-in that creates a user, an identity, a team and a member together.
- The store can later be reached by more than one control plane process.
- A build needs no running database.

## Options Considered

### Where the rows live

**1. One Postgres database for every team, with `team_id` leading every key and a row-level security policy on every team table. (chosen)**

Every team row carries its team, and Postgres itself hides other teams' rows from the application's role. One migration run serves every team, and one transaction can span any tables.

**2. A database or a schema per team. (rejected)**

Isolation comes from the connection, so a forgotten filter cannot leak. But every migration runs once per team, the control plane holds a pool per team, and the service tables, which every sign-in and every node request read, need a database of their own beside them. The background work that serves every team (the push loop, the agent loop restore at boot, the parked sweep) would open a connection to each team's database on each pass. Connection count and migration time grow with the number of teams.

**3. One SQLite file per team, served by Turso or a libSQL server. (rejected)**

Each team's file is apart from the others, as in option 2, and libSQL can replicate files. It adds a service the operator must run, or a hosted service that holds every team's data outside the operator's machines. Migrations run once per file, the service tables need another file, and the per-team background work opens every file on each pass. SQLite still allows one writer per file.

**4. One SQLite file with a `team_id` column. (rejected)**

It is the smallest change from the single-user store. SQLite has no row-level security, so isolation rests on every query's `WHERE` clause, which is the failure the first driver rules out. The file sits on the control plane's disk, so a second control plane process on another host cannot reach it, and every team's writes take turns behind one write lock.

**5. A wide-column store, such as Cassandra or ScyllaDB, for transcripts. (rejected for now)**

Transcripts (`messages`, `events`, `tool_calls`) are the largest and fastest-growing tables, and a wide-column store spreads them across machines. It is a second store with its own consistency model, and it gives up the transactions that write a tool result with its files and a decision with its message. Today's transcript volume fits one Postgres server. The plan for growth is the two tiers below.

### How the application is kept to one team

**1. Two layers: a `TeamStore` handle that holds the team, and forced row-level security under a role that owns nothing. (chosen)**

The handle makes the right team the only one a method can use. The policy catches a query that forgets the team, and a role that owns nothing cannot turn the policy off.

**2. A `team_id` argument on every store method. (rejected)**

Every call site would pass the team, and a call site that passed the wrong one would compile and run. Row-level security would still catch a missing filter, but not a wrong team.

**3. Row-level security alone, with the team set per connection. (rejected)**

A pooled connection keeps a session-level setting after it returns to the pool, so a later borrower would run as the earlier team. `SET LOCAL` inside each transaction ends with the transaction.

## Decision

- The control plane keeps all its data in one Postgres database, named by `database_url` in `serve.toml`. `bosun-store` uses `tokio-postgres` with a `deadpool-postgres` pool and no query macros, so a build needs no database. SQLite support is removed; `bosun serve admin import` reads an old `store.db` once (`cmd/bosun/src/import.rs`, `crates/bosun-store/src/import.rs`).
- Team tables are `sessions`, `messages`, `tool_calls`, `pending_asks`, `model_calls`, `events`, `skill_repos`, `skill_packages`, `skill_references`, `push_subscriptions`, `tree_files`, `mcp_servers`, `secrets`, `reader`, `decisions` and `provider_keys`. Each has `team_id TEXT NOT NULL`, its primary key starts with `team_id`, and each foreign key between team tables includes it. Names that were unique across the store, such as `secrets.name` and `mcp_servers.name`, are unique per team. `events.seq` stays one sequence for the whole database.
- Each team table has `ENABLE ROW LEVEL SECURITY`, `FORCE ROW LEVEL SECURITY` and the policy `team_isolation`: `USING (team_id = current_setting('app.team_id', true)) WITH CHECK (team_id = current_setting('app.team_id', true))`. Each also has the CHECK `team_id_not_empty` (`team_id <> ''`). After a transaction that set `app.team_id` ends, the setting reads as `''` on that connection, not as NULL, so the CHECK keeps any row from matching a connection whose team is unset.
- `TeamStore { pool, team_id, key }` in `crates/bosun-store/src/team_store.rs` runs every method in its own transaction that first calls `set_config('app.team_id', $1, true)`, and every insert writes `team_id` from the store. `TeamId::trusted` is the only way to make a `TeamId`. `bosun-store` makes one from a team id it reads from a row, such as `Directory::teams` for the boot code and the node row for a node's requests. Outside tests the control plane calls it only in the `Caller` extractor, after it checks the caller's `members` row (`crates/bosun-control/src/extract.rs`).
- A team's write transactions run one at a time: a write takes `pg_advisory_xact_lock(hashtextextended(team_id, 0))` after it sets the team. A crew or event reader moves its cursor past every `seq` it reads, so a team's events must commit in the order their `seq` values were taken. Readers read one team's events only, so order within a team is enough.
- `Directory { pool }` reads and writes the service tables: `users`, `identities`, `teams`, `members`, `invitations`, `auth_tokens`, `push_key`, `imports`, `enrolment_tokens` and `nodes`. They have no `team_id` policy, because the control plane reads them before it knows the caller's team.
- Migrations are the numbered files in `crates/bosun-store/migrations/`, embedded with `include_str!` and recorded in `schema_migrations` (`crates/bosun-store/src/migrate.rs`). Boot applies them only when `serve.toml` sets `database_owner_url`, a URL for the role that owns the tables; without it, boot fails unless every migration is applied. `0001_initial.sql` creates the role `bosun_app`, which owns nothing and has `SELECT`, `INSERT`, `UPDATE` and `DELETE` on the tables. `database_url` connects as `bosun_app`, and boot refuses it when its role is a superuser or has `BYPASSRLS` (`database::check_app_role`), because row-level security does not apply to such a role.
- Tests run against a real Postgres server named by `BOSUN_TEST_DATABASE_URL`. `bosun_test_support::test_database()` makes a fresh database per test and drops it after.

### Transcripts in two tiers, as a later step

The hot tier stays in Postgres: the newest messages and events of live trees, which the agent loop, the crew streams and the Log read. A later step moves the transcripts of stopped trees to a cold tier in object storage, read back only when a reader opens an old tree's Log. This sprint does not build the cold tier.

## Consequences

- A query that forgets its team reads no other team's rows and cannot write one. A `TeamStore` built for the wrong team still reads that team, so the `Caller` check is the layer that stops a wrong team.
- The service tables have no policy. A `Directory` method that takes a team id must filter on it in its SQL, and no policy catches one that does not.
- Every store method costs one transaction and one `set_config` round trip more than before.
- A team's writes take turns. Two teams whose ids hash to the same lock key share a lock. A slow write, such as a large import, holds up the team's other writes.
- The control plane needs a Postgres server, and the operator runs it, backs it up and upgrades it. The tests need one too, so a contributor runs `docker compose -f deploy/dev/compose.yaml up -d postgres` before `cargo test`.
- The control plane connects to Postgres without TLS (`NoTls` in `crates/bosun-store/src/database.rs`). The database must be on the same machine or on a network the operator trusts.
- Boot with only `database_url` cannot migrate. An upgrade that adds a migration needs `database_owner_url` for that boot, or the operator runs the migration as the owner first.
- `bosun_app` has `UPDATE` on the identity sequences, so an import can keep the old store's ids (`0002_imports.sql`).
- A change to a team table must add `team_id` to its key and keep its policy. A new team table must be added to the policy loop or given its own policy, as `0004_provider_keys.sql` does.

## Revisit When

- One Postgres server cannot hold the transcript volume: build the cold tier in object storage, or move transcripts to a store built for them.
- One team's writes wait on each other enough to show in latency, such as many live trees in one team.
- A team needs its data in a separate database or region, for a legal or contractual reason.
- A service table needs to be read by a caller who is not the control plane's own code.

## Notes

- 2026-12-06: `0006_team_models.sql` adds the team tables `model_connections` and `team_models`, and drops `provider_keys`: see `2026-12-06-team-model-connections.md`.
