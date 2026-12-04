import { useState, type FormEvent } from "react";
import type { SecretInfo, SetSecretRequest } from "../api/types";
import { duration } from "../data/duration";
import { useNow } from "../data/useNow";
import { useApi, usePlatform } from "../platform/context";
import { count } from "../session/threadBlocks";
import { RowActions } from "./RowActions";
import styles from "./Setup.module.css";
import { useAction } from "./useAction";

const MINUTE_MS = 60_000;
// The control plane's rules for a name and a value, checked here so the
// reader cannot send what it refuses.
const NAME_PATTERN = /^[A-Z][A-Z0-9_]{0,63}$/;
const MIN_VALUE_CHARS = 8;

function valueIsValid(value: string): boolean {
  return [...value].length >= MIN_VALUE_CHARS;
}

/** The secrets agents use by name, with add, replace and remove. A value is
 * sent and never shown. */
export function Secrets({
  secrets,
  reload,
}: {
  secrets: SecretInfo[] | undefined;
  reload: () => void;
}) {
  const api = useApi();
  const { confirm } = usePlatform();
  const { busy, error, run } = useAction(reload);
  const [adding, setAdding] = useState(false);
  const [replacing, setReplacing] = useState<string>();
  const now = useNow(MINUTE_MS);

  function save(action: string, name: string, value: string) {
    return run(`${action} ${name}`, () =>
      api.put(`/secrets/${encodeURIComponent(name)}`, {
        value,
      } satisfies SetSecretRequest),
    );
  }

  return (
    <section aria-labelledby="setup-secrets" className={styles.section}>
      <div className={styles.head}>
        <div>
          <h2 id="setup-secrets" className={styles.heading}>
            Secrets
          </h2>
          <p className={styles.lead}>
            Agents ask for a secret by name. Bosun puts in the value when a
            command runs. No agent sees the value.
          </p>
        </div>
        <button
          type="button"
          className={styles.button}
          aria-expanded={adding}
          onClick={() => setAdding(!adding)}
        >
          Add secret
        </button>
      </div>
      {adding && (
        <AddSecret
          busy={busy !== undefined}
          onAdd={async (name, value) => {
            if (await save("Add", name, value)) setAdding(false);
          }}
        />
      )}
      {error && (
        <p role="alert" className={styles.error}>
          {error}
        </p>
      )}
      <ul className={styles.list} aria-label="Secrets">
        {secrets?.length === 0 && (
          <li className={styles.empty}>No secrets yet</li>
        )}
        {secrets?.map((secret) => (
          <li key={secret.name} className={styles.row}>
            <b className={styles.name}>{secret.name}</b>
            <span className={styles.note}>{usageText(now, secret)}</span>
            <RowActions name={secret.name}>
              <button
                type="button"
                disabled={busy !== undefined}
                onClick={() => setReplacing(secret.name)}
              >
                Replace value
              </button>
              <button
                type="button"
                className={styles.danger}
                disabled={busy !== undefined}
                onClick={() => {
                  if (confirm(`Remove secret ${secret.name}?`)) {
                    void run(`Remove ${secret.name}`, () =>
                      api.delete(`/secrets/${encodeURIComponent(secret.name)}`),
                    );
                  }
                }}
              >
                Remove
              </button>
            </RowActions>
            {replacing === secret.name && (
              <ReplaceSecret
                name={secret.name}
                busy={busy !== undefined}
                onSave={async (value) => {
                  if (await save("Replace", secret.name, value)) {
                    setReplacing(undefined);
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

function usageText(nowMs: number, secret: SecretInfo): string {
  if (secret.uses === 0 || secret.last_used_at_secs == null) {
    return "Not used yet";
  }
  const minutes = Math.max(
    0,
    Math.floor((nowMs - secret.last_used_at_secs * 1000) / MINUTE_MS),
  );
  return `Used ${count(secret.uses, "time")} · last ${duration(minutes)} ago`;
}

function AddSecret({
  busy,
  onAdd,
}: {
  busy: boolean;
  onAdd: (name: string, value: string) => void;
}) {
  const [name, setName] = useState("");
  const [value, setValue] = useState("");

  function submit(event: FormEvent) {
    event.preventDefault();
    onAdd(name, value);
  }

  return (
    <form aria-label="Add a secret" className={styles.form} onSubmit={submit}>
      <label className={styles.field}>
        Name
        <input
          type="text"
          autoCapitalize="characters"
          autoComplete="off"
          spellCheck={false}
          value={name}
          onChange={(event) => setName(event.target.value.toUpperCase())}
        />
      </label>
      <label className={styles.field}>
        Value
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
        disabled={busy || !NAME_PATTERN.test(name) || !valueIsValid(value)}
      >
        Add
      </button>
    </form>
  );
}

function ReplaceSecret({
  name,
  busy,
  onSave,
}: {
  name: string;
  busy: boolean;
  onSave: (value: string) => void;
}) {
  const [value, setValue] = useState("");

  function submit(event: FormEvent) {
    event.preventDefault();
    onSave(value);
  }

  return (
    <form
      aria-label={`Replace ${name}`}
      className={`${styles.form} ${styles.rowForm}`}
      onSubmit={submit}
    >
      <label className={styles.field}>
        New value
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
        disabled={busy || !valueIsValid(value)}
      >
        Save
      </button>
    </form>
  );
}
