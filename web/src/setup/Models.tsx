import { useRef, useState, type FormEvent } from "react";
import { useAccount } from "../account/account";
import type {
  ConnectionInfo,
  SetTeamModelRequest,
  TeamModelSlot,
} from "../api/types";
import { useApi } from "../platform/context";
import { CONNECTIONS } from "./fixedInSetup";
import { useFocusFirstControl, useFocusOnClose } from "./formFocus";
import styles from "./Setup.module.css";
import { SectionLink } from "./SetupLink";
import { useAction } from "./useAction";

/** The models agents name, one row per slot: where its calls go, or that it
 * cannot run. An administrator changes where a slot goes. */
export function Models({
  slots,
  connections,
  reload,
}: {
  slots: TeamModelSlot[] | undefined;
  connections: ConnectionInfo[] | undefined;
  reload: () => void;
}) {
  const api = useApi();
  const { team } = useAccount();
  const { busy, error, run } = useAction(reload);
  const [editing, setEditing] = useState<string>();
  const admin = team.role === "admin";
  const changeButtons = useRef(new Map<string, HTMLButtonElement>());
  useFocusOnClose(editing, busy !== undefined, (slot) =>
    changeButtons.current.get(slot),
  );

  async function save(slot: TeamModelSlot, choice: SetTeamModelRequest | null) {
    const path = `/models/${encodeURIComponent(slot.slot)}`;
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
            Agents name a model. Each model runs on a connection the team
            chooses.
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
        {slots?.map((slot) => (
          <li key={slot.slot} className={styles.row}>
            <b className={styles.name}>{slot.slot}</b>
            {slot.description && (
              <span className={styles.detail}>{slot.description}</span>
            )}
            {slot.team_model && (
              <span className={styles.note}>
                {slot.team_model.model_name} via {slot.team_model.connection}
              </span>
            )}
            {slot.state === "not_set_up" && (
              <p className={styles.rowError}>
                Cannot run: it has no connection.{" "}
                {admin
                  ? "Choose a connection for it."
                  : "Ask a team administrator to choose a connection."}
              </p>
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
        ))}
      </ul>
    </section>
  );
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

type Effort = NonNullable<SetTeamModelRequest["reasoning_effort"]>;

/** The efforts a team may send, with their labels. Default sends none, so the
 * provider's own default applies. */
const EFFORTS: [Effort | undefined, string][] = [
  [undefined, "Default"],
  ["none", "None"],
  ["low", "Low"],
  ["high", "High"],
  ["max", "Max"],
];

/** The form that sends `slot` to one of `connections` with a model name and
 * optional prices and budgets, or removes its mapping, which `onSave` gets
 * as null. */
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
  const [effort, setEffort] = useState<Effort | undefined>(
    stored?.reasoning_effort ?? undefined,
  );
  // Only the OpenAI API reads an effort: on Anthropic the thinking budget
  // sets how much the model thinks.
  const takesEffort =
    connections.find((each) => each.name === connection)?.kind === "openai";

  const choice: SetTeamModelRequest = {
    connection,
    model_name: modelName.trim(),
    price_input_per_mtok: numberOf(inputPrice),
    price_output_per_mtok: numberOf(outputPrice),
    max_output_tokens: numberOf(outputBudget),
    thinking_budget_tokens: numberOf(thinkingBudget),
    reasoning_effort: takesEffort ? effort : undefined,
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
    onSave(choice);
  }

  return (
    <form
      ref={form}
      aria-label={`Model ${slot.slot}`}
      className={`${styles.form} ${styles.rowForm}`}
      onSubmit={submit}
    >
      {connections.length === 0 && (
        <p className={styles.note}>
          Add a connection under Connections first.
          <SectionLink section={CONNECTIONS} />
        </p>
      )}
      {connections.length > 0 && (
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
          {takesEffort && (
            <>
              <div
                role="group"
                aria-label="Reasoning effort"
                className={styles.segments}
              >
                {EFFORTS.map(([value, label]) => (
                  <button
                    key={label}
                    type="button"
                    aria-pressed={effort === value}
                    onClick={() => setEffort(value)}
                  >
                    {label}
                  </button>
                ))}
              </div>
              <p className={styles.note}>
                Reasoning effort. Default leaves it to the provider, which
                refuses an effort its model does not take.
              </p>
            </>
          )}
        </>
      )}
      <button
        type="submit"
        className={styles.primary}
        disabled={busy || !valid}
      >
        Save
      </button>
      {stored && (
        <>
          <p className={styles.note}>
            Without the mapping, {slot.slot} does not run.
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
