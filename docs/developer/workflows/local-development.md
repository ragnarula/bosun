# Local Development

This guide covers running Bosun locally for development.

## Control plane

```bash
cargo run -p bosun -- serve --config cmd/bosun/settings/serve.toml
```

The control plane reads its config from `--config`. See [config.md](../config.md) for the fields. A control plane needs at least one configured model and one persona; set `[models.main]`, `[personas.coder]`, and `default_persona` in the config, for example:

```toml
[models.main]
description = "For most work"

[personas.coder]
model = "main"
permission = "read_write"
allowed_tools = "*"
description = "Makes changes directly"

default_persona = "coder"
```

The config holds no model endpoint and no key. After you sign in, add a
connection with its key in Setup, Connections, and choose a connection and a
model name for each model in Setup, Models.

The control plane serves the web front end at `http://127.0.0.1:8090/`. The
front end is built into the binary, so a change under `web/` needs a new
`cargo build`. The first build runs `npm ci`, which needs network access to
fetch the packages.

## Web front end

To work on the front end with reload on save, run a control plane as above,
then start Vite's dev server:

```bash
cd web
npm run dev
```

Vite serves the front end at `http://localhost:5173/` and sends requests
below `/api` to the control plane at `http://127.0.0.1:8090`. Set
`BOSUN_CONTROL_PLANE` to use another address:

```bash
BOSUN_CONTROL_PLANE=http://127.0.0.1:9000 npm run dev
```

`npm run lint` runs ESLint and Prettier's check, and `npm run format` rewrites
the files in Prettier's style.

## Node

```bash
cargo run -p bosun -- node --config cmd/bosun/settings/node.toml
```

The node reads its config from `--config`. See [config.md](../config.md) for the fields. Each session's executor runs in-process on the node; the `bosun executor` subcommand no longer exists, and no other runtime or provider key is needed on the node.

## Controlling Log Output

The filter comes from the first of these that is set: the `--log-filter` flag, `RUST_LOG`, then `info`.

```bash
# All logs at debug level
RUST_LOG=debug cargo run -p bosun -- serve --config cmd/bosun/settings/serve.toml

# Specific crate at trace, others at info
RUST_LOG=info,bosun=trace cargo run -p bosun -- node --config cmd/bosun/settings/node.toml
```

The `--log-filter` flag overrides `RUST_LOG`.

## Driving a session

Sessions are driven through the client API. Every route that reads or
changes a team's data is below `/api/v1/teams/{team}/` and needs the
`bosun_session` cookie of a member of that team. Sign in through the front
end, then copy the cookie's value and the team id from `GET /api/v1/me`:

```bash
TEAM=<team id>
COOKIE='bosun_session=<token>'
```

Start a session from a repository:

```bash
curl -s -b "$COOKIE" http://127.0.0.1:8090/api/v1/teams/$TEAM/sessions \
  -H 'content-type: application/json' \
  -d '{"node": "node-1", "source": {"clone": {"repo_url": "file:///path/to/repo"}}}'
```

Send it a message, and watch its events:

```bash
curl -s -b "$COOKIE" http://127.0.0.1:8090/api/v1/teams/$TEAM/sessions/<id>/messages \
  -H 'content-type: application/json' \
  -d '{"content": "Read the README"}'
curl -N -b "$COOKIE" http://127.0.0.1:8090/api/v1/teams/$TEAM/sessions/<id>/events
```

With no `prompt`, a new session idles at `waiting_for_input`; with a `prompt`
the first turn starts immediately. `persona` picks the persona, and
`mcp_servers` the MCP servers. The control plane runs one agent loop per
session; tool calls travel to the node's executor over the node tunnel.
`/api/v1/schema.json` describes every route's request and response.

## Changing a client API type

The front end's API types come from `client_api_schema()`. A test writes the
schema to `web/src/api/schema.json`, which is committed, and fails when the
file differs. After changing a type the client routes take or send, update the
file and commit it with the change:

```bash
BOSUN_SKIP_WEB_BUILD=1 BOSUN_WRITE_SCHEMA=1 cargo test -p bosun-control the_front_end_schema_file_is_current
```

`BOSUN_SKIP_WEB_BUILD=1` skips the npm build and embeds an empty front end, so
the schema can be written while the front end does not yet fit the new type.
Only the schema test is meant to run in that mode: a build without it serves
no page.

`npm run build` in `web/` generates `web/src/api/types.ts` from the file, so a
front end that no longer fits the type fails to build. `types.ts` is not
committed; `npm run generate` writes it alone.

## Session in an existing directory

A session can start in an existing directory on a node, without cloning. The
node must have `browse_roots` set in its config. `GET
/api/v1/teams/{team}/nodes/{name}/dirs` lists the directories below the roots:

```bash
# node.toml
browse_roots = ["/home/me/code"]

curl -s -b "$COOKIE" http://127.0.0.1:8090/api/v1/teams/$TEAM/sessions \
  -H 'content-type: application/json' \
  -d '{"node": "node-1", "source": {"dir": {"path": "/home/me/code/app"}}}'
```

The directory is left in place when the session is stopped. Anything uncommitted
in it stays.
