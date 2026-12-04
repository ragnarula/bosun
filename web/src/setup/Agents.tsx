import type { PersonaSummary } from "../api/types";
import styles from "./Setup.module.css";

/** The configured agents, as `serve.toml` sets them. */
export function Agents({
  personas,
}: {
  personas: PersonaSummary[] | undefined;
}) {
  return (
    <section aria-labelledby="setup-agents" className={styles.section}>
      <div className={styles.head}>
        <div>
          <h2 id="setup-agents" className={styles.heading}>
            Agents
          </h2>
          <p className={styles.lead}>
            You talk to the default agent. It runs the others as subagents.
          </p>
        </div>
      </div>
      <ul className={styles.cards} aria-label="Agents">
        {personas?.length === 0 && (
          <li className={styles.empty}>
            No agents are configured. Add a persona to serve.toml.
          </li>
        )}
        {personas?.map((persona) => (
          <li
            key={persona.name}
            className={`${styles.card} ${persona.default ? styles.chosen : ""}`}
          >
            <span aria-hidden="true" className={styles.letter}>
              {persona.name.charAt(0).toUpperCase()}
            </span>
            <b>{persona.name}</b>
            {persona.description && (
              <span className={styles.detail}>{persona.description}</span>
            )}
            <span className={styles.note}>
              {[
                persona.model,
                persona.permission === "read_only" ? "read only" : "can edit",
                ...(persona.default ? ["default"] : []),
              ].join(" · ")}
            </span>
          </li>
        ))}
      </ul>
    </section>
  );
}
