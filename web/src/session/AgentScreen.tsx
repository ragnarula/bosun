import { useState } from "react";
import { Link } from "react-router";
import type { CrewView, Member } from "../api/types";
import { paths } from "../routes";
import { StatusDot } from "../shell/StatusDot";
import { TopBar } from "../shell/TopBar";
import styles from "./AgentScreen.module.css";
import { LogView } from "./LogView";
import { Thread } from "./Thread";
import { ViewSwitch, type ThreadOrLog } from "./ViewSwitch";

/** One agent of a tree: its own thread or its Log, to read. The reader talks
 * to the lead only. */
export function AgentScreen({
  crew,
  live,
  agent,
}: {
  crew: CrewView;
  live: Record<string, string>;
  agent: Member;
}) {
  const [shown, setShown] = useState<ThreadOrLog>("thread");
  const lead = crew.members.find((member) => member.id === crew.root_id);
  return (
    <>
      <TopBar>
        <Link to={paths.session(crew.root_id)} className={styles.back}>
          ‹ {lead?.name ?? "Lead"}
        </Link>
      </TopBar>
      <div className={styles.screen}>
        <header className={styles.header}>
          <h1 className={styles.title}>{agent.name}</h1>
          <p className={styles.facts}>
            <span className={styles.state}>
              <StatusDot state={agent.status.state} />
              {agent.status.word}
            </span>
            {agent.status.caption && <span>{agent.status.caption}</span>}
            {agent.summary && <span>{agent.summary}</span>}
          </p>
          <ViewSwitch shown={shown} onShow={setShown} />
        </header>
        {shown === "thread" ? (
          <section aria-label={`Thread of ${agent.name}`}>
            <Thread crew={crew} live={live} memberId={agent.id} />
          </section>
        ) : (
          <LogView sessionId={agent.id} />
        )}
      </div>
    </>
  );
}
