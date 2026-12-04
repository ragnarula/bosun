import { useState, type FormEvent } from "react";
import type {
  AddMcpServerRequest,
  McpAuth,
  McpAuthorization,
  McpServer,
  UpdateMcpServerRequest,
} from "../api/types";
import { useApi, usePlatform } from "../platform/context";
import { StatusDot } from "../shell/StatusDot";
import { RowActions } from "./RowActions";
import styles from "./Setup.module.css";
import { useAction } from "./useAction";

const AUTH_NAMES: Record<McpAuth, string> = {
  none: "No sign-in",
  bearer: "Token",
  oauth: "OAuth",
};

/** The MCP servers sessions can choose, with add, sign in, retry, turn on or
 * off and remove. */
export function McpServers({
  servers,
  reload,
}: {
  servers: McpServer[] | undefined;
  reload: () => void;
}) {
  const api = useApi();
  const { confirm, openUrl } = usePlatform();
  const { busy, error, run } = useAction(reload);
  const [adding, setAdding] = useState(false);

  function path(name: string) {
    return `/mcp/servers/${encodeURIComponent(name)}`;
  }

  async function add(body: AddMcpServerRequest) {
    if (await run(`Add ${body.name}`, () => api.post("/mcp/servers", body))) {
      setAdding(false);
    }
  }

  // A server that asked for more scopes already has a flow waiting at its
  // `reauthorize_url`; starting another would drop that one.
  function signIn(server: McpServer) {
    if (server.reauthorize_url) {
      openUrl(server.reauthorize_url);
      return;
    }
    void run(`Sign in to ${server.name}`, async () => {
      const { authorize_url } = await api.post<McpAuthorization>(
        `${path(server.name)}/authorize`,
      );
      openUrl(authorize_url);
    });
  }

  return (
    <section aria-labelledby="setup-mcp" className={styles.section}>
      <div className={styles.head}>
        <h2 id="setup-mcp" className={styles.heading}>
          MCP servers
        </h2>
        <button
          type="button"
          className={styles.button}
          aria-expanded={adding}
          onClick={() => setAdding(!adding)}
        >
          Add server
        </button>
      </div>
      {adding && (
        <AddMcpServer
          busy={busy !== undefined}
          onAdd={(body) => void add(body)}
        />
      )}
      {error && (
        <p role="alert" className={styles.error}>
          {error}
        </p>
      )}
      <ul className={styles.list} aria-label="MCP servers">
        {servers?.length === 0 && (
          <li className={styles.empty}>No MCP servers yet</li>
        )}
        {servers?.map((server) => {
          const oauth = server.auth === "oauth";
          const needsSignIn =
            oauth && (!server.oauth_authorized || !!server.reauthorize_url);
          return (
            <li key={server.name} className={styles.row}>
              <StatusDot
                state={
                  server.last_error
                    ? "down"
                    : !server.enabled
                      ? "idle"
                      : needsSignIn
                        ? "needs_you"
                        : "working"
                }
              />
              <b className={styles.name}>{server.name}</b>
              <span className={styles.note}>{stateText(server)}</span>
              {needsSignIn && server.enabled && (
                <button
                  type="button"
                  className={styles.primary}
                  disabled={busy !== undefined}
                  onClick={() => signIn(server)}
                >
                  {server.oauth_authorized ? "Sign in again" : "Sign in"}
                </button>
              )}
              <RowActions name={server.name}>
                {oauth && !needsSignIn && (
                  <button
                    type="button"
                    disabled={busy !== undefined}
                    onClick={() => signIn(server)}
                  >
                    Sign in again
                  </button>
                )}
                {server.enabled && (
                  <button
                    type="button"
                    disabled={busy !== undefined}
                    onClick={() =>
                      void run(`Retry ${server.name}`, () =>
                        api.post(`${path(server.name)}/retry`),
                      )
                    }
                  >
                    Retry
                  </button>
                )}
                <button
                  type="button"
                  disabled={busy !== undefined}
                  onClick={() =>
                    void run(
                      `Turn ${server.name} ${server.enabled ? "off" : "on"}`,
                      () =>
                        api.patch(path(server.name), {
                          enabled: !server.enabled,
                        } satisfies UpdateMcpServerRequest),
                    )
                  }
                >
                  {server.enabled ? "Turn off" : "Turn on"}
                </button>
                <button
                  type="button"
                  className={styles.danger}
                  disabled={busy !== undefined}
                  onClick={() => {
                    if (confirm(`Remove MCP server ${server.name}?`)) {
                      void run(`Remove ${server.name}`, () =>
                        api.delete(path(server.name)),
                      );
                    }
                  }}
                >
                  Remove
                </button>
              </RowActions>
              {server.last_error && (
                <p className={styles.rowError}>{server.last_error}</p>
              )}
            </li>
          );
        })}
      </ul>
    </section>
  );
}

function stateText(server: McpServer): string {
  const auth = AUTH_NAMES[server.auth];
  if (!server.enabled) return `${auth} · off`;
  if (server.auth !== "oauth") return auth;
  if (server.reauthorize_url) return `${auth} · needs more access`;
  return server.oauth_authorized
    ? `${auth} · signed in`
    : `${auth} · not signed in`;
}

function AddMcpServer({
  busy,
  onAdd,
}: {
  busy: boolean;
  onAdd: (body: AddMcpServerRequest) => void;
}) {
  const [name, setName] = useState("");
  const [url, setUrl] = useState("");
  const [auth, setAuth] = useState<McpAuth>("none");
  const [token, setToken] = useState("");
  const [clientId, setClientId] = useState("");
  const [clientSecret, setClientSecret] = useState("");

  function submit(event: FormEvent) {
    event.preventDefault();
    const body: AddMcpServerRequest = {
      name: name.trim(),
      url: url.trim(),
      auth,
    };
    if (auth === "bearer" && token) body.bearer_token = token;
    if (auth === "oauth" && clientId.trim()) {
      body.oauth_client_id = clientId.trim();
    }
    if (auth === "oauth" && clientSecret) {
      body.oauth_client_secret = clientSecret;
    }
    onAdd(body);
  }

  return (
    <form
      aria-label="Add an MCP server"
      className={styles.form}
      onSubmit={submit}
    >
      <label className={styles.field}>
        Name
        <input
          type="text"
          autoCapitalize="off"
          spellCheck={false}
          value={name}
          onChange={(event) => setName(event.target.value)}
        />
      </label>
      <label className={styles.field}>
        Server URL
        <input
          type="text"
          inputMode="url"
          autoCapitalize="off"
          spellCheck={false}
          value={url}
          onChange={(event) => setUrl(event.target.value)}
        />
      </label>
      <div role="group" aria-label="Sign-in" className={styles.segments}>
        {(Object.keys(AUTH_NAMES) as McpAuth[]).map((each) => (
          <button
            key={each}
            type="button"
            aria-pressed={auth === each}
            onClick={() => setAuth(each)}
          >
            {AUTH_NAMES[each]}
          </button>
        ))}
      </div>
      {auth === "bearer" && (
        <label className={styles.field}>
          Token
          <input
            type="password"
            autoComplete="off"
            value={token}
            onChange={(event) => setToken(event.target.value)}
          />
        </label>
      )}
      {auth === "oauth" && (
        <>
          <label className={styles.field}>
            OAuth client ID (optional)
            <input
              type="text"
              autoCapitalize="off"
              spellCheck={false}
              value={clientId}
              onChange={(event) => setClientId(event.target.value)}
            />
          </label>
          <label className={styles.field}>
            OAuth client secret (optional)
            <input
              type="password"
              autoComplete="off"
              value={clientSecret}
              onChange={(event) => setClientSecret(event.target.value)}
            />
          </label>
        </>
      )}
      <button
        type="submit"
        className={styles.primary}
        disabled={busy || name.trim() === "" || url.trim() === ""}
      >
        Add
      </button>
    </form>
  );
}
