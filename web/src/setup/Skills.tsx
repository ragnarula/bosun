import { useState, type FormEvent } from "react";
import type {
  AddSkillRepoRequest,
  PatchSkillRepoRequest,
  SkillRepo,
} from "../api/types";
import { useApi, usePlatform } from "../platform/context";
import { count } from "../session/threadBlocks";
import { StatusDot } from "../shell/StatusDot";
import { RowActions } from "./RowActions";
import styles from "./Setup.module.css";
import { useAction } from "./useAction";

/** The GitHub repositories the skills come from, with add, turn on or off,
 * update and remove. */
export function Skills({
  repos,
  reload,
}: {
  repos: SkillRepo[] | undefined;
  reload: () => void;
}) {
  const api = useApi();
  const { confirm } = usePlatform();
  const { busy, error, run } = useAction(reload);
  const [adding, setAdding] = useState(false);

  function path(repo: string) {
    return `/skills/repos/${encodeURIComponent(repo)}`;
  }

  async function add(body: AddSkillRepoRequest) {
    if (await run(`Add ${body.repo}`, () => api.post("/skills/repos", body))) {
      setAdding(false);
    }
  }

  return (
    <section aria-labelledby="setup-skills" className={styles.section}>
      <div className={styles.head}>
        <h2 id="setup-skills" className={styles.heading}>
          Skills
        </h2>
        <button
          type="button"
          className={styles.button}
          aria-expanded={adding}
          onClick={() => setAdding(!adding)}
        >
          Add from GitHub
        </button>
      </div>
      {adding && (
        <AddSkillRepo
          busy={busy !== undefined}
          onAdd={(body) => void add(body)}
        />
      )}
      {error && (
        <p role="alert" className={styles.error}>
          {error}
        </p>
      )}
      <ul className={styles.list} aria-label="Skill repositories">
        {repos?.length === 0 && (
          <li className={styles.empty}>No skill repositories yet</li>
        )}
        {repos?.map((repo) => {
          const name = repo.ref ? `${repo.repo}@${repo.ref}` : repo.repo;
          return (
            <li key={repo.repo} className={styles.row}>
              <StatusDot
                state={
                  repo.last_error ? "down" : repo.enabled ? "working" : "idle"
                }
              />
              <span className={styles.mono}>{name}</span>
              <span className={styles.note}>
                {count(repo.package_count, "skill")}
                {repo.enabled ? "" : " · off"}
              </span>
              <RowActions name={repo.repo}>
                <button
                  type="button"
                  disabled={busy !== undefined}
                  onClick={() =>
                    void run(`Update ${repo.repo}`, () =>
                      api.post(`${path(repo.repo)}/update`),
                    )
                  }
                >
                  Update
                </button>
                <button
                  type="button"
                  disabled={busy !== undefined}
                  onClick={() =>
                    void run(
                      `Turn ${repo.repo} ${repo.enabled ? "off" : "on"}`,
                      () =>
                        api.patch(path(repo.repo), {
                          enabled: !repo.enabled,
                        } satisfies PatchSkillRepoRequest),
                    )
                  }
                >
                  {repo.enabled ? "Turn off" : "Turn on"}
                </button>
                <button
                  type="button"
                  className={styles.danger}
                  disabled={busy !== undefined}
                  onClick={() => {
                    if (confirm(`Remove ${repo.repo} and its skills?`)) {
                      void run(`Remove ${repo.repo}`, () =>
                        api.delete(path(repo.repo)),
                      );
                    }
                  }}
                >
                  Remove
                </button>
              </RowActions>
              {repo.last_error && (
                <p className={styles.rowError}>{repo.last_error}</p>
              )}
            </li>
          );
        })}
      </ul>
    </section>
  );
}

function AddSkillRepo({
  busy,
  onAdd,
}: {
  busy: boolean;
  onAdd: (body: AddSkillRepoRequest) => void;
}) {
  const [repo, setRepo] = useState("");
  const [ref, setRef] = useState("");

  function submit(event: FormEvent) {
    event.preventDefault();
    const trimmed = ref.trim();
    onAdd({ repo: repo.trim(), ...(trimmed && { ref: trimmed }) });
  }

  return (
    <form
      aria-label="Add a skill repository"
      className={styles.form}
      onSubmit={submit}
    >
      <label className={styles.field}>
        Repository (owner/name)
        <input
          type="text"
          autoCapitalize="off"
          spellCheck={false}
          value={repo}
          onChange={(event) => setRepo(event.target.value)}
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
        />
      </label>
      <button
        type="submit"
        className={styles.primary}
        disabled={busy || !/^[^/\s]+\/[^/\s]+$/.test(repo.trim())}
      >
        Add
      </button>
    </form>
  );
}
