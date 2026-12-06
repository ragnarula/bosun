import { useRef, useState, type FormEvent } from "react";
import { useAccount } from "../account/account";
import type { ConnectionInfo, SetConnectionRequest } from "../api/types";
import { useNow } from "../data/useNow";
import { useApi, usePlatform } from "../platform/context";
import { useFocusFirstControl, useFocusOnClose } from "./formFocus";
import { lastUsedText, MINUTE_MS } from "./lastUsed";
import { RowActions } from "./RowActions";
import styles from "./Setup.module.css";
import { useAction } from "./useAction";

/** The provider APIs a connection can speak, as the control plane supports
 * them. */
const CONNECTION_KINDS = ["anthropic", "openai"] as const;

const listFormat = new Intl.ListFormat("en", { type: "conjunction" });

/** The team's connections: endpoints with a key that its models can use,
 * with add, change and remove for an administrator. A key is sent and never
 * shown. */
export function Connections({
  connections,
  reload,
}: {
  connections: ConnectionInfo[] | undefined;
  reload: () => void;
}) {
  const api = useApi();
  const { team } = useAccount();
  const { confirm } = usePlatform();
  const { busy, error, run } = useAction(reload);
  const [adding, setAdding] = useState(false);
  const [changing, setChanging] = useState<string>();
  // Refused here, without a request: the list already says which models
  // use the connection. It holds for the list it was made from only.
  const [refusal, setRefusal] = useState<{
    text: string;
    list: ConnectionInfo[] | undefined;
  }>();
  const now = useNow(MINUTE_MS);
  const admin = team.role === "admin";
  const addButton = useRef<HTMLButtonElement>(null);
  const rows = useRef(new Map<string, HTMLLIElement>());
  useFocusOnClose(
    adding ? "" : undefined,
    busy !== undefined,
    () => addButton.current,
  );
  // The row's first button is its ⋯, which held the Change action.
  useFocusOnClose(changing, busy !== undefined, (name) =>
    rows.current.get(name)?.querySelector("button"),
  );

  function save(action: string, name: string, body: SetConnectionRequest) {
    setRefusal(undefined);
    return run(`${action} ${name}`, () =>
      api.put(`/connections/${encodeURIComponent(name)}`, body),
    );
  }

  function remove(connection: ConnectionInfo) {
    setRefusal(undefined);
    if (connection.used_by.length > 0) {
      const models = listFormat.format(connection.used_by);
      const word = connection.used_by.length === 1 ? "model" : "models";
      setRefusal({
        text: `Remove ${connection.name} failed: ${word} ${models} use it. Change them first.`,
        list: connections,
      });
      return;
    }
    if (confirm(`Remove connection ${connection.name}?`)) {
      void run(`Remove ${connection.name}`, () =>
        api.delete(`/connections/${encodeURIComponent(connection.name)}`),
      );
    }
  }

  const alert =
    (refusal?.list === connections ? refusal?.text : undefined) ?? error;
  return (
    <section aria-labelledby="setup-connections" className={styles.section}>
      <div className={styles.head}>
        <div>
          <h2 id="setup-connections" className={styles.heading}>
            Connections
          </h2>
          <p className={styles.lead}>
            Endpoints with the team's key, for models the team chooses.
            {!admin && " Only a team administrator can change them."}
          </p>
        </div>
        {admin && (
          <button
            type="button"
            ref={addButton}
            className={styles.button}
            aria-expanded={adding}
            onClick={() => setAdding(!adding)}
          >
            Add connection
          </button>
        )}
      </div>
      {adding && (
        <ConnectionForm
          busy={busy !== undefined}
          onSave={async (name, body) => {
            if (await save("Add", name, body)) setAdding(false);
          }}
        />
      )}
      {alert && (
        <p role="alert" className={styles.error}>
          {alert}
        </p>
      )}
      <ul className={styles.list} aria-label="Connections">
        {connections?.length === 0 && (
          <li className={styles.empty}>No connections yet</li>
        )}
        {connections?.map((connection) => (
          <li
            key={connection.name}
            ref={(row) => {
              if (row) rows.current.set(connection.name, row);
              else rows.current.delete(connection.name);
            }}
            className={styles.row}
          >
            <b className={styles.name}>{connection.name}</b>
            <span className={styles.note}>
              {[
                connection.kind,
                hostText(connection.base_url),
                ...(connection.label === "" ? [] : [connection.label]),
                lastUsedText(now, connection.last_used_at_secs),
              ].join(" · ")}
            </span>
            {connection.used_by.length > 0 && (
              <span className={styles.note}>
                Used by {connection.used_by.join(", ")}
              </span>
            )}
            {admin && (
              <RowActions name={connection.name}>
                <button
                  type="button"
                  disabled={busy !== undefined}
                  onClick={() =>
                    setChanging(
                      changing === connection.name
                        ? undefined
                        : connection.name,
                    )
                  }
                >
                  Change
                </button>
                <button
                  type="button"
                  className={styles.danger}
                  disabled={busy !== undefined}
                  onClick={() => remove(connection)}
                >
                  Remove
                </button>
              </RowActions>
            )}
            {changing === connection.name && (
              <ConnectionForm
                stored={connection}
                busy={busy !== undefined}
                onSave={async (name, body) => {
                  if (await save("Change", name, body)) {
                    setChanging(undefined);
                  }
                }}
              />
            )}
          </li>
        ))}
      </ul>
    </section>
  );
}

/** The form that adds a connection, or changes `stored`. */
function ConnectionForm({
  stored,
  busy,
  onSave,
}: {
  stored?: ConnectionInfo;
  busy: boolean;
  onSave: (name: string, body: SetConnectionRequest) => void;
}) {
  const [name, setName] = useState(stored?.name ?? "");
  const [kind, setKind] = useState<string>(stored?.kind ?? CONNECTION_KINDS[0]);
  const [baseUrl, setBaseUrl] = useState(stored?.base_url ?? "");
  const [label, setLabel] = useState(stored?.label ?? "");
  const [key, setKey] = useState("");
  const form = useRef<HTMLFormElement>(null);
  useFocusFirstControl(form);

  // The control plane sends a stored key only to the endpoint it was given
  // for, so a new endpoint needs the key again.
  const needsKey =
    stored === undefined ||
    kind !== stored.kind ||
    baseUrl.trim() !== stored.base_url;
  const keyMissing = needsKey && key.trim() === "";

  function submit(event: FormEvent) {
    event.preventDefault();
    const body: SetConnectionRequest = {
      kind,
      base_url: baseUrl.trim(),
      label: label.trim(),
    };
    if (key.trim() !== "") body.key = key;
    onSave(name.trim(), body);
  }

  return (
    <form
      ref={form}
      aria-label={stored ? `Change ${stored.name}` : "Add a connection"}
      className={`${styles.form} ${stored ? styles.rowForm : ""}`}
      onSubmit={submit}
    >
      {stored === undefined && (
        <label className={styles.field}>
          Name
          <input
            type="text"
            autoComplete="off"
            spellCheck={false}
            value={name}
            onChange={(event) => setName(event.target.value)}
          />
        </label>
      )}
      <div role="group" aria-label="Kind" className={styles.segments}>
        {CONNECTION_KINDS.map((each) => (
          <button
            key={each}
            type="button"
            aria-pressed={kind === each}
            onClick={() => setKind(each)}
          >
            {each}
          </button>
        ))}
      </div>
      <label className={styles.field}>
        Base URL (optional)
        <input
          type="url"
          inputMode="url"
          autoComplete="off"
          spellCheck={false}
          placeholder={`The ${kind} public API`}
          value={baseUrl}
          onChange={(event) => setBaseUrl(event.target.value)}
        />
      </label>
      <label className={styles.field}>
        Label (optional)
        <input
          type="text"
          autoComplete="off"
          value={label}
          onChange={(event) => setLabel(event.target.value)}
        />
      </label>
      <label className={styles.field}>
        Key
        <input
          type="password"
          autoComplete="new-password"
          value={key}
          onChange={(event) => setKey(event.target.value)}
        />
      </label>
      {stored &&
        (needsKey ? (
          <p className={styles.note}>
            A new kind or base URL needs the key again.
          </p>
        ) : (
          <p className={styles.note}>Leave the key empty to keep it.</p>
        ))}
      <button
        type="submit"
        className={styles.primary}
        disabled={busy || name.trim() === "" || keyMissing}
      >
        {stored ? "Save" : "Add"}
      </button>
    </form>
  );
}

/** The host of `baseUrl`. An empty one calls the provider's public API. */
function hostText(baseUrl: string): string {
  if (baseUrl === "") return "public API";
  try {
    return new URL(baseUrl).host;
  } catch {
    return baseUrl;
  }
}
