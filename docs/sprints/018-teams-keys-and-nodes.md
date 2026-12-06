# Sprint 018 — Teams, keys and nodes

Bosun gets users and teams. The store moves from one SQLite file to one shared Postgres database, where every team row carries `team_id` and row-level security hides other teams' rows. People sign in through external identity providers, and a first sign-in is accepted only with an invitation code. Every user has a personal team, and every client route that reads or changes team data moves under `/api/v1/teams/{team}/`. Each team brings its own model API keys, which are sealed at rest and never readable, and enrols its own machines, which run work only for that team. This covers milestones 1 to 3 of the hosted service design; shared teams and shared sessions follow in later sprints.

Status: **complete**.

> The requirements are in the "Bosun hosted service for teams: PRD" document. The design is in the "Bosun hosted service for teams: design and proposal" document. The jobs are in the "Bosun multi-user and multi-organisation: jobs to be done" document.

## Confirmed decisions

- **One shared Postgres database.** It replaces `<data_dir>/store.db`. `serve.toml` gains `database_url` (a literal or `env:VAR`). SQLite support is removed from `bosun-store`; `bosun serve admin import` reads an old file once.
- **`team_id` leads every key.** Every team table has `team_id TEXT NOT NULL`, its primary key starts with `team_id`, and every foreign key between team tables includes it. Names that were global keys (`secrets.name`, `mcp_servers.name`, `skill_repos.repo`, `skill_packages.address`) become unique per team.
- **Two layers keep teams apart.** `TeamStore` holds a `team_id`, and every query method takes the team from it. Every team table has a row-level security policy `team_id = current_setting('app.team_id')`, and `TeamStore` starts each transaction with `SET LOCAL app.team_id`. The application's role does not own the tables and cannot bypass the policy.
- **Service tables are separate.** `users`, `identities`, `teams`, `members`, `invitations`, `auth_tokens` and `push_key` have no `team_id` and no policy. Only the `Directory` struct reads and writes them.
- **`tokio-postgres` with `deadpool-postgres`.** No query macros, so building needs no database. Migrations are numbered SQL files in `crates/bosun-store/migrations/`, embedded with `include_str!` and recorded in a `schema_migrations` table, applied in order at boot. Boot applies them only when `serve.toml` sets `database_owner_url`, a URL for the role that owns the tables; without it, boot checks that every migration is applied and fails if one is not. `database_url` connects as `bosun_app`.
- **Tests need Postgres.** `deploy/dev/compose.yaml` gains a `postgres` service. `bosun-test-support` reads `BOSUN_TEST_DATABASE_URL`, creates a fresh database per test and drops it after. A test run without the variable fails at the first store test with a message that names it.
- **Sign-in through identity providers only.** `serve.toml` gains `[[identity_providers]]` (`id`, `kind` = `oidc` | `github`, `issuer`, `client_id`, `client_secret`, `scopes`) and `public_url`. The control plane runs the authorization code flow with PKCE, reusing `code_verifier` and `code_challenge` from `mcp_oauth.rs`. Bosun stores no password and does not keep the provider's tokens.
- **Invitation required for a first sign-in.** An identity with no row in `identities` is accepted only with a valid, unused invitation code. Without one the control plane creates nothing and answers `invitation_required`. This sprint has only service invitations, made by the operator with `bosun serve admin invite`. Team invitations come with shared teams.
- **Every user has a personal team**, created with the user. It has one member, the user, as `admin`. A personal team takes no other members.
- **Browser sessions are cookies.** A random 256-bit token in an `HttpOnly`, `Secure`, `SameSite=Lax` cookie named `bosun_session`, stored as a SHA-256 hash in `auth_tokens`, valid for 30 days from its last use.
- **The team is in the path.** Team routes move under `/api/v1/teams/{team}/`. `AppState` stops holding a store; a handler reaches team data only through the `Caller` extractor.
- **Every team brings its own model keys.** `serve.toml` keeps the model catalogue (provider, name, prices, limits) and the personas, and loses `api_key`. A team stores one key per provider in `provider_keys`. The agent loop reads the key before each model call, so a removed key is not used by the next call. A session whose model's provider has no key fails at creation with `provider_key_missing`. Keys never leave the control plane.
- **Keys and secrets are sealed at rest.** `serve.toml` gains `master_key` (`env:VAR`, 32 bytes in base64). Each team's data key is HKDF-SHA256 of the master key with the team id as `info`. `provider_keys.value`, `secrets.value` and the tokens in `mcp_servers` are sealed with AES-256-GCM under the team key, with a random 96-bit nonce per value. No route returns a key or secret value.
- **Every node belongs to one team.** A team administrator makes a single-use enrolment token; `bosun node --join <token>` exchanges it for a node token. Every poll and tunnel sends `Authorization: Bearer <node token>`, and the control plane finds the node's team from the token's hash. `NodeRegistry` keys nodes by `(team_id, name)`, and a team's sessions run only on that team's nodes.
- **TLS between nodes and the control plane.** Secret values cross the tunnel, so a node refuses a `cp_url` that is not `https://` unless its host is a loopback address.

## CLI surface

`bosun serve` gains two subcommands: `bosun serve admin invite` prints a service invitation link, and `bosun serve admin import <store.db>` copies a single-user SQLite store into a new personal team and prints an invitation link whose user owns that team. Both read `serve.toml` for `database_url` and `public_url`. `bosun node` gains `--join <token>`, which enrols the node with the control plane in `node.toml`'s `cp_url` and saves the node token. `serve.toml` gains `database_url`, `public_url`, `master_key` and `[[identity_providers]]`, and each `[models.*]` entry loses `api_key`.

## User stories in implementation order

### Phase 0 — Postgres

- [x] **S1 — Postgres for development and tests**

As a developer, I want a local Postgres and a test helper that gives each test its own database, so every later story can test against the real store.

- `deploy/dev/compose.yaml` gains a `postgres:17` service with a named volume and a health check, and `deploy/dev/README.md` says how to start it and which `BOSUN_TEST_DATABASE_URL` to export.
- `bosun_test_support::test_database()` connects to `BOSUN_TEST_DATABASE_URL`, creates a database named `bosun_test_<random>`, runs the migrations, and returns its URL with a guard that drops the database when the test ends.
- Without the variable it panics with "set BOSUN_TEST_DATABASE_URL to a Postgres server; see deploy/dev/README.md".
- Tests: two tests that run at the same time get different databases; a dropped guard leaves no database behind.

- [x] **S2 — The schema in Postgres, with `team_id` and row-level security**

As a developer, I want today's tables in Postgres with a team on every row, so isolation is part of the schema and not of each query.

- `migrations/0001_initial.sql` creates the service tables and the team tables. Team tables are today's `SCHEMA` tables with `team_id` added: `sessions`, `messages`, `tool_calls`, `pending_asks`, `model_calls`, `events`, `skill_repos`, `skill_packages`, `skill_references`, `push_subscriptions`, `tree_files`, `mcp_servers`, `secrets`, `reader` and `decisions`. `push_key` stays a single service-wide row.
- `sessions` gains `created_by TEXT NOT NULL`, the user who started the tree. `push_subscriptions` gains `user_id`. `reader` is keyed by `(team_id, user_id)` instead of a single row.
- `events.seq` stays one sequence across the database, so a session's events stay ordered and resumable with `Last-Event-ID`.
- Every team table gets `ENABLE ROW LEVEL SECURITY`, `FORCE ROW LEVEL SECURITY` and the policy `USING (team_id = current_setting('app.team_id', true)) WITH CHECK (team_id = current_setting('app.team_id', true))`. The migration creates a `bosun_app` role that owns nothing; the control plane connects as it.
- `Store::open`'s `column_exists` migrations and the `SCHEMA` const are removed.
- Tests: with `app.team_id` set to team A, a `SELECT` on each team table returns none of team B's rows, and an `INSERT` with team B's id fails; with `app.team_id` unset, every team table reads empty.

- [x] **S3 — `TeamStore` over Postgres**

As a developer, I want every store method to run inside one team, so no caller can read or write another team's rows by mistake.

- `Store` becomes `TeamStore { pool: deadpool_postgres::Pool, team_id: TeamId }`. `TeamId` is a newtype over `String` with no public constructor outside `bosun-store` and the `Caller` extractor.
- Each of the 92 public methods in `store.rs` keeps its name, arguments and result, and runs in a transaction that starts with `SET LOCAL app.team_id`. `with_conn`, `with_session`, `with_skill_repo` and `with_mcp_server` become async helpers over the pool.
- `Store::append_tool_result` keeps its single transaction with `record_file`, and the `Redactor` keeps running on every stored tool result.
- `Directory { pool }` holds the service-table methods: users, identities, teams, members, invitations and auth tokens.
- Background work that serves every team (the agent loop restore at boot, `push::run`, the parked sweep, `McpManager`) lists teams with `Directory::teams()` and takes a `TeamStore` per team with `TeamStore::for_team`, which only `bosun-control`'s boot code calls.
- The existing store tests move to Postgres through `test_database()` and keep their assertions.
- Tests: every existing store test passes; a test gives two `TeamStore`s the same session id and shows each sees only its own row.

- [x] **S4 — Import a single-user store**

As the operator, I want my existing sessions, secrets and settings moved into the new database, so upgrading loses nothing.

- `bosun serve admin import <store.db>` opens the SQLite file read-only with `rusqlite` (kept as a dependency of the command only), creates a team with no `personal_of`, copies every row of every table with that team's id, and sets `sessions.created_by`, `push_subscriptions.user_id` and `reader.user_id` to a placeholder user.
- It creates a service invitation bound to that team and prints its link. The person who signs in with it becomes the team's user: `personal_of` is set to their user id, and the placeholder is replaced with it, in one transaction.
- The import is refused when the file is not a Bosun store or when a team was already imported from a file with the same path and size, so running it twice by mistake does nothing.
- Tests: a SQLite store built with the old schema and one row in each table imports, and every row reads back through `TeamStore`; a second import of the same file is refused.

### Phase 1 — Identity

- [x] **S5 — Identity providers in `serve.toml`**

As the operator, I want to list the identity providers people sign in with, so Bosun keeps no passwords.

- `ControlConfig` gains `public_url: Option<String>`, `database_url: String` and `identity_providers: Vec<IdentityProviderConfig>`. `IdentityProviderConfig` holds `id` (`[a-z0-9-]+`), `kind` (`oidc` | `github`), `issuer` (required for `oidc`), `client_id`, `client_secret` (a literal or `env:VAR`) and `scopes` (default `openid email profile` for `oidc`, `read:user user:email` for `github`).
- Boot fails with a message that names the field when `public_url` is missing while a provider is listed, when two providers share an `id`, or when an `env:` value is unset.
- For `oidc`, boot fetches `<issuer>/.well-known/openid-configuration` and keeps the authorization, token and JWKS endpoints. A provider whose discovery fails is logged at `error` and left out of the sign-in list until the next boot.
- `GET /api/v1/auth/providers` lists `{id, kind, name}` for the providers in service. It needs no sign-in.
- Tests: config parsing, each boot refusal, discovery against a stub provider.

- [x] **S6 — Sign in through a provider**

As a user, I want to sign in with the account I already have, so I never create a Bosun password.

- `GET /api/v1/auth/start/{provider}?invitation=<code>&return_to=<path>` makes the PKCE verifier and a `state` value, seals them for 10 minutes with the invitation code and `return_to` into the browser's `bosun_sign_in` cookie, and redirects to the provider. The control plane keeps nothing for a sign-in in progress. The callback is `{public_url}/api/v1/auth/callback/{provider}`.
- `GET /api/v1/auth/callback/{provider}` checks `state`, exchanges the code, and finds the subject: for `oidc`, the ID token's `sub`, after checking its signature against the JWKS and its `iss`, `aud`, `exp` and `nonce`; for `github`, the `id` from `GET https://api.github.com/user`. It keeps `email` for display only.
- When `(provider, subject)` is in `identities`, it signs in that user. When it is not, it needs a valid invitation (S7); without one it creates nothing and redirects to `/signin?error=invitation_required`.
- Signing in writes an `auth_tokens` row (`token_hash`, `user_id`, `created_at_secs`, `last_used_at_secs`), sets the `bosun_session` cookie and redirects to `return_to`, which must be a path on the same origin.
- `POST /api/v1/auth/signout` deletes the row and clears the cookie.
- New error codes: `unauthenticated` (401), `invitation_required` (403), `invitation_invalid` (403), `provider_not_found` (404), `sign_in_failed` (502, the message names the step that failed and never a token).
- Tests against a stub OIDC provider and a stub GitHub API: a known identity signs in; an unknown identity without an invitation is refused and no user is created; a bad `state`, a bad signature, a wrong `aud` and an expired token are each refused; `return_to` to another origin is replaced with `/`.

- [x] **S7 — Service invitations and the first user**

As the operator, I want to invite people with a code, so only people I choose can create an account.

- `invitations` holds `code_hash`, `kind` (`service`), `team_id` (null, or the imported team for S4), `created_at_secs`, `expires_at_secs` and `used_at_secs`, `used_by`.
- `bosun serve admin invite [--days N]` (default 7) writes a row and prints `{public_url}/invite/<code>`, where the code is 128 random bits in base32. It prints to stdout only and logs nothing about the code.
- `GET /api/v1/invitations/{code}` answers `{valid: bool}` so the front end can explain a used or expired link before sign-in. It needs no sign-in.
- A first sign-in with a valid code creates the `users` row, the `identities` row, the personal team and its `members` row, and marks the invitation used, in one transaction. A code is used once; a second use answers `invitation_invalid`.
- A signed-in user can open `/invite/<code>` for an already used code and is told it is used; it changes nothing.
- An invitation bound to an imported team (S4) makes its user that team's owner and admin member instead of making a personal team.
- Known limit: a page on another site can start a sign-in that carries an invitation code the page chose. Only the operator makes codes, so the worst case is that a person gets an account they did not ask for, or owns an imported team. The front end (S11) shows the invitation page with an explicit button before it starts a sign-in with a code.
- Tests: the full first sign-in creates exactly one user, identity, team and member; an expired code and a used code are refused; two sign-ins racing with one code create one user.

- [x] **S8 — Who am I**

As a user, I want the client to know who I am and which teams I belong to, so it can show my name and my team.

- `GET /api/v1/me` answers `{user: {id, email}, identities: [{provider, email}], teams: [{id, name, personal, role}]}`. Without a valid cookie it answers `unauthenticated`.
- Every authenticated request updates `auth_tokens.last_used_at_secs` at most once a minute. A token unused for 30 days is refused and deleted.
- Tests: `/me` with and without a cookie; a token past 30 days is refused.

### Phase 2 — Teams in every route

- [x] **S9 — The `Caller` extractor and routes under `/api/v1/teams/{team}/`**

As a developer, I want a handler to reach team data only after the caller is checked, so a forgotten check cannot leak a team's data.

- `Caller` in `extract.rs` reads the `bosun_session` cookie, finds the user through `Directory`, reads `{team}` from the path, checks the `members` row, and builds the `TeamStore`. It carries `user_id`, `team_id`, `role` and `store`. It answers `unauthenticated` without a valid token and `team_not_found` (404) when the caller is not a member.
- `AppState.store` is removed. Every handler that used it takes `Caller` instead. `McpOAuthContext`, `McpManager` and `AgentRegistry` take a `TeamStore` per call instead of holding one `Store`.
- Every route in `router` that reads or changes team data moves under `/api/v1/teams/{team}/`: sessions, trees, crew, events, decisions, edits, secrets, skill repos, MCP servers, nodes, push subscriptions and the reader. `/api/v1/schema.json`, `/api/v1/auth/*`, `/api/v1/me` and `/api/v1/invitations/{code}` stay outside. The node routes under `/node/v1/` change in Phase 4.
- `client_api_schema` and the committed `web/src/api/schema.json` change with the routes.
- `McpManager` keys connections by `(team_id, name)`. The MCP OAuth callback carries the team in its `state`.
- Tests: each moved route answers `unauthenticated` without a cookie and `team_not_found` for another user's team; the existing route tests pass with a signed-in caller.

- [x] **S10 — Trees belong to their creator**

As a user, I want the sessions I start to be mine, so the store knows whose they are when teams have more than one member.

- `POST /api/v1/teams/{team}/sessions` sets `created_by` to the caller. Children, decision chats, summaries and forks take `created_by` from the caller that made them.
- `reader` rows, `PUT .../reader` and `GET .../reader/since` are per user.
- `push_subscriptions` rows carry the user who added them; `push::run` sends a tree's notifications to subscriptions of users in the tree's team.
- Tests: a created session has `created_by` set; two users of one team (made directly in the test) keep separate reader times.
- Note: hiding a tree from other members of its team comes with shared teams. This sprint's teams have one member.

- [x] **S11 — Sign-in and the team in the front end**

As a user, I want to sign in from the app and see which team I am working in, so the app works for more than one person.

- `createApiClient` in `web/src/api/client.ts` takes the team id and builds team URLs as `/api/v1/teams/{team}/...`. `stream.ts` does the same for `EventSource` URLs. Requests send cookies (`credentials: 'same-origin'`).
- At start the app calls `/api/v1/me`. On `unauthenticated` it shows the sign-in screen: one button per provider from `/api/v1/auth/providers`, and the error text for `?error=invitation_required` and `?error=sign_in_failed`.
- `/invite/<code>` shows whether the code is valid (`GET /api/v1/invitations/{code}`) and the provider buttons, which start the flow with `invitation=<code>`.
- The header shows the user's email and the current team, with a menu that lists the user's teams and a Sign out item. The current team id is kept in the URL (`/t/{team}/...`) so a link opens the same team.
- The service worker never caches `/api/v1/me` or `/api/v1/auth/*`.
- Tests (Vitest): the client builds team URLs; an `unauthenticated` answer shows the sign-in screen; the invitation screen passes the code to the provider link.

### Phase 3 — Keys per team

- [x] **S12 — The master key and sealed values**

As the operator, I want keys and secrets unreadable in the database and its backups, so a copy of the data reveals nothing without the master key.

- `ControlConfig` gains `master_key`. Boot fails with a message that names the field when it is missing, is not `env:VAR`, or does not decode to 32 bytes.
- `bosun_common::seal` holds `TeamKey::derive(master: &MasterKey, team_id: &str)`, `seal(key, at: SealedAt, plaintext) -> Result<Sealed, _>` and `open(key, at: SealedAt, &Sealed) -> Result<Zeroizing<String>, SealError>`. The HKDF `info` is `bosun team key v1\0` followed by the team id. `SealedAt` names the table, column and row name a value is stored at, and is the AES-GCM associated data, so a value moved to another team, table, column or row does not open. `Sealed` is the nonce and the ciphertext with its tag, stored as one `BYTEA`. `MasterKey` and `TeamKey` print `[redacted]` in `Debug`.
- `migrations/0003_sealed_values.sql` changes `secrets.value` and the `mcp_servers` token columns to `BYTEA`. SQL cannot seal a plain value, so it clears the values stored before it: the operator enters the secrets again and sets or authorizes the MCP server tokens again.
- `TeamStore::for_team` takes the master key and holds the derived `TeamKey`. `set_secret`, `use_secrets`, `secret_value` and the `mcp_servers` token writes and reads seal and open through it, so callers keep handling plain values. The `Redactor` is built from opened values as today. A secret value that does not open is left out of the redactor, and an MCP server with a token that does not open is left out of the enabled servers; each is logged once per process.
- `bosun serve admin import` seals every secret and MCP token as it copies them.
- Tests: a value read back equals the value written; the stored column never contains the plain value; a value sealed for team A fails to open with team B's key; a changed byte fails to open.

- [x] **S13 — Store a team's model keys**

As a team administrator, I want to add, replace and remove my team's model API keys, so my team's work is billed to my team.

- `migrations/0004_provider_keys.sql` creates `provider_keys` (`team_id`, `provider`, `label`, `value BYTEA`, `created_by`, `created_at_secs`, `last_used_at_secs`), primary key `(team_id, provider)`, with the row-level security policy. `model_calls` gains `user_id` and `provider`.
- An `Admin` extractor in `extract.rs` is a `Caller` whose role is `admin`; other callers get `forbidden` (403).
- `PUT /api/v1/teams/{team}/keys/{provider}` with `{label, value}` creates or replaces the key (`Admin`). `DELETE` on the same path removes it (`Admin`). `GET /api/v1/teams/{team}/keys` lists `ProviderKeyInfo` rows: provider, label, created and last used times, and the users who made model calls with it. No route returns a value.
- New error codes: `provider_unknown` (the provider is not one any configured model uses), `provider_key_invalid` (an empty or over-long value), `provider_key_not_found`.
- Setup gains Keys: one row per provider the model catalogue uses, with its label and last use, and add, replace and remove controls. The value field is a password field.
- Tests: create, replace, list without values, delete; a member who is not `admin` is refused (made directly in the test).

- [x] **S14 — Model calls use the team's key**

As a team, I want every model call to use our own key, so no team pays for another's work and a removed key stops at once.

- `ModelConfig.api_key` is removed, and `resolve_api_key` with it. Boot fails with a message when a `[models.*]` entry still sets `api_key`, so the operator's key is never used by mistake.
- `AppState.providers` and `AgentRegistry.providers` are removed. `provider_for` in `bosun-agent/src/adapters.rs` takes the model config, the opened key and the shared `reqwest::Client`, and builds the `Anthropic` or `OpenAi` adapter for one call.
- Before each model call the agent loop reads the provider's key from its `TeamStore`. When there is none, the turn ends with an error event that says the team has no key for the provider, and the session stops waiting for the reader. The loop records `user_id` (the tree's `created_by`) and `provider` on the `model_calls` row and updates `last_used_at_secs`.
- `POST /api/v1/teams/{team}/sessions` fails with `provider_key_missing` when the chosen persona's model has no key in the team. The start box shows the error with a link to Setup, Keys.
- Tests: two teams with different stub keys each reach the stub provider with their own key; a key deleted between two turns is not used by the second turn; a session without a key is refused at creation.

### Phase 4 — Nodes per team

- [x] **S15 — Enrol a node**

As a team administrator, I want to add a machine to my team with a one-time token, so only machines I add can run my team's work.

- `migrations/0005_nodes.sql` creates the service tables `enrolment_tokens` (`token_hash`, `team_id`, `created_by`, `expires_at_secs`, `used_at_secs`) and `nodes` (`team_id`, `name`, `token_hash` unique, `enrolled_at_secs`), primary key `(team_id, name)`. They are service tables because the control plane reads them before it knows the team.
- `POST /api/v1/teams/{team}/nodes/enrolment` (`Admin`) answers `{token, expires_at_secs, command}`: a 128-bit token valid for one hour, and the command `bosun node --join <token>` to run. The token is shown once.
- `POST /node/v1/enrol` with `{token, node_name}` checks the token is unused and unexpired, refuses a name already enrolled in that team (`node_name_taken`), writes the `nodes` row with the hash of a new 256-bit node token, marks the enrolment token used, and answers `{node_token, team_id}`.
- `bosun node --join <token>` calls it with `node_name` from `node.toml`, writes the node token to `<work_dir>/node-token` with mode `0600`, and starts the node as usual. A node started without that file exits with a message that tells the operator to run `--join`.
- `DELETE /api/v1/teams/{team}/nodes/{name}` (`Admin`) deletes the row, drops the node from the registry and closes its tunnels.
- Setup, Machines gains Add machine, which shows the command with the token and its expiry, and Remove on each machine.
- New error codes: `enrolment_token_invalid`, `node_name_invalid`, `node_name_taken`, `node_not_found`.
- Tests: a full enrolment; a used, expired and unknown token are each refused; a duplicate name is refused; a removed node's file is left in place but its token no longer works.

- [x] **S16 — Every node request carries its token**

As a team, I want the control plane to know which team a node belongs to on every request, so no one can pose as my machine or take my team's work.

- `poll` and `tunnel/{node}` require `Authorization: Bearer <node token>`. The control plane hashes it, finds `(team_id, name)` in `nodes`, and answers `unauthenticated` when it finds none. `PollRequest.node_name` and the `{node}` path segment must equal the enrolled name, or the answer is `unauthenticated`.
- The node's HTTP client in `bosun-node` adds the header to every poll, tunnel and update download request. On `unauthenticated` it logs at `error` that the node was removed or its token is wrong, and exits with status 2 so a service manager does not restart it in a loop.
- `NodeConfig` validation refuses a `cp_url` whose scheme is `http` unless its host is `localhost`, `127.0.0.1` or `::1`.
- Tests: a poll and a tunnel without a token, with an unknown token, and with another node's name are each refused; a node with a valid token polls as before; a node given `unauthenticated` exits with status 2; an `http://` non-loopback `cp_url` fails validation.

- [x] **S17 — Work goes only to the team's own nodes**

As a team, I want my sessions to run only on my machines, so another team's agent never runs on my hardware and mine never runs on theirs.

- `NodeRegistry`, `CommandQueue` and `TunnelRegistry` key nodes by `(team_id, name)`. `upsert` takes the team from the authenticated poll.
- `node_for` and `least_busy` take the team id; `nodes_with_sessions` counts only that team's sessions. A session that names a node of another team fails with `node_not_found`, as for a name that does not exist.
- A tunnel for a session opens only when the session's team is the node's team. The tool dispatch in `tools.rs` looks up the tunnel by `(team_id, node)`.
- `GET /api/v1/teams/{team}/nodes` lists only the team's enrolled nodes, with liveness, version and update status, and enrolled nodes that are down.
- Tests: with nodes `alpha` in team A and `alpha` in team B, each team's sessions run on its own `alpha`; a session of team A that names team B's node is refused; `least_busy` never returns another team's node.

- [x] **S18 — Existing nodes after the upgrade**

As the operator, I want my current machines back in my team after the upgrade, so my imported sessions keep their working copies.

- After `bosun serve admin import`, the imported team's sessions keep their `node` names. The operator enrols each machine with the same `node_name`, and the sessions find their working copies again.
- `deploy/dev/README.md` and the release notes list the upgrade steps: run Postgres, set `database_url`, `public_url`, `master_key` and an identity provider, run `import`, sign in with the printed link, add the model keys in Setup, and run `bosun node --join` on each machine.
- Tests: an imported session that names `alpha` runs its next tool call on a node enrolled as `alpha` in the imported team.

### Phase 5 — Safety

- [x] **S19 — Logs hold no content**

As the operator, I want logs I can read without seeing anyone's prompts or output, so I can diagnose problems without reading team data.

- `#[instrument]` on `create_session` and `add_message` changes to `skip_all` with `team_id` and `session_id` as fields. Every handler span records `team_id` and `user_id` from `Caller`.
- `CreateSessionRequest` and the message request types get a `Debug` that prints lengths, not text.
- Tests: a test runs a session whose prompt, message and stubbed tool output contain a marker string, captures every log line with a `tracing` test subscriber, and fails if the marker appears.

- [x] **S20 — The isolation test suite**

As a developer, I want a test that calls every route as the wrong person, so a new route without a check fails the build.

- `tests/isolation.rs` builds two users with personal teams A and B, each with a model key, an enrolled node, a session, a secret, a skill repo, an MCP server, a decision and a push subscription.
- `ROUTES` lists every route in `router` with its method, a path template and a request body. For each, the test calls it as no one, and as user B on team A's ids, and checks the answer is `unauthenticated`, `team_not_found` or `session_not_found`, and that no response body contains any of team A's ids or values.
- A second test compares `ROUTES` with the routes `router` serves and fails when one is missing.
- A third test drives team B's node with team A's session ids on `poll` and `tunnel/{node}` and checks it receives none of team A's work.
- A fourth test runs a turn in each team against a stub provider and checks each request carried its own team's key.
- Note: the check for a teammate without a share comes with shared sessions.

- [x] **S21 — Config, docs and the decisions on record**

As a developer, I want the change documented where it belongs, so the next sprints build on it.

- `docs/developer/config.md` documents `database_url`, `database_owner_url`, `public_url`, `master_key`, `[[identity_providers]]`, the removal of `api_key` from models, `bosun serve admin invite` and `admin import`, `bosun node --join`, the `node-token` file, the `cp_url` TLS rule and exit status 2, and its upgrade steps say to install the new release on every machine and check each `cp_url` before enrolling. `deploy/dev/serve.toml`, `deploy/dev/node.toml`, `cmd/bosun/settings/serve.toml` and `cmd/bosun/settings/node.toml` match.
- `docs/adrs/` gains:
    - `2026-12-06-shared-postgres-with-row-level-security.md`: one database, `team_id` in every key, the two layers, the per-team write lock, the owner and `bosun_app` roles, the options considered, and transcripts in two tiers as a later step.
    - `2026-12-06-identity-providers-and-invitations.md`: no passwords, the sealed sign-in cookie, the session cookie, first sign-in only with a code, personal teams, operator-only service invitations, the import claim and the known limits.
    - `2026-12-06-team-model-keys-sealed-at-rest.md`: keys per team, read before each call, sealed with a key derived per team, and what sealing does not protect against.
    - `2026-12-06-node-enrolment.md`: enrolment tokens, node tokens, the registry keyed by team, TLS required, exit status 2, and node updates from Setup only.
- `2026-08-30-sqlite-session-store.md`, `2026-11-12-client-api.md`, `2026-08-21-nodes-dial-out-only.md`, `2026-12-04-secrets-by-name.md`, `2026-10-08-push-notifications-from-the-control-plane.md` and `2026-09-03-one-tunnel-per-node.md` gain a dated note that points to the new ADRs.
- `CLAUDE.md`'s current-state paragraph moves to this sprint, and `README.md`'s run steps cover Postgres, the master key, an identity provider, an invitation and `--join`.

## Out of scope

- **Shared teams**: creating a team, team invitations, removing a member, private trees and shares.
- **Sealing transcripts at rest.** Keys, secrets and MCP tokens are sealed this sprint; `messages`, `events`, `tool_calls` and `tree_files` are sealed in a later sprint.
- **Rotating the master key.**
- **Spend per key.** `model_calls` records who used which provider's key, but Setup shows only who and when.
- **Bearer tokens** for front ends on another origin. `cors_origins` keeps working only for routes that need no sign-in until bearer tokens exist.
- **Email and password sign-in.**
- **Linking a second identity to an account** in Settings.
- **Metrics, team leases and more than one control plane instance.**
- **The cold transcript tier in object storage.**
