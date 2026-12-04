# Local test setup

A control plane and one node in Docker, built from the working tree. The model
is DeepSeek V4.1 Flash through the Vercel AI Gateway.

```sh
cd deploy/dev
docker compose up --build -d
```

Put the key in `deploy/dev/.env` as `AI_GATEWAY_API_KEY=...` first. Git and the
image build both ignore that file.

- The client API is at `http://127.0.0.1:8091/api/v1/`.
- `bosun update` reaches it with `BOSUN_CP_URL=http://127.0.0.1:8091`.
- The node is `node-1`. Sessions clone into the `node-work` volume, and
  a session can start in a directory below `/work`.
- The lead persona's role prompt is `deploy/local/personas/lead.md`.

After a code change, run `docker compose up --build -d` again. To start from an
empty store and no working copies, run `docker compose down -v`.
