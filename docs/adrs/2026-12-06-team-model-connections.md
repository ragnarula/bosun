# ADR: Teams choose where each model slot's calls go, through their own connections

**Date:** 2026-12-06
**Author:** Raghav

## Context

The agent loop runs on the control plane and calls the model providers' APIs (`2026-08-30-agent-loop-on-control-plane.md`). Before this decision, each `[models.*]` entry in `serve.toml` named a provider, a model name, an optional base URL and prices, and each team brought its own key for each provider (`2026-12-06-team-model-keys-sealed-at-rest.md`). So every team's calls for one entry went to the endpoint the operator chose, and a team could not use a model the operator did not serve.

Personas are operator config. A persona names a model entry, and sessions record that name; `model_calls.model` records the provider's model name. One control plane serves several teams, and a team's admin is not trusted by the operator or by other teams.

## Decision Drivers

- A team can send its calls to an endpoint and model it chooses, with its own key, without a change to `serve.toml`.
- Personas and sessions keep naming models as they do now.
- A team that sets up nothing works as before.
- No team can make the control plane send requests into the control plane's own network.
- A stored key goes only to an endpoint that someone who knew the key chose.
- A recorded cost is never a guess.

## Options Considered

### What a persona's model names

**1. A slot: the key of a `[models.*]` entry, which the operator defines. The entry's provider, name, base URL and prices become the slot's default, and a team may map the slot to its own connection. (chosen)**

Personas and sessions keep the names they have, and `model_calls.model` records the slot. The operator decides which slots exist; each team decides where each one goes.

**2. Slots a team creates. (rejected)**

Personas are operator config, so a team's slot would have no persona to use it. It would need team personas, which is a larger change.

**3. A persona names a connection directly. (rejected)**

A persona belongs to the operator and a connection to a team, so one persona could not serve two teams.

### Where a team's endpoints are kept

**1. Two tables: `model_connections` (an endpoint with its sealed key) and `team_models` (a slot mapped to a connection and a model name). (chosen)**

One connection serves several slots with one key, and a slot can move to another connection without entering the key again.

**2. One row per slot with its own URL and key. (rejected)**

A team with one gateway for five slots would enter the same key five times and change it five times.

### What happens to `provider_keys`

**1. Keep it, for the operator's defaults. (chosen)**

A team that maps nothing keeps working with no change. The default's URL is in `serve.toml`, not in the store.

**2. Convert each key into a connection. (rejected)**

A connection needs a base URL, and the operator's URL is in `serve.toml`, which can change. A converted connection would hold a copy that goes stale, or an empty URL that means the public API and not the operator's endpoint. A key a team gave for an endpoint the operator chose is also a different thing from a key the team gave for an endpoint it chose itself.

### The cost of a call through a team model without prices

**1. Record `cost` as NULL, and show it as unknown. (chosen)**

**2. Use the slot's default prices. (rejected)**

The team's endpoint may be another model at another price, so the number would look exact and be wrong.

**3. Record 0. (rejected)**

Summed costs would look complete and be too low.

### How a team's base URL is checked

**1. Check the form when the connection is saved, resolve the host then, and check every address again at each connection through a resolver on a separate HTTP client for team calls, which follows no redirects and uses no proxy. (chosen)**

A name that resolves to a public address when it is saved and to a private one later is refused at the call. A redirect cannot lead to a private address, and a proxy cannot resolve the name where the resolver does not see it.

**2. Check only when the connection is saved. (rejected)**

A team controls its own DNS records, so it can change the address after the check.

**3. No check, and trust team admins. (rejected)**

Any team admin could make the control plane send requests to its own network or to a cloud metadata address, such as `169.254.169.254`, and read the answers in the thread.

**4. An allow-list of hosts in `serve.toml`. (rejected)**

The operator would have to know every endpoint each team wants, which is the change to `serve.toml` this decision removes.

## Decision

### Slots and defaults

- `ControlConfig.models` holds `ModelSlot { description, default: Option<ModelDefault>, max_output_tokens, thinking_budget_tokens }`. `ModelDefault` holds `provider`, `name`, `base_url` and the two prices. `provider` and `name` are set together or not at all; boot fails on one without the other and on a provider other than `anthropic` or `openai`. An entry with neither has no default. A persona may name such a slot.
- The operator's `base_url` is not checked, and calls to the defaults use the control plane's shared HTTP client.

### Connections and team models

- `migrations/0006_team_models.sql` adds `model_connections (team_id, name, kind, base_url, label, key, created_by, created_at_secs, updated_at_secs, last_used_at_secs)` and `team_models (team_id, slot, connection, model_name, price_input_per_mtok, price_output_per_mtok, max_output_tokens, thinking_budget_tokens, updated_by, updated_at_secs)`, both with the `team_isolation` policy and the `team_id_not_empty` check. The foreign key from `team_models` to `model_connections` is `ON DELETE RESTRICT`, and the route answers `connection_in_use` with the slots.
- A connection's key is sealed with the team key at `model_connections.key` and the connection's name (`bosun_common::seal`). No route returns it.
- A new connection needs a key, and so does a change of kind or base URL (`connection_key_missing`). A change of label alone keeps the stored key.
- The routes are `GET`, `PUT .../{name}` and `DELETE .../{name}` under `/api/v1/teams/{team}/connections`, and `GET`, `PUT .../{slot}` and `DELETE .../{slot}` under `/api/v1/teams/{team}/models`. Every member reads; writes need the `Admin` extractor. `GET /api/v1/personas` moves to `GET /api/v1/teams/{team}/personas`, because each persona's answer carries its slot's `state` for the team: `team_model`, `default`, `default_without_key` or `not_set_up`.

### Resolution

- `Models::connect(store, slot)` in `crates/bosun-agent/src/adapters.rs` runs before every model call. The slot's team model, when the team has one, gives the connection, its key and base URL, and the model name. Otherwise the slot's default gives the kind, name and URL, and the team's key in `provider_keys` gives the key. Otherwise the slot is not set up.
- `Models::check_ready` refuses session creation, forks, decision chats and persona switches with `provider_key_missing` or `model_not_set_up`, and the `spawn` tool refuses a child whose slot is not ready. A turn that cannot call its model records an error event with `provider_key_missing`, `model_not_set_up` or `model_url_refused`.
- A team model's budget left empty comes from the slot's entry, and then from the built-in default.
- `model_calls.model` holds the slot. `model_calls.model_name` holds the name sent to the endpoint, and `model_calls.connection` the team connection, or NULL for the default. Rows from before this decision hold the provider's model name in `model` and NULL in the new columns.
- A call through a team model without both prices records `cost` as NULL. The session's model-call summary counts such calls in `unknown_cost_calls`. A call through the default uses the default's prices.

### The base URL check

- `crates/bosun-agent/src/model_url.rs` holds `check_form`, `check_resolves_public`, `PublicOnlyResolver` and `TeamHttp`. A team's base URL must be `https://` and have no user name, password, query or fragment. Every address of its host must be public: loopback, private, link-local, unique local, shared address space, unspecified, multicast, reserved and documentation ranges are refused, and so are IPv6 forms that carry such an IPv4 address.
- The route checks the form and resolves the host once, within 5 seconds, when a connection is saved. Before every call, `TeamHttp::check` checks the stored URL again, and the team client's `PublicOnlyResolver` checks each address the name resolves to. The team client follows no redirects and uses no proxy.
- `allow_private_model_urls` in `serve.toml`, `false` by default, allows `http://` and refused addresses. With it, team calls use the shared HTTP client. User names, passwords, queries and fragments are always refused.
- Logs on the team path name the connection, the slot and at most the host. A reqwest error on that path is logged as the host and the kind of failure, because its text holds the URL.

## Consequences

- A team can use any model at an endpoint that speaks the Anthropic or OpenAI API, with its own key, without the operator.
- A team that maps nothing sees no change, and an existing `serve.toml` keeps working.
- A change in Setup applies at the next call. Each call reads the team model and the connection from the store.
- `model_calls.model` means two things: the provider's model name in rows from before this decision, and the slot after it. A report across the upgrade has to tell them apart by `model_name`, which is NULL in the older rows.
- Costs of calls through team models without prices are unknown, so a session's total cost can be incomplete. The front end says so rather than showing a lower number.
- The base URL check refuses self-hosted endpoints on private networks unless the operator sets `allow_private_model_urls`, and that setting applies to every team on the control plane.
- A team's endpoint receives the team's prompts and tool output. That is the team's choice, as it is for its key.
- A connection cannot be removed while a team model uses it; the team first moves or removes those team models.
- `GET /api/v1/personas` is gone. A client of an earlier release that reads it gets `not_found`.

## Revisit When

- Teams need personas of their own: slots a team creates become useful.
- An endpoint speaks an API other than Anthropic's or OpenAI's.
- One self-hosted team on a shared control plane needs private URLs while other teams must not have them: make the setting per team.
- Teams need spend limits: unknown costs would then need a price or a limit in tokens.
- The operator's default URLs move from `serve.toml` into the store: `provider_keys` could then become connections.

## Notes

- 2026-12-06: Operator defaults and team provider keys are removed. Every team sets up each slot through one of its own connections, because every team should do its own setup: a default sent each team's calls to an endpoint the operator chose, and kept a second kind of key and a second path through resolution. A `[models.*]` entry holds only `description`, `max_output_tokens` and `thinking_budget_tokens`, and boot fails on any other field. `ModelDefault` is gone. `0006_team_models.sql` drops `provider_keys`. Before every call the slot resolves to the team's mapping, else it is `model_not_set_up`. `SlotState` is `team_model` or `not_set_up`, and `DELETE .../models/{slot}` removes the mapping. The `/api/v1/teams/{team}/keys` routes and the codes `provider_unknown`, `provider_key_invalid`, `provider_key_not_found` and `provider_key_missing` are gone. With `allow_private_model_urls`, team calls use a plain client that `TeamHttp` owns. A call with no prices has an unknown cost, as before. The cost of this change: the upgrade deletes every team's stored provider keys, and every team must set up every slot, with a connection and a team model, before sessions on that slot run again. The Revisit When item about `provider_keys` becoming connections is closed: there are no operator defaults and no `provider_keys`.
