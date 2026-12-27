import { useState, type FormEvent } from "react";
import type {
  ApiTokenSummary,
  CreateApiTokenRequest,
  NewApiToken,
} from "../api/types";
import { ago } from "../data/duration";
import { useNow } from "../data/useNow";
import { useApi, usePlatform } from "../platform/context";
import { RowActions } from "./RowActions";
import styles from "./Setup.module.css";
import { useAction } from "./useAction";

const MINUTE_MS = 60_000;
const DAY_SECS = 24 * 60 * 60;
// The control plane's rules for a token, checked here so the reader cannot
// send what it refuses.
const MAX_NAME_CHARS = 100;
const MAX_DAYS = 365;
const DEFAULT_DAYS = 90;

/** The API tokens the reader can see: their own, or every token of the team
 * for an admin. A new token is shown once. */
export function ApiTokens({
  tokens,
  reload,
}: {
  tokens: ApiTokenSummary[] | undefined;
  reload: () => void;
}) {
  const api = useApi();
  const { confirm } = usePlatform();
  const { busy, error, run } = useAction(reload);
  const [making, setMaking] = useState(false);
  const [made, setMade] = useState<NewApiToken>();
  const now = useNow(MINUTE_MS);

  async function make(name: string, days: number) {
    const done = await run(`Make ${name}`, async () =>
      setMade(
        await api.post<NewApiToken>("/api-tokens", {
          name,
          days,
        } satisfies CreateApiTokenRequest),
      ),
    );
    if (done) setMaking(false);
  }

  return (
    <section aria-labelledby="setup-api-tokens" className={styles.section}>
      <div className={styles.head}>
        <div>
          <h2 id="setup-api-tokens" className={styles.heading}>
            API tokens
          </h2>
          <p className={styles.lead}>
            A program sends a token as <code>Authorization: Bearer</code> to use
            this team as you. A token cannot make or see tokens.
          </p>
        </div>
        {made === undefined && (
          <button
            type="button"
            className={styles.button}
            aria-expanded={making}
            onClick={() => setMaking(!making)}
          >
            Make token
          </button>
        )}
      </div>
      {making && (
        <MakeToken
          busy={busy !== undefined}
          onMake={(n, d) => void make(n, d)}
        />
      )}
      {error && (
        <p role="alert" className={styles.error}>
          {error}
        </p>
      )}
      {made && (
        <div role="region" aria-label="New token" className={styles.form}>
          <span className={styles.lead}>
            Copy the token now. It is shown only once.
          </span>
          <code className={styles.mono}>{made.token}</code>
          <button
            type="button"
            className={styles.button}
            onClick={() => setMade(undefined)}
          >
            Done
          </button>
        </div>
      )}
      <ul className={styles.list} aria-label="API tokens">
        {tokens?.length === 0 && (
          <li className={styles.empty}>No tokens yet</li>
        )}
        {tokens?.map((token) => (
          <li key={token.id} className={styles.row}>
            <b className={styles.name}>{token.name}</b>
            {!token.mine && (
              <span className={styles.detail}>{token.user_id}</span>
            )}
            <span className={styles.note}>{usageText(now, token)}</span>
            <RowActions name={token.name}>
              <button
                type="button"
                className={styles.danger}
                disabled={busy !== undefined}
                onClick={() => {
                  if (
                    confirm(
                      `Delete token ${token.name}? Programs that use it stop working.`,
                    )
                  ) {
                    void run(`Delete ${token.name}`, () =>
                      api.delete(`/api-tokens/${encodeURIComponent(token.id)}`),
                    );
                  }
                }}
              >
                Delete
              </button>
            </RowActions>
          </li>
        ))}
      </ul>
    </section>
  );
}

function usageText(nowMs: number, token: ApiTokenSummary): string {
  const used =
    token.last_used_at_secs == null
      ? "Not used yet"
      : `Used ${ago(nowMs - token.last_used_at_secs * 1000)}`;
  const leftSecs = token.expires_at_secs - nowMs / 1000;
  if (leftSecs <= 0) return `${used} · Expired`;
  const days = Math.ceil(leftSecs / DAY_SECS);
  return `${used} · Expires in ${days === 1 ? "1 day" : `${days} days`}`;
}

function MakeToken({
  busy,
  onMake,
}: {
  busy: boolean;
  onMake: (name: string, days: number) => void;
}) {
  const [name, setName] = useState("");
  const [days, setDays] = useState(String(DEFAULT_DAYS));
  const trimmed = name.trim();
  const dayCount = Number(days);
  const valid =
    trimmed.length > 0 &&
    [...trimmed].length <= MAX_NAME_CHARS &&
    Number.isInteger(dayCount) &&
    dayCount >= 1 &&
    dayCount <= MAX_DAYS;

  function submit(event: FormEvent) {
    event.preventDefault();
    onMake(trimmed, dayCount);
  }

  return (
    <form aria-label="Make a token" className={styles.form} onSubmit={submit}>
      <label className={styles.field}>
        Name
        <input
          type="text"
          autoComplete="off"
          placeholder="CI"
          value={name}
          onChange={(event) => setName(event.target.value)}
        />
      </label>
      <label className={styles.field}>
        Days valid
        <input
          type="number"
          inputMode="numeric"
          min={1}
          max={MAX_DAYS}
          value={days}
          onChange={(event) => setDays(event.target.value)}
        />
      </label>
      <button
        type="submit"
        className={styles.primary}
        disabled={busy || !valid}
      >
        Make
      </button>
    </form>
  );
}
