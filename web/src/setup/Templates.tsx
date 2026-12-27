import { useEffect, useRef, useState, type FormEvent } from "react";
import { useAccount } from "../account/account";
import type {
  Isolation,
  JobStatus,
  SandboxTemplate,
  SandboxWithJobs,
  SaveTemplateRequest,
  TemplateCheck,
  TemplateSummary,
} from "../api/types";
import { useApi, usePlatform } from "../platform/context";
import { failureText } from "../session/actions";
import { useFocusFirstControl, useFocusOnClose } from "./formFocus";
import { RowActions } from "./RowActions";
import styles from "./Setup.module.css";
import { useAction } from "./useAction";

// The control plane's rule for a template's name and for each label,
// checked here so the reader cannot send what it refuses.
const NAME_PATTERN = /^[A-Za-z0-9._-]{1,64}$/;
// A provisioner checks a new version within seconds, and a trial makes and
// removes a sandbox within a few minutes.
const CHECKS_POLL_MS = 5_000;
const TRIAL_POLL_MS = 3_000;

const ISOLATIONS: [Isolation, string][] = [
  ["process", "Process"],
  ["container", "Container"],
  ["vm", "VM"],
];

const CHECK_WORDS: Record<JobStatus, string> = {
  queued: "checking",
  running: "checking",
  succeeded: "passed",
  failed: "failed",
};

function isolationText(isolation: Isolation): string {
  return ISOLATIONS.find(([value]) => value === isolation)?.[1] ?? isolation;
}

/** The labels in `text`, split at commas, without blanks. */
function labelsOf(text: string): string[] {
  return text
    .split(",")
    .map((label) => label.trim())
    .filter((label) => label !== "");
}

function checking(check: TemplateCheck): boolean {
  return check.status === "queued" || check.status === "running";
}

/** The team's sandbox templates, the newest version of each, with the
 * provisioners' checks of it and its newest trial. An administrator adds,
 * edits, tries and removes them, and each save makes a new version. */
export function Templates({
  templates,
  reload,
}: {
  templates: TemplateSummary[] | undefined;
  reload: () => void;
}) {
  const api = useApi();
  const { team } = useAccount();
  const { confirm } = usePlatform();
  const { busy, error, run } = useAction(reload);
  // A save's failure shows under its form; any other shows at the top.
  const [lastAction, setLastAction] = useState<"save" | "remove">();
  const [adding, setAdding] = useState(false);
  const [editing, setEditing] = useState<string>();
  const [saved, setSaved] = useState<string>();
  const admin = team.role === "admin";
  const addButton = useRef<HTMLButtonElement>(null);
  const rows = useRef(new Map<string, HTMLLIElement>());
  useFocusOnClose(
    adding ? "" : undefined,
    busy !== undefined,
    () => addButton.current,
  );
  // The row's first button is its ⋯, which held the Edit action.
  useFocusOnClose(editing, busy !== undefined, (name) =>
    rows.current.get(name)?.querySelector("button"),
  );
  // Reads the checks again soon while a provisioner has one in hand.
  const anyChecking =
    templates?.some((template) => template.checks.some(checking)) ?? false;
  useEffect(() => {
    if (!anyChecking) return;
    const timer = setTimeout(reload, CHECKS_POLL_MS);
    return () => clearTimeout(timer);
  }, [anyChecking, templates, reload]);
  const saveError = lastAction === "save" ? error : undefined;

  async function save(action: string, name: string, body: SaveTemplateRequest) {
    setSaved(undefined);
    setLastAction("save");
    let template: SandboxTemplate | undefined;
    const done = await run(`${action} ${name}`, async () => {
      template = await api.put<SandboxTemplate>(
        `/templates/${encodeURIComponent(name)}`,
        body,
      );
    });
    if (done && template) {
      setSaved(`Saved ${template.name} as version ${template.version}`);
    }
    return done;
  }

  function remove(name: string) {
    if (!confirm(`Remove template ${name} and all its versions?`)) return;
    setSaved(undefined);
    setLastAction("remove");
    void run(`Remove ${name}`, () =>
      api.delete(`/templates/${encodeURIComponent(name)}`),
    );
  }

  return (
    <section aria-labelledby="setup-templates" className={styles.section}>
      <div className={styles.head}>
        <div>
          <h2 id="setup-templates" className={styles.heading}>
            Templates
          </h2>
          <p className={styles.lead}>
            A session that starts without a machine makes a sandbox from a
            template when it needs one. A provisioner runs the template with
            OpenTofu.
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
            Add template
          </button>
        )}
      </div>
      {adding && (
        <TemplateForm
          busy={busy !== undefined}
          error={saveError}
          onSave={async (name, body) => {
            if (await save("Add", name, body)) setAdding(false);
          }}
        />
      )}
      {error && lastAction !== "save" && (
        <p role="alert" className={styles.error}>
          {error}
        </p>
      )}
      {saved && (
        <p role="status" className={styles.note}>
          {saved}
        </p>
      )}
      <ul className={styles.list} aria-label="Templates">
        {templates?.length === 0 && (
          <li className={styles.empty}>No templates yet</li>
        )}
        {templates?.map((template) => (
          <li
            key={template.name}
            ref={(row) => {
              if (row) rows.current.set(template.name, row);
              else rows.current.delete(template.name);
            }}
            className={styles.row}
          >
            <b className={styles.name}>{template.name}</b>
            <span className={styles.note}>
              {`v${template.version} · ${isolationText(template.isolation)}`}
              {template.labels.length > 0 && ` · ${template.labels.join(", ")}`}
            </span>
            {admin && (
              <RowActions name={template.name}>
                <button
                  type="button"
                  disabled={busy !== undefined}
                  onClick={() => setEditing(template.name)}
                >
                  Edit
                </button>
                <button
                  type="button"
                  className={styles.danger}
                  disabled={busy !== undefined}
                  onClick={() => remove(template.name)}
                >
                  Remove
                </button>
              </RowActions>
            )}
            <span className={styles.wide}>{template.description}</span>
            <Checks template={template} />
            <Trial name={template.name} admin={admin} />
            {editing === template.name && (
              <TemplateForm
                template={template}
                busy={busy !== undefined}
                error={saveError}
                onSave={async (name, body) => {
                  if (await save("Save", name, body)) setEditing(undefined);
                }}
              />
            )}
          </li>
        ))}
      </ul>
    </section>
  );
}

/** Each provisioner's `tofu validate` of the template's newest version, with
 * the output of a failed one on demand. */
function Checks({ template }: { template: TemplateSummary }) {
  if (template.checks.length === 0) {
    return (
      <p className={styles.wideNote}>
        Not checked yet: no provisioner with the template&apos;s labels has
        checked it.
      </p>
    );
  }
  return (
    <ul className={styles.checks} aria-label={`Checks of ${template.name}`}>
      {template.checks.map((check) => (
        <li key={check.provisioner} className={styles.check}>
          <span>
            <b>{check.provisioner}</b> {CHECK_WORDS[check.status]}
          </span>
          {check.status === "failed" && (
            <Output label="output" text={check.log} />
          )}
        </li>
      ))}
    </ul>
  );
}

/** A Show button that opens `text` below it, in a monospace font. */
function Output({ label, text }: { label: string; text: string }) {
  const [shown, setShown] = useState(false);
  return (
    <>
      <button
        type="button"
        className={styles.small}
        aria-expanded={shown}
        onClick={() => setShown(!shown)}
      >
        {shown ? `Hide ${label}` : `Show ${label}`}
      </button>
      {shown && (
        <pre className={styles.output} aria-label={label}>
          {text}
        </pre>
      )}
    </>
  );
}

function trialRunning(trial: SandboxWithJobs): boolean {
  return trial.status === "provisioning" || trial.status === "ready";
}

/** How the trial went: trying while the sandbox is on its way up or up,
 * passed once it joined and is being removed, failed otherwise. */
function trialText(trial: SandboxWithJobs): string {
  if (trialRunning(trial)) return "trying…";
  if (trial.status !== "failed" && trial.ready_at_secs != null) {
    return "passed";
  }
  return `failed: ${trial.error || "the sandbox did not join the team"}`;
}

/** The newest trial of template `name`, read again every few seconds while
 * it runs. */
function useNewestTrial(name: string) {
  const api = useApi();
  const [trial, setTrial] = useState<SandboxWithJobs>();
  const [reads, setReads] = useState(0);
  const path = `/templates/${encodeURIComponent(name)}/trials`;

  useEffect(() => {
    let stopped = false;
    api.get<SandboxWithJobs[]>(path).then(
      (trials) => {
        // A trial started meanwhile is newer than this read.
        const newest = Array.isArray(trials) ? trials[0] : undefined;
        if (!stopped && newest) setTrial((old) => old ?? newest);
      },
      () => {},
    );
    return () => {
      stopped = true;
    };
  }, [api, path]);

  const running = trial !== undefined && trialRunning(trial);
  useEffect(() => {
    if (!running) return;
    let stopped = false;
    const timer = setTimeout(() => {
      api.get<SandboxWithJobs[]>(path).then(
        (trials) => {
          if (stopped) return;
          if (Array.isArray(trials) && trials[0]) setTrial(trials[0]);
          setReads((old) => old + 1);
        },
        () => {
          if (!stopped) setReads((old) => old + 1);
        },
      );
    }, TRIAL_POLL_MS);
    return () => {
      stopped = true;
      clearTimeout(timer);
    };
  }, [api, path, running, reads]);

  return { trial, setTrial };
}

/** The newest trial of template `name`, and for an administrator a Try it
 * button that makes a sandbox from the template and removes it once it
 * joins the team. */
function Trial({ name, admin }: { name: string; admin: boolean }) {
  const api = useApi();
  const { trial, setTrial } = useNewestTrial(name);
  const [starting, setStarting] = useState(false);
  const [error, setError] = useState<string>();
  const running = trial !== undefined && trialRunning(trial);
  const log = trial?.jobs.at(-1)?.log ?? "";

  async function tryIt() {
    setStarting(true);
    setError(undefined);
    try {
      setTrial(
        await api.post<SandboxWithJobs>(
          `/templates/${encodeURIComponent(name)}/trials`,
        ),
      );
    } catch (failure) {
      setError(`Try ${name} failed: ${failureText(failure)}`);
    } finally {
      setStarting(false);
    }
  }

  if (!trial && !admin) return null;
  return (
    <div className={styles.check} role="group" aria-label={`Trial of ${name}`}>
      {trial && (
        <span>
          <b>Trial v{trial.template_version}</b> {trialText(trial)}
        </span>
      )}
      {trial && log !== "" && <Output label="log" text={log} />}
      {admin && (
        <button
          type="button"
          className={styles.small}
          disabled={starting || running}
          onClick={() => void tryIt()}
        >
          Try it
        </button>
      )}
      {error && (
        <p role="alert" className={styles.rowError}>
          {error}
        </p>
      )}
    </div>
  );
}

/** The form that adds a template, or saves the next version of `template`.
 * A new template also takes a name. The control plane checks the module
 * when it saves, so a refusal shows under the form. */
function TemplateForm({
  template,
  busy,
  error,
  onSave,
}: {
  template?: SandboxTemplate;
  busy: boolean;
  /** Why the last save of this form failed. */
  error: string | undefined;
  onSave: (name: string, body: SaveTemplateRequest) => void;
}) {
  const form = useRef<HTMLFormElement>(null);
  useFocusFirstControl(form);
  const [name, setName] = useState(template?.name ?? "");
  const [description, setDescription] = useState(template?.description ?? "");
  const [isolation, setIsolation] = useState<Isolation>(
    template?.isolation ?? "container",
  );
  const [labels, setLabels] = useState(template?.labels.join(", ") ?? "");
  const [mainTf, setMainTf] = useState(template?.main_tf ?? "");

  const body: SaveTemplateRequest = {
    description: description.trim(),
    isolation,
    labels: labelsOf(labels),
    main_tf: mainTf,
  };
  const valid =
    NAME_PATTERN.test(name) &&
    body.description !== "" &&
    mainTf.trim() !== "" &&
    (body.labels ?? []).every((label) => NAME_PATTERN.test(label));

  function submit(event: FormEvent) {
    event.preventDefault();
    onSave(name, body);
  }

  return (
    <form
      ref={form}
      aria-label={template ? `Edit ${template.name}` : "Add a template"}
      className={`${styles.form} ${template ? styles.rowForm : ""}`}
      onSubmit={submit}
    >
      {!template && (
        <label className={styles.field}>
          Name
          <input
            type="text"
            autoCapitalize="off"
            autoComplete="off"
            spellCheck={false}
            value={name}
            onChange={(event) => setName(event.target.value.trim())}
          />
        </label>
      )}
      <label className={styles.field}>
        Description
        <input
          type="text"
          autoComplete="off"
          value={description}
          onChange={(event) => setDescription(event.target.value)}
        />
      </label>
      <div role="group" aria-label="Isolation" className={styles.segments}>
        {ISOLATIONS.map(([value, label]) => (
          <button
            key={value}
            type="button"
            aria-pressed={isolation === value}
            onClick={() => setIsolation(value)}
          >
            {label}
          </button>
        ))}
      </div>
      <label className={styles.field}>
        Labels, separated by commas (optional)
        <input
          type="text"
          autoCapitalize="off"
          autoComplete="off"
          spellCheck={false}
          value={labels}
          onChange={(event) => setLabels(event.target.value)}
        />
      </label>
      <p className={styles.note}>
        Only a provisioner with every label runs the template.
      </p>
      <label className={styles.field}>
        main.tf
        <textarea
          rows={12}
          autoCapitalize="off"
          autoComplete="off"
          spellCheck={false}
          value={mainTf}
          onChange={(event) => setMainTf(event.target.value)}
        />
      </label>
      <button
        type="submit"
        className={styles.primary}
        disabled={busy || !valid}
      >
        {template ? "Save version" : "Add"}
      </button>
      {error && (
        <p role="alert" className={styles.error}>
          {error}
        </p>
      )}
    </form>
  );
}
