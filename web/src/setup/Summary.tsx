import type {
  McpServer,
  PersonaSummary,
  SecretInfo,
  SkillRepo,
} from "../api/types";
import styles from "./Setup.module.css";

/** What every new session starts with: the default agent, the skills and
 * MCP servers that are turned on, and the secrets it can name. */
export function Summary({
  personas,
  repos,
  servers,
  secrets,
}: {
  personas: PersonaSummary[] | undefined;
  repos: SkillRepo[] | undefined;
  servers: McpServer[] | undefined;
  secrets: SecretInfo[] | undefined;
}) {
  const persona = personas?.find((each) => each.default)?.name;
  const skills = repos
    ?.filter((repo) => repo.enabled)
    .reduce((sum, repo) => sum + repo.package_count, 0);
  const mcp = servers?.filter((server) => server.enabled).length;
  return (
    <section aria-labelledby="setup-summary" className={styles.summary}>
      <h2 id="setup-summary" className={styles.summaryHeading}>
        Comes with every session
      </h2>
      <dl className={styles.figures}>
        <div>
          <dt>default agent</dt>
          <dd>{personas === undefined ? "…" : (persona ?? "none")}</dd>
        </div>
        <div>
          <dt>skills</dt>
          <dd>{skills ?? "…"}</dd>
        </div>
        <div>
          <dt>MCP servers</dt>
          <dd>{mcp ?? "…"}</dd>
        </div>
        <div>
          <dt>secrets, by name</dt>
          <dd>{secrets?.length ?? "…"}</dd>
        </div>
      </dl>
    </section>
  );
}
