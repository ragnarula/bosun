# Configuration

Each role reads one TOML file passed with `--config`:

| Role | Command | Fields |
|---|---|---|
| Control plane | `bosun serve --config serve.toml` | `ControlConfig` |
| Node | `bosun node --config node.toml` | `NodeConfig` |
| `bosun update` | `--cp-url`, then `BOSUN_CP_URL`, then `cp_url` in the stored file, then a default | `CliConfig` |

Every field but the control plane's `database_url` and `master_key` has a default, so a config file can be sparse. Deserialization fills missing fields from the struct's `Default` implementation. See `crates/bosun-common/src/config.rs` for the current fields and defaults.

## Control plane

| Field | Default | Meaning |
|---|---|---|
| `listen_addr` | `127.0.0.1:8090` | Address the control-plane HTTP server listens on |
| `node_timeout_secs` | `30` | Polls older than this mark a node down |
| `tls_cert` | none | PEM certificate chain. When set with `tls_key`, the control plane serves HTTPS |
| `tls_key` | none | PEM private key. When set with `tls_cert`, the control plane serves HTTPS |
| `data_dir` | `data` | Directory for persona prompt files |
| `database_url` | none, required | The Postgres database the control plane connects to as the `bosun_app` role: a literal URL, or `env:VAR` read from the environment at boot. Boot fails when it is empty, and when its role is a superuser or has `BYPASSRLS`, because row-level security does not apply to such a role |
| `database_owner_url` | none | A URL for the role that owns the tables, in the same forms. When set, boot applies the migrations with one connection as that role and then closes it. When not set, boot fails unless the database already has every migration, and the message names this field |
| `public_url` | none | The URL people open the control plane at, such as `https://bosun.example.com`. Links the control plane prints start with it. `bosun serve admin import` and `bosun serve admin invite` fail before they write anything when it is not set, and boot fails when it is not set while `identity_providers` lists a provider. Its host must not share a parent domain with hosts you do not trust: such a host could set a cookie for the parent domain that the sign-in reads |
| `master_key` | none, required | `env:VAR`: the environment variable that holds the master key, 32 random bytes in base64. Make one with `openssl rand -base64 32`. Each team's key is HKDF-SHA256 of the master key with the team id, and secret values and MCP server tokens are sealed with AES-256-GCM under it before they are stored. Boot and `bosun serve admin import` fail, and the message names this field, when it is not set, is not `env:VAR`, names a variable that is not set, or does not decode to exactly 32 bytes. Keep it apart from the database and its backups. A lost or changed key leaves every sealed value unreadable: each must be entered again |
| `nudge` | `true` | Whether the agent loop appends its `[harness nudge]` message when a turn ends with prose and no tool call. `false` takes the pre-nudge path for every session on the control plane: no message is appended and no announcement is checked, so a prose-ending wake ends there, with a root waiting for the operator and a child reporting to its parent and stopping |
| `github_token` | none | Optional GitHub token, a literal or `env:VAR` read from the environment at boot. Sent as the `Authorization` header when the control plane fetches or updates skill repositories; private repos need it, public repos do not. Never stored or exposed; see skill repositories below. The Edits view does not use it: push and pull requests use the `GITHUB_TOKEN` secret |
| `oauth_redirect_uri` | none | The control-plane URL the MCP OAuth callback is served at. No default. A path the control plane already serves fails boot with a clear error, and an unset value fails an OAuth flow with a clear error; see MCP servers below |
| `cors_origins` | `[]` | Origins other than the control plane's own that may call `/api/v1`, written exactly as a browser sends `Origin`: scheme, host and optional port, with no path and no trailing slash, such as `http://localhost:1420` or `tauri://localhost`. Each listed origin may use `GET`, `POST`, `PUT`, `PATCH` and `DELETE` and send `content-type` and `last-event-id`, and the streams and error answers carry the allow headers too. Empty adds no CORS headers, so only the same origin can call the API. The CORS layer allows no credentials, so from another origin only the routes that need no sign-in work. `/node/v1` never answers another origin. An entry in any other form fails boot |
| `parked_after_days` | `3` | Days a tree that needs nothing from the reader and does nothing stays in Work's "To review" group. A tree whose newest activity is this old or older is in the "Parked" group |
| `models` | none | The model slots, as `[models.<slot>]` entries (see `ModelSlot` below). Sessions never name one directly; a persona's `model` does |
| `allow_private_model_urls` | `false` | Whether a team's connection may use `http://` and private, loopback and other refused addresses. See model slots below |
| `personas` | none | Named personas (see `PersonaConfig` below) |
| `default_persona` | none | Persona sessions use when the request does not name one |
| `identity_providers` | `[]` | The identity providers people sign in with, as `[[identity_providers]]` entries. See identity providers below |

### Identity providers

Each `[[identity_providers]]` entry is one provider people sign in with:

| Field | Default | Meaning |
|---|---|---|
| `id` | required | Names the provider in sign-in paths. Lowercase letters, digits and `-` only, and unique in the file |
| `kind` | required | `oidc` for an OpenID Connect provider, or `github` |
| `name` | the `id` | The name the sign-in page shows |
| `issuer` | none | The OpenID issuer URL. Required for `oidc`. It must equal the `issuer` value in the provider's discovery document exactly, including any trailing `/`. A `github` entry must not set it |
| `client_id` | required | The client id registered with the provider |
| `client_secret` | required | The client secret: a literal, or `env:VAR` read from the environment at boot |
| `scopes` | `openid email profile` for `oidc`, `read:user user:email` for `github` | The OAuth scopes, separated by spaces |

```toml
public_url = "https://bosun.example.com"

[[identity_providers]]
id = "corp"
kind = "oidc"
name = "Corp sign-in"
issuer = "https://id.example.com"
client_id = "bosun"
client_secret = "env:BOSUN_OIDC_CLIENT_SECRET"
```

Boot fails, and the message names the field, when a provider is listed and
`public_url` is not set, when two entries share an `id`, when an `id` has
another character, when an `oidc` entry has no `issuer` or a `github` entry
has one, or when a `client_secret` names an environment variable that is not
set or is empty.

For an `oidc` entry, boot reads `<issuer>/.well-known/openid-configuration`
and keeps its `authorization_endpoint`, `token_endpoint` and `jwks_uri`. The
document's `issuer` must equal the configured `issuer` exactly. When the
request fails, takes longer than 10 seconds, or the document does not match,
boot logs an error that names the provider and goes on without it. That
provider is out of service until the next boot. A `github` entry uses
GitHub's fixed OAuth and API endpoints.

`GET /api/v1/auth/providers` lists the providers in service as
`[{id, kind, name}]`. It needs no sign-in.

Register `{public_url}/api/v1/auth/callback/{id}` as the redirect URI with
each provider. The control plane sends the client secret in the body of the
token request.
A sign-in in progress is kept in the browser, in a cookie sealed with a key
the control plane makes at boot and keeps only in memory. A restart ends the
sign-ins in progress; those people start again.

### Inviting a person

A person who has no account needs an invitation to sign in the first time.
`bosun serve --config serve.toml admin invite [--days N]` writes an invitation
and prints `{public_url}/invite/<code>` to stdout. The code is valid for `N`
days, 7 by default and at most 365, and the database keeps only its SHA-256
hash. The command reads `database_url` and `database_owner_url` as boot does.
Send the link to one person: their first sign-in with it creates their account
and a personal team they administer, and uses the code. A person who already
has an account signs in without a code.

### Importing a single-user store

`bosun serve --config serve.toml admin import <store.db>` copies a store from a
release that kept its data in SQLite into a new team named `Imported`, in one
transaction, and prints `{public_url}/invite/<code>`. The person who signs in
with that link owns the team. The code is valid for 7 days. The import reads
`database_url`, `database_owner_url` and `master_key` as boot does, and seals
each secret value and MCP server token with the new team's key as it copies
them. It refuses a file that has
no `sessions` table, a file with the same path and size as one already
imported, and a file whose `-wal` file holds changes: stop the old control
plane cleanly first.

Run the import before the first boot of the new release. The first boot
stores a new push key when the database has none, and browsers subscribed with
the old store's key. When the database already has a different key, the import
keeps that key and prints that the imported push subscriptions will not work:
each browser must turn push notifications on again.

### API tokens

A program, such as a script or a CI job, calls a team's routes with an API
token instead of the sign-in cookie:

```bash
curl -H "Authorization: Bearer bosun_..." \
  https://bosun.example.com/api/v1/teams/<team>/templates
```

A person makes a token in Setup, API tokens, or with
`POST /api/v1/teams/{team}/api-tokens` and `{"name": "CI", "days": 90}`. The
answer holds the token once; the store keeps only its SHA-256 hash. A token:

- works only on the routes below `/api/v1/teams/{team}/` of the team it was
  made in. Another team answers `team_not_found`, and the routes outside a
  team, such as `/api/v1/me`, still need the cookie.
- acts as the user who made it, with the role that user has in the team at
  each request. When the user leaves the team, the token stops working.
- is valid for 1 to 365 days, 90 when the request names no number. An expired
  token is refused, and stays in the list until someone deletes it.
- cannot make, list or delete tokens: `GET`, `POST` and
  `DELETE .../api-tokens` answer `browser_required` (403) to a token. So a
  token that leaks cannot make another token.

A member sees and deletes their own tokens. An admin sees and deletes every
token of the team. Each user can have at most 20 tokens in a team
(`too_many_api_tokens`). The list shows when each token was last used, to the
minute. An unknown, deleted or expired token answers `unauthenticated` (401).

The CORS layer does not allow the `Authorization` header, so a page on
another origin cannot send a token. Programs that are not browsers are not
limited by CORS.

### Model slots

A `[models.<slot>]` entry is a slot, `ModelSlot` in the code. Personas,
sessions and `model_calls.model` name the slot, such as `flash`. Only the
operator defines slots. A slot has no endpoint and no key: each team maps
each slot to one of its own connections, and a slot runs only for a team that
maps it.

| Field | Meaning |
|---|---|
| `description` | What the slot is for. Setup, Models shows it. Defaults to empty |
| `max_output_tokens` | Output budget per completion, counting reasoning. Defaults to 32768 on an `anthropic` connection and 65536 on an `openai` one |
| `thinking_budget_tokens` | Anthropic thinking budget, kept below the output budget |

Boot fails, and the message names the field, when an entry sets any other
field, such as `provider`, `name`, `base_url` or `api_key`.

```toml
[models.main]
description = "For most work"

[models.code]
description = "For code, with room to think"
max_output_tokens = 32768
```

### Team connections and team models

Each team sets up its slots in Setup, Connections and Setup, Models, through
these routes:

- A connection belongs to the team: a name, a kind (`anthropic` or
  `openai`), a base URL, a label and a key. The name follows the node-name
  rule. An empty base URL means the kind's public API. The key is sealed with
  the team's key (see `master_key` above), and no route returns it.
  `GET /api/v1/teams/{team}/connections` lists the connections and the slots
  that use each; `PUT` and `DELETE` on `.../connections/{name}` change them.
- A new connection needs a key. A change of kind or base URL needs the key
  again, so a stored key never goes to an endpoint chosen by someone who did
  not enter it. A change of label alone keeps the stored key.
- A team model maps one slot to one of the team's connections and the model
  name sent to that endpoint, with optional prices per million tokens,
  optional output and thinking budgets, and an optional reasoning effort. A
  budget left empty comes from the slot's entry, and then from the built-in
  default. The reasoning effort (`none`, `low`, `high` or `max`) goes as
  `reasoning_effort` with each call on an `openai` connection; left empty, no
  effort is sent and the provider's default applies. A provider refuses an
  effort its model does not take.
  `GET /api/v1/teams/{team}/models` lists every slot with its team model
  and its `state`: `team_model` or `not_set_up`. `PUT` on
  `.../models/{slot}` maps a slot, and `DELETE` removes the mapping.
  `GET /api/v1/teams/{team}/personas` gives each persona its slot's `state`.
- Every member reads connections and team models, without keys. Only a team
  admin changes them.

Before every model call, the control plane resolves the slot for the team:

1. When the team has a team model for the slot, the call goes to its
   connection's base URL with the connection's key and the team model's
   model name.
2. Otherwise the slot is not set up for the team: `model_not_set_up`.

So a change in Setup applies from the next call. A call through a team model
that lacks either price records its cost as unknown: `cost` is null, the
summary of `GET .../sessions/{id}/model-calls` counts such calls in
`unknown_cost_calls`, and the front end shows the cost as unknown.

A session compacts its thread when the last call's input reaches the
context window less the model's output budget and 32768 tokens for the next
turn's new input. Bosun assumes a context window of one million tokens for
every model. A larger output budget makes compaction start earlier.

### Base URL check

A team's base URL must start with `https://`, must have no user name,
password, query or fragment, and every address its host resolves to must be
public. Loopback, private, link-local (including `169.254.169.254`), unique
local, shared address space (`100.64.0.0/10`), unspecified, multicast,
reserved and documentation addresses are refused, and so are IPv6 forms that
carry such an IPv4 address. The check runs when the connection is saved, with
a 5 second limit on the name lookup, and again at every call: team calls use
their own HTTP client, whose resolver refuses a name that has come to resolve
to a refused address, and which follows no redirects and uses no proxy.

`allow_private_model_urls = true` allows `http://` and refused addresses, and
team calls then use a plain HTTP client, which follows redirects and uses the
proxy from the environment. User names,
passwords, queries and fragments are still refused. Set it only for a
self-hosted installation whose teams you trust: with it, any team admin can
make the control plane send requests, with the connection's key, to any
address the control plane reaches, such as a service on its own network or a
cloud metadata address.

### Model errors

| Code | When |
|---|---|
| `model_not_set_up` | The team has no team model for the slot |
| `model_url_refused` | A connection's base URL fails the base URL check, when it is saved or at a call. The message gives the reason |
| `connection_not_found` | A team model or a route names a connection the team does not have |
| `connection_name_invalid`, `connection_kind_unknown`, `connection_key_invalid` | A connection's name, kind, key or label is not valid |
| `connection_key_missing` | A new connection, or a change of kind or base URL, has no key |
| `connection_in_use` | A connection that a team model uses is removed. The message names the slots |
| `model_not_found` | A team model route names a slot that is not configured |
| `team_model_invalid` | A team model's model name, prices or output budget are not valid |

Session creation, forks, decision chats and persona switches fail with
`model_not_set_up` before they start anything, and the `spawn` tool refuses a
child whose slot is not set up for the team. A turn that cannot call its
model records an error event with `model_not_set_up` or `model_url_refused`,
and the session waits for the reader.

### Personas

At boot the control plane validates the persona catalog: every persona's
`model` must name a configured slot, its `allowed_tools` must be `"*"`
or canonical tool names, and a set `default_persona` must name a persona.

A persona pairs a slot with the session's effective surface:

| Field | Default | Meaning |
|---|---|---|
| `model` | required | Names a configured slot |
| `permission` | required | `read_only` or `read_write`, enforced by the session's executor |
| `allowed_tools` | `"*"` | `"*"` for every canonical tool, or a comma/space-separated list of canonical tool names |
| `description` | `""` | What the persona is for |

A persona's role/behaviour prompt lives outside the TOML. When
`<data dir>/personas/<name>.md` exists, Bosun reads its text at boot and appends
it to the session's system prompt as the persona's role layer. The harness
contract always comes first, and the role layer cannot override it. Without a
file the session has no role layer; it still gets the contract and the session's
live context, such as the repo-standards notice and the skill list. The personas
directory is created at boot; the prompt files themselves are optional.

`POST /api/v1/teams/{team}/sessions` takes `persona`; the persona's model, permission, and
allowed-tool set are resolved onto the session at creation (the persona name is
stored on the session), and a session without `persona` uses
`default_persona`. Tool calls outside the allowed set are refused
control-plane-side; the executor enforces the permission. An `allowed_tools`
value that no longer parses fails the session's turn closed instead of
widening the tool set. The old `subagents`/`default_model` surface is replaced by
personas.

### Switching a session's persona live

A session's persona can be switched mid-session with
`PATCH /api/v1/teams/{team}/sessions/{id}` and a body of `{ "persona": "<name>" }`. The switch replaces
the stored session's persona, model, permission, and allowed-tool spec in one
transaction and records a `persona` event (plus a `permission` event when the
permission differs) on the session's event stream. It applies from the next
turn — an in-flight turn finishes under the persona it started with. When the
new persona's permission differs, the executor's permission toggles live
through the same mechanism as a `permission` change on
`PATCH /api/v1/teams/{team}/sessions/{id}`; the executor toggle is best-effort, and the
stored session permission is authoritative. An unknown persona is refused with
code `persona_not_found` and nothing changes. This is the root persona; the
tree-wide child rules arrive with the tree itself.

See `crates/bosun-common/src/config.rs` for the current fields and defaults.

### Skill repositories

Skills come from GitHub repositories that the operator manages through
`/api/v1/teams/{team}/skills/repos`: add, remove, and update happen there, and the store
holds the repo list. Each listed repo shows the ref it tracks, the commit SHA
it was indexed at, the number of packages, and the last error. Adding a repo
fetches it immediately; Update re-resolves the tracked ref to a commit and,
when the SHA changed, atomically replaces that repo's packages. A disabled repo
stops advertising its packages but keeps them stored.

A skill is a Bosun Skill Package with an identity like
`github.com/owner/repo/<path...>/skills/<name>`, served to sessions from the
store. The `skill` tool advertises these and loads a package's instructions or
one of its reference chunks on demand. A clone's own skills are not offered.
See `docs/adrs/2026-09-06-skill-package-standard.md` for the standard and
`docs/adrs/2026-09-06-remote-skill-packages.md` for the acquisition and storage
model.

### MCP servers

Bosun is an MCP client for HTTP servers. The operator manages the server list
through `/api/v1/teams/{team}/mcp/servers`: add, edit, enable or disable, retry, and remove
happen there, and the store's `mcp_servers` table holds the list. Each row
carries the name, the URL, the auth kind (`none`, `bearer`, or `oauth`), the
inline secrets, the OAuth tokens with their expiry and the scopes they were
granted for, and the last error. List and read endpoints never return secret
values.

A server's credentials are used exactly as the team entered them. They are
never read from the control plane's environment, which every team shares:
adding or changing a server whose `bearer_token`, `oauth_client_id` or
`oauth_client_secret` starts with `env:` fails with `credential_env_not_allowed`
(400). A stored credential that starts with `env:` is not resolved; the server
does not connect, and its row's error names the field. Only the operator's
`serve.toml` takes `env:VAR`. The store
seals the bearer token, the OAuth client secret and the OAuth tokens with the
team's key (see `master_key` above); see
`docs/adrs/2026-09-06-mcp-support.md` and
`docs/adrs/2026-12-06-team-model-keys-sealed-at-rest.md`.

An OAuth server needs `oauth_redirect_uri` set to the callback URL registered
with its authorization server. `POST /api/v1/teams/{team}/mcp/servers/{name}/authorize`
starts the flow; the authorization server redirects back to that URL. A server
that needs no OAuth takes a static bearer token instead. A later 401 or an
expired token refreshes from the stored refresh token. If a server refuses a
call because the token's scopes are too small, the control plane asks for the
union of the scopes already granted and the challenge's scope; the row's OAuth
status becomes re-authorization required, and the server's `reauthorize_url`
field holds that authorization URL.

A session gets the servers chosen when it was created: `POST /api/v1/teams/{team}/sessions`
accepts the list as `mcp_servers`. The default is none, and an unknown or disabled name
fails creation. The selection is the whole MCP grant: a persona's
`allowed_tools` governs the canonical tools only, and MCP tools are not bound
by the read-only/read-write permission today.

The control plane connects each enabled server at boot and gives every session
that selected it the same connection. A tool whose name is valid and
unambiguous is exposed bare with its description prefixed `[server]`;
otherwise it is exposed as `<server>-<tool>`. A failed connect retries with
backoff, the row's retry control forces an immediate attempt, and `last_error`
records the latest failure. A session whose chosen server is down starts
without that server's tools and shows a warning.

## Node

| Field | Default | Meaning |
|---|---|---|
| `cp_url` | `http://127.0.0.1:8090` | Control-plane base URL. It must be `https`, or `http` to `localhost`, `127.0.0.1` or `::1`: secret values cross the tunnel, so the node refuses to start with plain http to any other host |
| `node_name` | `node` | Name this node enrols and registers under. It is unique in the team |
| `work_dir` | `work` | Directory a program's repository start is cloned in, and where large tool results are written. It also holds the `node-token` file |
| `browse_roots` | none | Directories a conversation's agents may work in on this machine, and that `GET /api/v1/teams/{team}/nodes/{name}/dirs` may list. Empty leaves the machine to programs' starts only |
| `ca_cert` | none | PEM certificate the node trusts in addition to the system roots, for a control plane behind a private CA |
| `update.enabled` | `true` | Whether the node fetches a released binary for the control plane's announced version and auto-updates to it |
| `update.base_url` | none | Release feed the node fetches update archives from. Overrides `BOSUN_UPDATE_BASE_URL`, then GitHub Releases for this repository |
| `provisioner.enabled` | `false` | Whether the node runs template jobs for its team's sandboxes |
| `provisioner.only` | `false` | Whether the node only provisions. The control plane places no session on it, and the start box does not offer it |
| `provisioner.labels` | none | Labels a template may require of the provisioner that runs it, such as `docker` or `london` |
| `provisioner.tofu` | `tofu` | The OpenTofu binary: a path, or a name looked up on `PATH` |

`browse_roots` confines every path of every tool call on a persistent
machine, and every workspace and clone the agents make there. A path outside
them is refused with an error that names them. The roots also hold the
directory each program's start opened, so its conversation keeps working
there, and each session's large tool results, under
`<work_dir>/tool-output/<session id>`. On a sandbox the root is `/`: the
machine is the conversation's own. A node knows it is a sandbox from its
enrolment, which writes the file `sandbox` in `work_dir`.

The node opens no inbound ports. It polls the control plane and holds one
outbound tunnel per session, per `docs/adrs/2026-08-21-nodes-dial-out-only.md`.

### Enrolling a node

Every node belongs to one team. A team administrator presses Add machine in
Setup, Machines, which calls `POST /api/v1/teams/{team}/nodes/enrolment` and
shows the command to run, once. The enrolment token in it is valid for one
hour and works once; the control plane keeps only its SHA-256 hash.

`bosun node --config node.toml --join <token>` sends the token and
`node_name` to `POST /node/v1/enrol` at `cp_url`, writes the node token it
gets back to `<work_dir>/node-token` with mode `0600`, and starts the node.
Later starts read the file and need no `--join`. A start with `--join` when
the file exists already skips the enrolment and logs that the node is
enrolled, and a restart after an update drops `--join`. A node started without
the file exits with a message that says to run `--join`. A name the team has
enrolled already is refused with `node_name_taken`, a name that is not 1 to 64
of `A-Z`, `a-z`, `0-9`, `.`, `_` and `-` with `node_name_invalid`, and an
unknown, used or expired token with `enrolment_token_invalid`.

Every poll and tunnel request carries `Authorization: Bearer <node token>`.
Update downloads come from the release feed, not the control plane, and do
not carry it. When the control plane answers `unauthenticated`, because the
node was removed in Setup, Machines (`DELETE /api/v1/teams/{team}/nodes/{name}`)
or its token is wrong, the node logs an error and exits with status 2. Set the
service manager not to restart on that status, for example
`RestartPreventExitStatus=2` in a systemd unit, and enrol the node again with
`--join`.

### Conversations, workspaces and the setup tools

A conversation is a root session and every session below it. A person starts
one with a goal only: `POST /api/v1/teams/{team}/sessions` with a `prompt`,
and an optional `persona` and `mcp_servers`. A program may also name a
`source`, a repository or a folder, and a `node`; the node clones or opens it,
and the conversation starts with a workspace there. A `node` needs a `source`
(`node_needs_source`).

The agents set up where they work with six tools, which every persona needs
in its `allowed_tools`, the read-only ones included:

| Tool | What it does |
|---|---|
| `provision` | Makes a sandbox from a template and answers its machine name. With no template, lists the templates and the persistent machines that are up |
| `release` | Destroys a sandbox of the conversation, and forgets its workspaces and clones |
| `workspace` | Makes a workspace at an absolute path on a machine, with a note. A path that does not exist is made; an existing directory is used as it is |
| `clone` | Clones a repository into `<workspace>/<name>` |
| `remove` | Removes a workspace or a clone. Only a directory Bosun made is deleted |
| `note` | Replaces a workspace's note |

A conversation has at most 3 sandboxes at once, counted across all its
agents. A persistent machine is used only when the person named it, as a
whole word, in a message to the root. Every tool that runs on a machine
names it as `machine`, and every path is absolute. Every agent of the
conversation reads its machines, workspaces and clones, with each
workspace's note and who made each entry and when, at the end of each
request. `GET .../sessions/{id}/place` answers the same list, and
`DELETE .../sessions/{id}/sandboxes/{sandbox}` gives a sandbox back.

The Edits routes act on one clone, named by the `clone` query parameter. A
conversation with one clone needs none; one with several answers
`clone_required` without it.

### Provisioners and sandboxes

The `provision` tool takes one of the team's templates, and with no template
it lists them.

A template is an OpenTofu module that a team admin saves in Setup,
Templates (`PUT /api/v1/teams/{team}/templates/{name}`), with a description,
an isolation level (`process`, `container` or `vm`) and the labels a
provisioner must carry. Each save is a new version. A sandbox keeps the
version that made it, and its destroy runs that version. A template that made
a sandbox that still exists cannot be deleted.

A save is refused with `template_invalid` when `main.tf` does not parse as
HCL, when it declares a variable with no default that no job passes, or when
it never uses `var.join_token`. The control plane checks this without
running `tofu`, because `tofu` starts the providers a module names.

Each provisioner that carries a template's labels then checks the newest
version once: it runs `tofu init` and `tofu validate`, and makes nothing.
`GET /api/v1/teams/{team}/templates` shows each check with its output. A
provisioner whose check of a version failed gets no job of that version, and
`provision` refuses a template when no provisioner that passed is up.

`POST /api/v1/teams/{team}/templates/{name}/trials` (admins only) tries the
newest version: it makes a sandbox, waits for it to join, has it make and
remove a directory, and destroys it. `GET .../templates/{name}/trials` shows the
newest ten trials with their jobs. A trial passed when it has `ready_at_secs`.

`provision` writes a sandbox and queues its apply job. A node with
`[provisioner] enabled` claims it on `POST /node/v1/jobs/claim`. It runs
`tofu init` and `tofu apply` in `<work_dir>/provision/<job id>`, with the
template as `main.tf` and the sandbox's last state, and posts the outcome,
the new state and the end of the output to `POST /node/v1/jobs/{id}`. The
control plane keeps the state sealed with the team's key, so the provisioner
keeps nothing between jobs. A provisioner runs one job at a time, and stops a
job after 15 minutes. A job it claimed and did not report is failed the next
time it asks for one.

Every job gets these variables in `bosun.auto.tfvars.json`. A template
declares the ones it uses:

| Variable | Value |
|---|---|
| `sandbox_id` | The sandbox's id |
| `node_name` | The node name the sandbox joins as, `sandbox-<id>` |
| `cp_url` | The control plane's `public_url`. With none set, `provision` refuses |
| `bosun_version` | The control plane's version |
| `join_token` | An enrolment token made for the sandbox, valid for one hour. Empty for a destroy |
| `bosun_binary` | The path of the provisioner's own `bosun` binary |

The template must start something that runs
`bosun node --join <join_token>` with `cp_url` and `node_name`. That node is
the sandbox. Once it is up, `provision` answers its machine name, and the
agents make workspaces and clones on it.
`deploy/templates/docker/main.tf` does this with a container on the
provisioner's own Docker engine. A sandbox runs only its own conversation's
sessions. It is shown in Setup, Machines.

A sandbox has no SSH key and no credentials of its own. It clones a GitHub
SSH address, such as `git@github.com:owner/repo.git`, over https instead, and
with the team's `GITHUB_TOKEN` secret when the team has one: git answers
`https://github.com`, and no other host, with the token, for the clone only.
The working copy's `.git/config` does not keep it. A private repository needs
that secret, with read access to the repository. When a clone fails and the
team has no `GITHUB_TOKEN`, the `clone` tool says so. A clone on a persistent
machine uses that machine's own credentials.

Stopping a conversation's root queues a destroy job for each of its
sandboxes. A destroy that succeeds removes the sandbox's node, so its token
stops working. A boot of the control plane queues a destroy for every sandbox
whose session no longer exists. A sandbox keeps nothing: work that must last is pushed to
the branch.

## Upgrading from a single-user release

These steps move a control plane that kept its data in SQLite, and its
machines, to a release with teams. The imported sessions keep the names of
their nodes, and a node of a team reaches only that team's sessions, so each
machine joins the imported team with the name it had before.

1. Stop the old control plane cleanly and keep its `store.db`.
2. Run Postgres, with a database the `bosun_app` role connects to and a role
   that owns the tables. `deploy/dev/compose.yaml` and
   `deploy/dev/postgres-init.sql` show one way.
3. In `serve.toml`, set `database_url`, `database_owner_url`, `public_url`,
   `master_key` and at least one entry in `identity_providers`. Remove every
   field but `description`, `max_output_tokens` and `thinking_budget_tokens`
   from every model entry.
4. Before the first boot, run
   `bosun serve --config serve.toml admin import <old store.db>`. It prints
   the sign-in link for the imported team. Running it before the first boot
   keeps the push subscriptions working (see Importing a single-user store).
5. Start `bosun serve --config serve.toml`.
6. Open the printed link and sign in. You now own the imported team.
7. In Setup, Connections, add a connection with its key for each model
   endpoint. In Setup, Models, choose a connection for each model.
8. In Setup, MCP servers, enter again each `bearer_token`, `oauth_client_id`
   or `oauth_client_secret` that the old store held as `env:VAR`. A team's
   credentials are now used exactly as entered, so the control plane does not
   read them from its environment, and such a server does not connect until
   they are entered again.
9. Install the new release on every machine before you enrol it. A node of an
   earlier release has no `--join`, and the new control plane refuses its
   polls and tunnels because they carry no node token.
10. On each machine, check that `cp_url` in `node.toml` is `https`, or
    `http` only to `localhost`, `127.0.0.1` or `::1`. A node refuses to start
    with any other `cp_url`; see `cp_url` in [Node](#node).
11. On each machine, set `node_name` in `node.toml` to the name it had before.
    In Setup, Machines, press Add machine, and run the command it shows:
    `bosun node --config node.toml --join <token>`. Each token works once, so
    press Add machine again for each machine. The imported sessions find
    their working copies again on the machine with their node's name.

## Upgrading to team model connections

Remove every field but `description`, `max_output_tokens` and
`thinking_budget_tokens` from each `[models.*]` entry in `serve.toml`; boot
fails while an entry sets `provider`, `name`, `base_url` or a price. The
migration `0006_team_models.sql` drops the `provider_keys` table, so every
team key stored there is deleted, and adds the `model_connections` and
`team_models` tables; boot applies it as it applies every migration (see
`database_owner_url`). After the upgrade, each team adds a connection with
its key in Setup, Connections and chooses a connection for each model in
Setup, Models. A `model_calls` row from before the upgrade holds the
provider's model name in `model`; a later row holds the slot there and the
provider's model name in `model_name`. A client that read
`GET /api/v1/personas` reads `GET /api/v1/teams/{team}/personas` instead.

## CLI

`bosun update` resolves the control-plane URL from, in order: `--cp-url`,
`BOSUN_CP_URL`, `cp_url` in `~/.config/bosun/config.toml` (or
`$XDG_CONFIG_HOME/bosun/config.toml` when set), then the default
`http://127.0.0.1:8090`. The file is optional and is edited by hand:

```toml
cp_url = "http://10.0.0.5:8090"
```

To reach a control plane behind a private CA, set `BOSUN_CA_CERT` to a PEM file
`bosun update` should trust.
