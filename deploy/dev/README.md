# Local test setup

A control plane and one node in Docker, built from the working tree.

```sh
cd deploy/dev
docker compose up --build -d
```

To sign in the first time:

1. Register a GitHub OAuth app with the callback URL
   `http://127.0.0.1:8091/api/v1/auth/callback/github`.
2. In `serve.toml`, uncomment the `[[identity_providers]]` entry and set its
   `client_id`. Put the client secret in `.env` as
   `BOSUN_GITHUB_CLIENT_SECRET`, and run `docker compose up -d` again.
3. Make an invitation and open the link it prints:

   ```sh
   docker compose exec control bosun serve --config /etc/bosun/serve.toml admin invite
   ```

After you sign in, add a connection with its key in Setup, Connections, for
example kind `openai`, base URL `https://ai-gateway.vercel.sh/v1` and an AI
Gateway key. Then, in Setup, Models, choose that connection and a model name,
such as `deepseek/deepseek-v4.1-flash`, for each model.

The node exits until it joins your team. To join it:

1. In Setup, Machines, press Add machine and copy the token from the command.
2. Run the node once with the token. It enrols, keeps its node token in
   `/work/node-token` in the `node-work` volume, and starts:

   ```sh
   docker compose run --rm node node --config /etc/bosun/node.toml --join <token>
   ```

3. Stop it with Ctrl-C and start the service: `docker compose up -d node`.

A token works once and for one hour. The node keeps its node token across
`docker compose up --build -d`. After `docker compose down -v`, or after you
remove the machine in Setup, join it again.

- The client API is at `http://127.0.0.1:8091/api/v1/`.
- `bosun update` reaches it with `BOSUN_CP_URL=http://127.0.0.1:8091`.
- The node is `node-1`. Sessions clone into the `node-work` volume, and
  a session can start in a directory below `/work`. The node shares the
  control plane's network and reaches it at `http://127.0.0.1:8090`: a node
  uses plain http only to a loopback address.
- The lead persona's role prompt is `deploy/local/personas/lead.md`.
- The store is the `bosun` database in the `postgres` service. The control
  plane connects as `bosun_app` and applies the migrations at boot as
  `postgres`. `postgres-init.sql` creates the role and the database when the
  `postgres-data` volume is empty.
- `compose.yaml` gives the control plane a fixed master key, which seals the
  stored secrets and MCP server tokens. It is for local testing only.

After a code change, run `docker compose up --build -d` again. To start from an
empty store and no working copies, run `docker compose down -v`. A volume made
before `postgres-init.sql` existed has no `bosun_app` password and no `bosun`
database, so remove it the same way.

## Upgrading from a single-user release

To move a control plane that kept its data in SQLite, and its machines, to
this release, follow the steps in
[Upgrading from a single-user release](../../docs/developer/config.md#upgrading-from-a-single-user-release).

## Postgres for tests

Tests that use a store need a Postgres server. To start only Postgres:

```sh
docker compose -f deploy/dev/compose.yaml up -d postgres
export BOSUN_TEST_DATABASE_URL=postgres://postgres:postgres@127.0.0.1:5433/postgres
```

Each test creates its own database on this server and drops it when the test
ends. Tests set the `bosun_app` password to `bosun`, the same password
`postgres-init.sql` gives it. Postgres listens on port 5433, so it does not
clash with a Postgres on port 5432. Its data is in the `postgres-data` volume.
