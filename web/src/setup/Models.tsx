import { useRef, useState, type FormEvent } from "react";
import { useAccount } from "../account/account";
import type {
  ConnectionInfo,
  ProviderKeys,
  SetTeamModelRequest,
  TeamModelSlot,
} from "../api/types";
import { useApi } from "../platform/context";
import { useFocusFirstControl, useFocusOnClose } from "./formFocus";
import { hostText } from "./hostText";
import { Keys } from "./Keys";
import styles from "./Setup.module.css";
import { useAction } from "./useAction";

/** The models agents name, one row per slot: where its calls go now and,
 * for a slot that cannot run, why. An administrator changes where a slot
 * goes, and adds the keys its default needs. */
export function Models({
  slots,
  connections,
  keys,
  reload,
}: {
  slots: TeamModelSlot[] | undefined;
  connections: ConnectionInfo[] | undefined;
  keys: ProviderKeys | undefined;
  reload: () => void;
}) {
  const api = useApi();
  const { team } = useAccount();
  const { busy, error, run } = useAction(reload);
  const [editing, setEditing] = useState<string>();
  const [editingKey, setEditingKey] = useState<string>();
  const admin = team.role === "admin";
  const changeButtons = useRef(new Map<string, HTMLButtonElement>());
  useFocusOnClose(editing, busy !== undefined, (slot) =>
    changeButtons.current.get(slot),
  );

  async function save(slot: TeamModelSlot, choice: SetTeamModelRequest | null) {
    const path = `/models/${encodeURIComponent(slot.slot)}`;
    if (choice === null && !slot.team_model) {
      setEditing(undefined);
      return;
    }
    const saved = await run(`Change ${slot.slot}`, () =>
      choice === null ? api.delete(path) : api.put(path, choice),
    );
    if (saved) setEditing(undefined);
  }

  return (
    <section aria-labelledby="setup-models" className={styles.section}>
      <div className={styles.head}>
        <div>
          <h2 id="setup-models" className={styles.heading}>
            Models
          </h2>
          <p className={styles.lead}>
            Agents name a model. Each model runs on its default, or on a
            connection the team chooses.
            {!admin && " Only a team administrator can change them."}
          </p>
        </div>
      </div>
      {error && (
        <p role="alert" className={styles.error}>
          {error}
        </p>
      )}
      <ul className={styles.list} aria-label="Models">
        {slots?.length === 0 && (
          <li className={styles.empty}>No models are configured</li>
        )}
        {slots?.map((slot) => {
          const provider = slot.default?.provider;
          return (
            <li key={slot.slot} className={styles.row}>
              <b className={styles.name}>{slot.slot}</b>
              {slot.description && (
                <span className={styles.detail}>{slot.description}</span>
              )}
              {slot.state !== "not_set_up" && (
                <span className={styles.note}>{whereText(slot)}</span>
              )}
              {slot.state === "default_without_key" && (
                <p className={styles.rowError}>
                  Cannot run: the team has no {provider} key.
                </p>
              )}
              {slot.state === "not_set_up" && (
                <p className={styles.rowError}>
                  Cannot run: it has no default.{" "}
                  {admin
                    ? "Choose a connection for it."
                    : "Ask a team administrator to choose a connection."}
                </p>
              )}
              {admin && slot.state === "default_without_key" && provider && (
                <button
                  type="button"
                  className={styles.button}
                  disabled={busy !== undefined}
                  onClick={() => setEditingKey(provider)}
                >
                  Add {provider} key
                </button>
              )}
              {admin && (
                <button
                  type="button"
                  ref={(button) => {
                    if (button) changeButtons.current.set(slot.slot, button);
                    else changeButtons.current.delete(slot.slot);
                  }}
                  className={styles.button}
                  disabled={busy !== undefined}
                  aria-expanded={editing === slot.slot}
                  onClick={() =>
                    setEditing(editing === slot.slot ? undefined : slot.slot)
                  }
                >
                  Change
                </button>
              )}
              {editing === slot.slot && (
                <ModelForm
                  slot={slot}
                  connections={connections ?? []}
                  busy={busy !== undefined}
                  onSave={(choice) => void save(slot, choice)}
                />
              )}
            </li>
          );
        })}
      </ul>
      <Keys
        keys={keys}
        reload={reload}
        editing={editingKey}
        onEdit={setEditingKey}
      />
    </section>
  );
}

/** Where `slot`'s calls go now: the team model's name and connection, or
 * the default's name and host. */
function whereText(slot: TeamModelSlot): string {
  if (slot.team_model) {
    return `${slot.team_model.model_name} via ${slot.team_model.connection} · team connection`;
  }
  if (slot.default) {
    const host = hostText(slot.default.base_url, slot.default.provider);
    return `${slot.default.name} at ${host} · default`;
  }
  return "";
}

/** A number field's value: undefined when empty, NaN when not a number. */
function numberOf(text: string): number | undefined {
  return text.trim() === "" ? undefined : Number(text);
}

function priceIsValid(price: number | undefined): boolean {
  return price === undefined || (Number.isFinite(price) && price >= 0);
}

function budgetIsValid(budget: number | undefined): boolean {
  return budget === undefined || (Number.isInteger(budget) && budget > 0);
}

function text(value: number | null | undefined): string {
  return value == null ? "" : String(value);
}

/** The form that sends `slot` to its default, which `onSave` gets as null,
 * or to one of `connections` with a model name and optional prices and
 * budgets. */
function ModelForm({
  slot,
  connections,
  busy,
  onSave,
}: {
  slot: TeamModelSlot;
  connections: ConnectionInfo[];
  busy: boolean;
  onSave: (choice: SetTeamModelRequest | null) => void;
}) {
  const stored = slot.team_model;
  const [useDefault, setUseDefault] = useState(!stored && slot.default != null);
  const [chosen, setConnection] = useState(stored?.connection ?? "");
  const connection = chosen || connections[0]?.name || "";
  const form = useRef<HTMLFormElement>(null);
  useFocusFirstControl(form);
  const [modelName, setModelName] = useState(stored?.model_name ?? "");
  const [inputPrice, setInputPrice] = useState(
    text(stored?.price_input_per_mtok),
  );
  const [outputPrice, setOutputPrice] = useState(
    text(stored?.price_output_per_mtok),
  );
  const [outputBudget, setOutputBudget] = useState(
    text(stored?.max_output_tokens),
  );
  const [thinkingBudget, setThinkingBudget] = useState(
    text(stored?.thinking_budget_tokens),
  );

  const choice: SetTeamModelRequest = {
    connection,
    model_name: modelName.trim(),
    price_input_per_mtok: numberOf(inputPrice),
    price_output_per_mtok: numberOf(outputPrice),
    max_output_tokens: numberOf(outputBudget),
    thinking_budget_tokens: numberOf(thinkingBudget),
  };
  const valid =
    connection !== "" &&
    choice.model_name !== "" &&
    priceIsValid(choice.price_input_per_mtok ?? undefined) &&
    priceIsValid(choice.price_output_per_mtok ?? undefined) &&
    budgetIsValid(choice.max_output_tokens ?? undefined) &&
    budgetIsValid(choice.thinking_budget_tokens ?? undefined);
  const pricesUnknown =
    choice.price_input_per_mtok === undefined ||
    choice.price_output_per_mtok === undefined;

  function submit(event: FormEvent) {
    event.preventDefault();
    onSave(useDefault ? null : choice);
  }

  return (
    <form
      ref={form}
      aria-label={`Model ${slot.slot}`}
      className={`${styles.form} ${styles.rowForm}`}
      onSubmit={submit}
    >
      {slot.default && (
        <div role="group" aria-label="Where" className={styles.segments}>
          <button
            type="button"
            aria-pressed={useDefault}
            onClick={() => setUseDefault(true)}
          >
            Use the default
          </button>
          <button
            type="button"
            aria-pressed={!useDefault}
            onClick={() => setUseDefault(false)}
          >
            Use a connection
          </button>
        </div>
      )}
      {!useDefault && connections.length === 0 && (
        <p className={styles.note}>Add a connection under Connections first.</p>
      )}
      {!useDefault && connections.length > 0 && (
        <>
          <div role="group" aria-label="Connection" className={styles.segments}>
            {connections.map((each) => (
              <button
                key={each.name}
                type="button"
                aria-pressed={connection === each.name}
                onClick={() => setConnection(each.name)}
              >
                {each.name}
              </button>
            ))}
          </div>
          <label className={styles.field}>
            Model name
            <input
              type="text"
              autoComplete="off"
              spellCheck={false}
              value={modelName}
              onChange={(event) => setModelName(event.target.value)}
            />
          </label>
          <label className={styles.field}>
            Input price, $ per million tokens (optional)
            <input
              type="number"
              inputMode="decimal"
              min={0}
              step="any"
              value={inputPrice}
              onChange={(event) => setInputPrice(event.target.value)}
            />
          </label>
          <label className={styles.field}>
            Output price, $ per million tokens (optional)
            <input
              type="number"
              inputMode="decimal"
              min={0}
              step="any"
              value={outputPrice}
              onChange={(event) => setOutputPrice(event.target.value)}
            />
          </label>
          {pricesUnknown && (
            <p className={styles.note}>
              Without both prices, the cost of these calls shows as unknown.
            </p>
          )}
          <label className={styles.field}>
            Output token budget (optional)
            <input
              type="number"
              inputMode="numeric"
              min={1}
              step={1}
              value={outputBudget}
              onChange={(event) => setOutputBudget(event.target.value)}
            />
          </label>
          <label className={styles.field}>
            Thinking token budget (optional)
            <input
              type="number"
              inputMode="numeric"
              min={1}
              step={1}
              value={thinkingBudget}
              onChange={(event) => setThinkingBudget(event.target.value)}
            />
          </label>
        </>
      )}
      <button
        type="submit"
        className={styles.primary}
        disabled={busy || (!useDefault && !valid)}
      >
        Save
      </button>
      {!slot.default && stored && (
        <>
          <p className={styles.note}>
            Without the mapping, {slot.slot} has no default and does not run.
          </p>
          <button
            type="button"
            className={styles.button}
            disabled={busy}
            onClick={() => onSave(null)}
          >
            Remove the mapping
          </button>
        </>
      )}
    </form>
  );
}
