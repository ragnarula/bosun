import { useAccount, usePaths } from "../account/account";
import {
  useEffect,
  useId,
  useRef,
  useState,
  type FormEvent,
  type ReactNode,
} from "react";
import { useNavigate } from "react-router";
import { ApiError } from "../api/client";
import type { CreateSessionRequest, Session } from "../api/types";
import { useMcpServers, usePersonas } from "../data/queries";
import { useApi, usePlatform } from "../platform/context";
import { SetupLink } from "../setup/SetupLink";
import styles from "./StartBox.module.css";
import { loadChoices, saveChoices, type StartChoices } from "./startChoices";

type Panel = "agent" | "mcp";

/** The goal, the agent and the MCP servers a new session starts with. The
 * agents set up the machines they work on themselves. The choices are kept
 * between visits, and a successful start opens the new session. */
export function StartBox() {
  const paths = usePaths();
  const { team } = useAccount();
  const { storage } = usePlatform();
  const api = useApi();
  const navigate = useNavigate();
  const { data: personas } = usePersonas();
  const { data: servers } = useMcpServers();
  const [choices, setChoices] = useState(() => loadChoices(storage, team.id));
  const [goal, setGoal] = useState("");
  const [panel, setPanel] = useState<Panel | null>(null);
  const [error, setError] = useState<{ message: string; code?: string }>();
  const [starting, setStarting] = useState(false);

  // A stored choice counts only while the agent or server it names is still
  // offered.
  const persona = personas?.some((p) => p.name === choices.persona)
    ? choices.persona
    : personas?.find((p) => p.default)?.name;
  const enabled = servers?.filter((server) => server.enabled) ?? [];
  const mcp = choices.mcp.filter((name) =>
    enabled.some((server) => server.name === name),
  );
  // Until both lists load, the persona and the MCP selection are unknown,
  // and a start would send and store them empty.
  const ready =
    goal.trim() !== "" && personas !== undefined && servers !== undefined;
  const panelId = useId();
  const chipId = (which: Panel) => `${panelId}-${which}`;

  function choose(patch: Partial<StartChoices>) {
    const next = { ...choices, ...patch };
    setChoices(next);
    saveChoices(storage, team.id, next);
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
    if (!ready) return;
    const body: CreateSessionRequest = {
      persona,
      prompt: goal.trim(),
      mcp_servers: mcp,
    };
    setStarting(true);
    setError(undefined);
    try {
      const session = await api.post<Session>("/sessions", body);
      choose({ persona, mcp });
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
  onPress,
  children,
}: {
  pressed: boolean;
  onPress: () => void;
  children: ReactNode;
}) {
  return (
    <button
      type="button"
      className={styles.option}
      aria-pressed={pressed}
      onClick={onPress}
    >
      {children}
    </button>
  );
}
