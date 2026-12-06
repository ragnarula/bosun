import { useState, type FormEvent } from "react";
import { useAccount } from "../account/account";
import type {
  ProviderKeyInfo,
  ProviderKeys,
  SetProviderKeyRequest,
} from "../api/types";
import { useNow } from "../data/useNow";
import { useApi, usePlatform } from "../platform/context";
import { lastUsedText, MINUTE_MS } from "./lastUsed";
import { RowActions } from "./RowActions";
import styles from "./Setup.module.css";
import { useAction } from "./useAction";

/** The team's keys for the operator's defaults, one row per provider the
 * defaults use, with add, replace and remove for an administrator. A key is
 * sent and never shown. `editing` names the provider whose form is open. */
export function Keys({
  keys,
  reload,
  editing,
  onEdit,
}: {
  keys: ProviderKeys | undefined;
  reload: () => void;
  editing: string | undefined;
  onEdit: (provider: string | undefined) => void;
}) {
  const api = useApi();
  const { team } = useAccount();
  const { confirm } = usePlatform();
  const { busy, error, run } = useAction(reload);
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
      <div>
        <h3 id="setup-keys" className={styles.subheading}>
          Keys for the defaults
        </h3>
        <p className={styles.lead}>
          A model on its default uses the team's key for the default's provider.
        </p>
      </div>
      {error && (
        <p role="alert" className={styles.error}>
          {error}
        </p>
      )}
      <ul className={styles.list} aria-label="Keys for the defaults">
        {keys && providers.length === 0 && (
          <li className={styles.empty}>No model has a default</li>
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
                    onEdit(editing === provider ? undefined : provider)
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
                      onEdit(editing === provider ? undefined : provider)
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
                      onEdit(undefined);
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
  return `${name} · ${lastUsedText(nowMs, key.last_used_at_secs)}`;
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
        {/* The form opens on a press of Add key, here or on a model's row
            further up, so the field takes the focus to bring it into view. */}
        <input
          type="password"
          autoComplete="new-password"
          autoFocus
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
