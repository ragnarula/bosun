import { useState, type FormEvent } from "react";
import { useAccount } from "../account/account";
import type {
  ProviderKeyInfo,
  ProviderKeys,
  SetProviderKeyRequest,
} from "../api/types";
import { duration } from "../data/duration";
import { useNow } from "../data/useNow";
import { useApi, usePlatform } from "../platform/context";
import { RowActions } from "./RowActions";
import styles from "./Setup.module.css";
import { useAction } from "./useAction";

const MINUTE_MS = 60_000;

/** The team's model API keys, one row per provider its models use, with add,
 * replace and remove for an administrator. A key is sent and never shown. */
export function Keys({
  keys,
  reload,
}: {
  keys: ProviderKeys | undefined;
  reload: () => void;
}) {
  const api = useApi();
  const { team } = useAccount();
  const { confirm } = usePlatform();
  const { busy, error, run } = useAction(reload);
  const [editing, setEditing] = useState<string>();
  const now = useNow(MINUTE_MS);
  const admin = team.role === "admin";

  const stored = new Map(keys?.keys.map((key) => [key.provider, key]));
  // A stored key whose provider no model uses any more stays listed, so it
  // can be removed.
  const providers = [
    ...new Set([...(keys?.providers ?? []), ...stored.keys()]),
  ];

  function save(provider: string, label: string, value: string) {
    const action = stored.has(provider) ? "Replace" : "Add";
    return run(`${action} ${provider} key`, () =>
      api.put(`/keys/${encodeURIComponent(provider)}`, {
        label,
        value,
      } satisfies SetProviderKeyRequest),
    );
  }

  return (
    <section aria-labelledby="setup-keys" className={styles.section}>
      <div className={styles.head}>
        <div>
          <h2 id="setup-keys" className={styles.heading}>
            Keys
          </h2>
          <p className={styles.lead}>
            The team's model calls use these keys.
            {!admin && " Only a team administrator can change them."}
          </p>
        </div>
      </div>
      {error && (
        <p role="alert" className={styles.error}>
          {error}
        </p>
      )}
      <ul className={styles.list} aria-label="Keys">
        {keys && providers.length === 0 && (
          <li className={styles.empty}>No models are configured</li>
        )}
        {providers.map((provider) => {
          const key = stored.get(provider);
          return (
            <li key={provider} className={styles.row}>
              <b className={styles.name}>{provider}</b>
              <span className={styles.note}>{keyText(now, key)}</span>
              {admin && key === undefined && (
                <button
                  type="button"
                  className={styles.button}
                  disabled={busy !== undefined}
                  aria-expanded={editing === provider}
                  onClick={() =>
                    setEditing(editing === provider ? undefined : provider)
                  }
                >
                  Add key
                </button>
              )}
              {admin && key !== undefined && (
                <RowActions name={provider}>
                  <button
                    type="button"
                    disabled={busy !== undefined}
                    aria-expanded={editing === provider}
                    onClick={() =>
                      setEditing(editing === provider ? undefined : provider)
                    }
                  >
                    Replace key
                  </button>
                  <button
                    type="button"
                    className={styles.danger}
                    disabled={busy !== undefined}
                    onClick={() => {
                      if (confirm(`Remove the ${provider} key?`)) {
                        void run(`Remove ${provider} key`, () =>
                          api.delete(`/keys/${encodeURIComponent(provider)}`),
                        );
                      }
                    }}
                  >
                    Remove
                  </button>
                </RowActions>
              )}
              {editing === provider && (
                <KeyForm
                  provider={provider}
                  label={key?.label ?? ""}
                  busy={busy !== undefined}
                  onSave={async (label, value) => {
                    if (await save(provider, label, value)) {
                      setEditing(undefined);
                    }
                  }}
                />
              )}
            </li>
          );
        })}
      </ul>
    </section>
  );
}

function keyText(nowMs: number, key: ProviderKeyInfo | undefined): string {
  if (key === undefined) return "No key";
  const name = key.label === "" ? "Key" : key.label;
  if (key.last_used_at_secs == null) return `${name} · not used yet`;
  const minutes = Math.max(
    0,
    Math.floor((nowMs - key.last_used_at_secs * 1000) / MINUTE_MS),
  );
  return `${name} · last used ${duration(minutes)} ago`;
}

function KeyForm({
  provider,
  label: storedLabel,
  busy,
  onSave,
}: {
  provider: string;
  label: string;
  busy: boolean;
  onSave: (label: string, value: string) => void;
}) {
  const [label, setLabel] = useState(storedLabel);
  const [value, setValue] = useState("");

  function submit(event: FormEvent) {
    event.preventDefault();
    onSave(label.trim(), value);
  }

  return (
    <form
      aria-label={`Key for ${provider}`}
      className={`${styles.form} ${styles.rowForm}`}
      onSubmit={submit}
    >
      <label className={styles.field}>
        Label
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
          value={value}
          onChange={(event) => setValue(event.target.value)}
        />
      </label>
      <button
        type="submit"
        className={styles.primary}
        disabled={busy || value.trim() === ""}
      >
        Save
      </button>
    </form>
  );
}
