# Sprint 019 — Team model connections

> **2026-12-06:** After this sprint, operator defaults and team provider keys were removed, because every team should do its own setup. A `[models.*]` entry holds only `description`, `max_output_tokens` and `thinking_budget_tokens`, `0006_team_models.sql` drops `provider_keys`, and every team sets up each slot through one of its own connections. A slot without a team model is `model_not_set_up`. See the note in `docs/adrs/2026-12-06-team-model-connections.md`.

A team chooses where its model calls go. Personas keep naming a model, such as `flash`, but that name becomes a slot: the operator defines the slots in `serve.toml` and may give each one a default endpoint and model name, and each team may map a slot to one of its own connections and a model name at that endpoint. A connection is a provider kind, a base URL and a sealed key. A team that maps nothing works as it does after sprint 018, with its key for the provider and the operator's default.

Status: **complete**.

## Confirmed decisions

- **A model is a slot.** The keys of `[models.*]` in `serve.toml`, such as `flash`, are the names personas and sessions use. They do not change. `model_calls.model` now holds the slot, where it held the provider's model name. The operator defines the slots; a team cannot create one, because personas are operator config.
- **The operator's entry is the slot's default.** `provider`, `name`, `base_url`, the prices and the budgets in a `[models.*]` entry become the slot's default. `provider` and `name` are optional together: an entry with neither has no default, and only a team mapping makes it usable. An entry gains an optional `description` the front end shows.
- **A connection belongs to a team.** It has a name unique in the team, a kind (`anthropic` or `openai`), a base URL, a label and a key sealed under the team key with the AAD `model_connections.key\0<name>`. No route returns the key. The base URL may be empty, which means the kind's public API. A change of kind or base URL needs the key again, so a stored key never goes to an endpoint chosen by someone who did not know it.
- **A team model maps a slot.** It names the slot, one of the team's connections and the model name sent to that endpoint, with optional prices per million tokens and optional output and thinking budgets. Budgets left empty come from the slot's default, and then from the built-in default.
- **Resolution, before every model call.** The slot's team model, when the team has one, gives the connection, its key and URL, and the model name. Otherwise the slot's default gives the kind, name and URL, and the team's key for that kind in `provider_keys` gives the key. Otherwise the slot is not set up.
- **`provider_keys` stays.** It holds the team's keys for the operator's defaults. Converting each key into a connection would need the operator's URL, which is in `serve.toml` and not in the store, and a key sent to a URL the team did not choose should stay a separate thing. This replaces the earlier recommendation to convert them.
- **Unknown cost, not a guess.** A call through a team model without prices records `cost` as NULL, and the front end shows the cost as unknown. A call through the default uses the default's prices, as now. The start-time fallback prices in `LoopDeps` are removed.
- **Base URLs are checked.** A team's base URL must be `https://`, must have no user name, password, query or fragment, and every address its host resolves to must be public. Refused: loopback, private (RFC 1918), link-local (including `169.254.169.254`), unique local (`fc00::/7`), shared address space (`100.64.0.0/10`), unspecified, multicast and documentation ranges, and IPv4-mapped forms of each. The check runs when the connection is saved and again at every connection, through a resolver on the team connections' HTTP client, so a name that later resolves to a private address is refused. That client follows no redirects.
- **Self-hosted installations can allow private URLs.** `serve.toml` gains `allow_private_model_urls`, default `false`. When `true`, `http://` and private and loopback addresses are allowed. User names, passwords, queries and fragments are always refused.
- **A connection in use cannot be removed.** The foreign key from team models to connections is `ON DELETE RESTRICT`, and the route answers `connection_in_use` with the slots that use it.
- **Only admins change connections and team models**, as with keys. Every member can read them, without keys.

## CLI surface

No command changes. `serve.toml` gains `allow_private_model_urls`, and each `[models.*]` entry gains `description` and may leave out `provider` and `name` together.

## User stories in implementation order

### Phase 1 — Store and config

- [x] **S1 — Slots in `serve.toml`**

As an operator, I want to define model slots with or without a default, so a team can map a slot I do not serve myself.

- `ModelConfig` splits into `ModelSlot { description, default: Option<ModelDefault>, max_output_tokens, thinking_budget_tokens }` and `ModelDefault { provider, name, base_url, price_input_per_mtok, price_output_per_mtok }`. `ServeConfig.models` keeps its keys.
- An entry with `provider` and no `name`, or `name` and no `provider`, fails boot and names the entry. A `provider` outside `SUPPORTED_PROVIDERS` fails boot.
- `allow_private_model_urls` joins `ServeConfig`, default `false`.
- Every reader of `ModelConfig` moves to the new types: `Models`, `provider_for`, the `personas` route and the agent loop's prices.
- Tests: an entry with both, with neither, and with one of the two; the description is read; a persona naming a slot with no default still loads.

- [x] **S2 — Connections and team models in the store**

As a developer, I want a team's connections and slot mappings in Postgres, so the API and the agent loop share one source.

- `migrations/0006_team_models.sql` creates `model_connections (team_id, name, kind, base_url, label, key BYTEA, created_by, created_at_secs, updated_at_secs, last_used_at_secs, PRIMARY KEY (team_id, name))` and `team_models (team_id, slot, connection, model_name, price_input_per_mtok, price_output_per_mtok, max_output_tokens, thinking_budget_tokens, updated_by, updated_at_secs, PRIMARY KEY (team_id, slot), FOREIGN KEY (team_id, connection) REFERENCES model_connections ON DELETE RESTRICT)`. Both get row-level security, the `team_isolation` policy and the `team_id_not_empty` check, as in `0004_provider_keys.sql`.
- `model_calls` gains `model_name TEXT`, the name sent to the endpoint. Rows from before have none.
- `TeamStore` methods: list connections without keys, set a connection (insert, or update with or without a new key), delete a connection, read one connection with its key, list team models, set a team model, delete a team model, and mark a connection used. The key is sealed and opened with `seal.rs`, as for `provider_keys`.
- Tests: a list never returns a key; an update without a key keeps the old key; deleting a connection a team model uses fails and changes nothing; team B reads none of team A's rows.

- [x] **S3 — The base URL check**

As an operator, I want a team's base URL refused when it reaches a private address, so no team can make the control plane send requests into its network.

- A `model_url` module in `bosun-agent` has `check_form(url, allow_private)` for the scheme and the parts, and `PublicOnlyResolver`, a `reqwest` DNS resolver that refuses a name with any address in the refused ranges.
- The control plane builds one HTTP client for team connections with that resolver and no redirects. The operator defaults keep the existing client, because the operator chose their URLs. With `allow_private_model_urls = true`, team connections use the existing client too.
- A literal IP in the URL goes through the same range check.
- Tests: each refused range in IPv4 and IPv6, an IPv4-mapped IPv6 address, a public address, `http://`, a URL with a user name, a query or a fragment, a name that resolves to both a public and a private address, a redirect that is not followed, and `allow_private_model_urls` allowing `http://127.0.0.1`.

### Phase 2 — The API

- [x] **S4 — Connection routes**

As a team admin, I want to add, change and remove connections, so the team's calls can go to the endpoints it chooses.

- `GET /api/v1/teams/{team}/connections` answers `[{name, kind, base_url, label, has_key, last_used_at_secs, used_by: [slot]}]`, for any member.
- `PUT .../connections/{name}` takes `{kind, base_url, label, key?}`, for admins. A new connection needs a key. The name follows the node-name rule. The base URL passes `check_form`, and its host is resolved once through `PublicOnlyResolver`; a refused URL answers `model_url_refused` with the reason.
- `DELETE .../connections/{name}`, for admins, answers `connection_in_use` with the slots when a team model uses it.
- The schema in `/api/v1/schema.json` and `web/src/api/schema.json` gains the routes.
- Tests: create, list without the key, update without a key, a refused URL for each reason, delete, delete while in use, a member who is not an admin refused on writes.

- [x] **S5 — Team model routes**

As a team admin, I want to map each slot to a connection and a model name, so personas run on the models the team chose.

- `GET /api/v1/teams/{team}/models` answers each slot: `{slot, description, default: {provider, name, base_url} | null, team_model: {connection, model_name, prices, budgets} | null, state}`, where `state` is `team_model`, `default`, `default_without_key` or `not_set_up`.
- `PUT .../models/{slot}` takes `{connection, model_name, price_input_per_mtok?, price_output_per_mtok?, max_output_tokens?, thinking_budget_tokens?}`, for admins. An unknown slot answers `model_not_found`; an unknown connection answers `connection_not_found`.
- `DELETE .../models/{slot}`, for admins, goes back to the default.
- The `personas` route's answer gains the slot's `state`, so the agent list can show a persona that cannot run.
- Tests: each `state`; a mapping, a change and a removal; an unknown slot and connection; a member who is not an admin refused on writes.

### Phase 3 — Model calls

- [x] **S6 — Resolve the slot before each call**

As a team member, I want each model call to use the team's mapping when there is one, so a change in Setup takes effect on the next call.

- `Models` holds the slots, both HTTP clients and `allow_private_model_urls`. `Models::connect(store, slot)` follows the resolution rule and returns the provider with the prices, which are `Option`. `provider_for` takes the kind, name, URL, key and budgets instead of a `ModelConfig`.
- `check_key` becomes `check_ready(store, slot)`. It fails with `NoKey { provider }` on the default path, which keeps `provider_key_missing`, and with `NotSetUp { slot }` when the slot has neither, which answers `model_not_set_up`. Session creation, forks, decision chats, persona switches and `spawn` call it where they call `check_key` now.
- The agent loop records `model_name` on `model_calls` and records `cost` as NULL when the prices are unknown. The thread message for a missing key names the slot and links to Setup, Models when the slot is `not_set_up`.
- Using a connection updates its `last_used_at_secs`, at most once a minute.
- Tests: a slot with a team model goes to its connection's URL with its key and model name; removing the team model sends the next call to the default; a removed key is not used by the next call; a slot with no default and no mapping refuses session creation with `model_not_set_up`; a call without prices records a NULL cost; a team connection whose name now resolves to a private address fails the call with a clear error.

### Phase 4 — The front end

- [x] **S7 — Setup, Models and Connections**

As a team admin, I want to see each slot and choose where it goes, so I can set up models without editing config.

- Setup's Keys section becomes Models: one row per slot with its description, where it goes now (the default and its host, or the team model's connection and model name) and its state. A slot that cannot run says why, with the action that fixes it.
- A row's Change opens a form: use the default, or choose a connection, enter the model name and, optionally, prices and budgets. Without prices the form says the cost will show as unknown.
- A Connections section lists the team's connections with kind, host, label and last use, with Add, Change and Remove. The key field is write-only; Change leaves it empty to keep the key. A refused URL shows the reason from the answer.
- The keys for the operator's defaults stay, as one list "Keys for the defaults" in the Models section, with one row per provider, because several slots share one key. A slot that cannot run for want of a key opens that provider's row.
- Model names, base URLs, keys, prices and budgets are typed, as in the other Setup forms: no list offers them.
- Members who are not admins see both sections without the controls.
- A cost that is unknown shows as "unknown" wherever cost is shown.
- Tests: component tests for each slot state, the form with and without prices, a refused URL, and a connection in use; one Playwright test that adds a connection, maps a slot and sees the row change.

### Phase 5 — Checks and records

- [x] **S8 — Isolation and logs**

As an operator, I want the new routes covered by the isolation suite and their keys kept out of logs, so the sprint keeps the guarantees of sprint 018.

- `tests/isolation.rs` calls each new route as a member of another team and as a member who is not an admin.
- Spans on the new routes and on `Models::connect` record ids and the slot only. No key, base URL path or model output is logged; the host may be logged.
- Tests: the isolation suite passes with the new routes listed by `client_routes()`.

- [x] **S9 — Config, docs and the decision on record**

As a developer, I want the feature documented, so operators and teams can use it.

- `docs/developer/config.md` describes slots, defaults, `description`, `allow_private_model_urls`, connections, team models and the resolution rule.
- `docs/adrs/2026-12-06-team-model-connections.md` records the decisions: slots defined by the operator, team connections and team models, `provider_keys` kept for the defaults, unknown cost, and the base URL check with its setting. The ADR for team model keys gains a dated note.
- `deploy/dev/serve.toml` gains a slot with no default, as an example.
- `CLAUDE.md`'s current-state paragraph and the README describe team model connections.

## Out of scope

- **Slots a team creates.** Personas stay operator config, so a team's slot would have no persona to use it.
- **Team personas.**
- **A check button** that sends a test request through a connection.
- **Listing an endpoint's models** to pick a model name.
- **Providers other than `anthropic` and `openai`.**
- **Spend limits and budgets per team.**
- **Converting `provider_keys` into connections.**
