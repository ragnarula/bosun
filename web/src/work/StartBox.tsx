import { useAccount, usePaths } from "../account/account";
import {
  useEffect,
  useId,
  useRef,
  useState,
  type FormEvent,
  type KeyboardEvent,
  type ReactNode,
} from "react";
import { useNavigate } from "react-router";
import { ApiError } from "../api/client";
import type { CreateSessionRequest, NodeHealth, Session } from "../api/types";
import { useMcpServers, usePersonas, useTemplates } from "../data/queries";
import { useApi, usePlatform } from "../platform/context";
import { SetupLink } from "../setup/SetupLink";
import { FolderBrowser } from "./FolderBrowser";
import styles from "./StartBox.module.css";
import {
  loadChoices,
  runsSessions,
  saveChoices,
  sourceName,
  sourceText,
  toSessionSource,
  withRecent,
  type Source,
  type StartChoices,
} from "./startChoices";

type Panel = "source" | "machine" | "agent" | "mcp";

const ANY_MACHINE = "Any free machine";
const SANDBOX = "Sandbox (provisioned when needed)";
const FOLDER_NOTE = "A folder is on one machine. Choose a machine first.";

/** The goal and the choices a new session starts with. The choices are kept
 * between visits, and a successful start opens the new session. */
export function StartBox({ nodes }: { nodes: NodeHealth[] | undefined }) {
  const paths = usePaths();
  const { team } = useAccount();
  const { storage } = usePlatform();
  const api = useApi();
  const navigate = useNavigate();
  const { data: personas } = usePersonas();
  const { data: servers } = useMcpServers();
  const { data: templates } = useTemplates();
  const [choices, setChoices] = useState(() => loadChoices(storage, team.id));
  const [goal, setGoal] = useState("");
  const [panel, setPanel] = useState<Panel | null>(null);
  const [error, setError] = useState<{ message: string; code?: string }>();
  const [starting, setStarting] = useState(false);

  // A stored choice counts only while the machine, agent or server it names
  // is still offered. `machine` is undefined for any free machine and for a
  // sandbox, which the team offers while it has a template.
  const upNodes = nodes?.filter((node) => node.up && runsSessions(node)) ?? [];
  const chosen = choices.machine;
  const sandboxOffered = (templates?.length ?? 0) > 0;
  const sandbox = chosen?.kind === "sandbox" && sandboxOffered;
  const machine =
    chosen?.kind === "node" && upNodes.some((node) => node.name === chosen.name)
      ? chosen.name
      : undefined;
  const persona = personas?.some((p) => p.name === choices.persona)
    ? choices.persona
    : personas?.find((p) => p.default)?.name;
  const enabled = servers?.filter((server) => server.enabled) ?? [];
  const mcp = choices.mcp.filter((name) =>
    enabled.some((server) => server.name === name),
  );
  const source =
    choices.source?.kind === "folder" && choices.source.node !== machine
      ? undefined
      : choices.source;
  const recent = choices.recent.filter(
    (old) =>
      old.kind === "repo" || upNodes.some((node) => node.name === old.node),
  );
  // Until both lists load, the persona and the MCP selection are unknown,
  // and a start would send and store them empty.
  // A sandbox needs a repository to clone, and a stored sandbox choice
  // waits for the templates, so a start does not fall back to a machine.
  const ready =
    goal.trim() !== "" &&
    !!source &&
    (sandbox ? source.kind === "repo" : upNodes.length > 0) &&
    (chosen?.kind !== "sandbox" || templates !== undefined) &&
    personas !== undefined &&
    servers !== undefined;
  const panelId = useId();
  const chipId = (which: Panel) => `${panelId}-${which}`;

  function choose(patch: Partial<StartChoices>) {
    const next = { ...choices, ...patch };
    setChoices(next);
    saveChoices(storage, team.id, next);
  }

  function chooseSource(chosen: Source) {
    choose(
      chosen.kind === "folder"
        ? { source: chosen, machine: { kind: "node", name: chosen.node } }
        : { source: chosen },
    );
    closePanel();
  }

  function closePanel() {
    if (panel === null) return;
    setPanel(null);
    document.getElementById(chipId(panel))?.focus();
  }

  function toggle(which: Panel) {
    if (panel === which) closePanel();
    else setPanel(which);
  }

  function chip(which: Panel) {
    return {
      open: panel === which,
      controls: panelId,
      id: chipId(which),
      onToggle: () => toggle(which),
    };
  }

  async function start(event: FormEvent) {
    event.preventDefault();
    if (!ready || !source) return;
    const body: CreateSessionRequest = {
      ...(sandbox && { sandbox: true }),
      ...(machine !== undefined && { node: machine }),
      source: toSessionSource(source),
      persona,
      prompt: goal.trim(),
      mcp_servers: mcp,
    };
    setStarting(true);
    setError(undefined);
    try {
      const session = await api.post<Session>("/sessions", body);
      choose({
        machine: sandbox
          ? { kind: "sandbox" }
          : machine === undefined
            ? { kind: "any" }
            : { kind: "node", name: machine },
        persona,
        mcp,
        source,
        recent: withRecent(choices.recent, source),
      });
      navigate(paths.session(session.id));
    } catch (failure) {
      setError({
        message: failure instanceof Error ? failure.message : String(failure),
        code: failure instanceof ApiError ? failure.code : undefined,
      });
      setStarting(false);
    }
  }

  return (
    <form
      aria-label="Start new work"
      className={styles.box}
      onSubmit={(event) => void start(event)}
      onKeyDown={(event) => {
        if (event.key === "Escape" && panel !== null) {
          event.preventDefault();
          closePanel();
        }
      }}
    >
      <label htmlFor="goal" className={styles.goalLabel}>
        What should get done?
      </label>
      <textarea
        id="goal"
        rows={2}
        className={styles.goal}
        placeholder="Describe the goal, paste an issue link, or point to a plan"
        value={goal}
        onChange={(event) => setGoal(event.target.value)}
      />
      <div className={styles.chips}>
        <Chip
          label="Source"
          value={source ? sourceName(source) : "Choose a source"}
          {...chip("source")}
        />
        <Chip
          label="Machine"
          labelVisible
          value={sandbox ? SANDBOX : (machine ?? ANY_MACHINE)}
          {...chip("machine")}
        />
        <Chip label="Agent" value={persona ?? "default"} {...chip("agent")} />
        {enabled.length > 0 && (
          <Chip
            label="MCP"
            labelVisible
            value={mcp.length > 0 ? mcp.join(", ") : "none"}
            {...chip("mcp")}
          />
        )}
        <button
          type="submit"
          className={styles.start}
          disabled={!ready || starting}
        >
          Start
        </button>
      </div>

      {panel === "source" && (
        <ChoicePanel id={panelId} label="Source">
          <SourcePanel
            recent={recent}
            source={source}
            machine={machine}
            onChoose={chooseSource}
          />
        </ChoicePanel>
      )}
      {panel === "machine" && (
        <ChoicePanel id={panelId} label="Machine" options>
          {upNodes.length === 0 && (
            <p className={styles.note}>No machine is up</p>
          )}
          <Option
            pressed={machine === undefined && !sandbox}
            disabled={source?.kind === "folder"}
            onPress={() => {
              choose({ machine: { kind: "any" } });
              closePanel();
            }}
          >
            {ANY_MACHINE}
          </Option>
          {source?.kind === "folder" && (
            <p className={styles.note}>
              A folder is on one machine, so the session runs there.
            </p>
          )}
          {upNodes.map((node) => (
            <Option
              key={node.name}
              pressed={node.name === machine}
              onPress={() => {
                choose({ machine: { kind: "node", name: node.name } });
                closePanel();
              }}
            >
              {node.name}
            </Option>
          ))}
          {sandboxOffered && (
            <Option
              pressed={sandbox}
              disabled={source?.kind === "folder"}
              onPress={() => {
                choose({ machine: { kind: "sandbox" } });
                closePanel();
              }}
            >
              {SANDBOX}
            </Option>
          )}
          {sandbox && (
            <p className={styles.note}>
              The session starts with no machine. Its agent makes a sandbox from
              a template when it needs one. A sandbox needs a repository.
            </p>
          )}
        </ChoicePanel>
      )}
      {panel === "agent" && (
        <ChoicePanel id={panelId} label="Agent" options>
          {personas?.length === 0 && (
            <p className={styles.note}>No agents configured</p>
          )}
          {personas?.map((p) => (
            <Option
              key={p.name}
              pressed={p.name === persona}
              onPress={() => {
                choose({ persona: p.name });
                closePanel();
              }}
            >
              {p.name}
              {p.description && (
                <span className={styles.detail}> {p.description}</span>
              )}
            </Option>
          ))}
        </ChoicePanel>
      )}
      {panel === "mcp" && (
        <ChoicePanel id={panelId} label="MCP servers" options>
          {enabled.map((server) => (
            <Option
              key={server.name}
              pressed={mcp.includes(server.name)}
              onPress={() =>
                choose({
                  mcp: mcp.includes(server.name)
                    ? mcp.filter((name) => name !== server.name)
                    : [...mcp, server.name],
                })
              }
            >
              {server.name}
            </Option>
          ))}
        </ChoicePanel>
      )}

      {error && (
        <p role="alert" className={styles.error}>
          {error.message}
          <SetupLink code={error.code} />
        </p>
      )}
    </form>
  );
}

function SourcePanel({
  recent,
  source,
  machine,
  onChoose,
}: {
  recent: Source[];
  source: Source | undefined;
  machine: string | undefined;
  onChoose: (source: Source) => void;
}) {
  const [kind, setKind] = useState<Source["kind"]>(source?.kind ?? "repo");
  const [url, setUrl] = useState(source?.kind === "repo" ? source.url : "");
  const [ref, setRef] = useState(
    source?.kind === "repo" ? (source.ref ?? "") : "",
  );

  function chooseRepository() {
    const trimmed = ref.trim();
    onChoose({
      kind: "repo",
      url: url.trim(),
      ...(trimmed && { ref: trimmed }),
    });
  }

  // Enter in a field chooses the repository instead of starting the session.
  function onKeyDown(event: KeyboardEvent<HTMLInputElement>) {
    if (event.key !== "Enter") return;
    event.preventDefault();
    if (url.trim() !== "") chooseRepository();
  }

  return (
    <>
      {recent.length > 0 && (
        <div className={styles.options}>
          <span className={styles.note}>Recent</span>
          {recent.map((old) => (
            <Option
              key={sourceText(old)}
              pressed={
                source !== undefined && sourceText(old) === sourceText(source)
              }
              onPress={() => onChoose(old)}
            >
              {sourceText(old)}
            </Option>
          ))}
        </div>
      )}
      <div className={styles.segments}>
        {(["repo", "folder"] as const).map((each) => (
          <button
            key={each}
            type="button"
            aria-pressed={kind === each}
            onClick={() => setKind(each)}
          >
            {each === "repo" ? "Repository" : "Folder"}
          </button>
        ))}
      </div>
      {kind === "repo" && (
        <div className={styles.repo}>
          <label className={styles.field}>
            Repository URL
            <input
              type="text"
              inputMode="url"
              autoCapitalize="off"
              spellCheck={false}
              value={url}
              onChange={(event) => setUrl(event.target.value)}
              onKeyDown={onKeyDown}
            />
          </label>
          <label className={styles.field}>
            Branch or tag (optional)
            <input
              type="text"
              autoCapitalize="off"
              spellCheck={false}
              value={ref}
              onChange={(event) => setRef(event.target.value)}
              onKeyDown={onKeyDown}
            />
          </label>
          <button
            type="button"
            className={styles.use}
            disabled={url.trim() === ""}
            onClick={chooseRepository}
          >
            Use repository
          </button>
        </div>
      )}
      {kind === "folder" &&
        (machine === undefined ? (
          <p className={styles.note}>{FOLDER_NOTE}</p>
        ) : (
          <FolderBrowser
            key={machine}
            node={machine}
            onUse={(path) => onChoose({ kind: "folder", node: machine, path })}
          />
        ))}
    </>
  );
}

function Chip({
  label,
  labelVisible = false,
  value,
  open,
  controls,
  id,
  onToggle,
}: {
  label: string;
  labelVisible?: boolean;
  value: string;
  open: boolean;
  /** The id of the panel the chip opens. */
  controls: string;
  id: string;
  onToggle: () => void;
}) {
  return (
    <button
      id={id}
      type="button"
      className={styles.chip}
      aria-expanded={open}
      aria-controls={open ? controls : undefined}
      onClick={onToggle}
    >
      <span className={labelVisible ? undefined : "visually-hidden"}>
        {label}:{" "}
      </span>
      {value}
      <span aria-hidden="true"> ▾</span>
    </button>
  );
}

/** The choices a chip opens. It takes the focus when it opens, because it
 * follows the Start button in the page's order. */
function ChoicePanel({
  id,
  label,
  options = false,
  children,
}: {
  id: string;
  label: string;
  /** Lays the children out as a row of options. */
  options?: boolean;
  children: ReactNode;
}) {
  const panel = useRef<HTMLDivElement>(null);
  useEffect(() => panel.current?.focus(), []);
  return (
    <div
      ref={panel}
      id={id}
      role="group"
      aria-label={label}
      tabIndex={-1}
      className={options ? `${styles.panel} ${styles.options}` : styles.panel}
    >
      {children}
    </div>
  );
}

function Option({
  pressed,
  disabled = false,
  onPress,
  children,
}: {
  pressed: boolean;
  disabled?: boolean;
  onPress: () => void;
  children: ReactNode;
}) {
  return (
    <button
      type="button"
      className={styles.option}
      aria-pressed={pressed}
      disabled={disabled}
      onClick={onPress}
    >
      {children}
    </button>
  );
}
