import { useState } from "react";
import { useParams } from "react-router";
import type { SessionChanges } from "../api/types";
import { usePlace } from "../data/queries";
import type { CrewStream } from "../data/useCrew";
import type { Polled } from "../data/usePoll";
import type { SessionView } from "../routes";
import { AgentScreen } from "../session/AgentScreen";
import { Composer } from "../session/Composer";
import { DecisionsLink } from "../session/DecisionsLink";
import { DecisionsView } from "../session/DecisionsView";
import { EditsView } from "../session/EditsView";
import { FollowEnd } from "../session/FollowEnd";
import { openQuestion } from "../session/openQuestion";
import { LogView } from "../session/LogView";
import { Place } from "../session/Place";
import { SessionHeader } from "../session/SessionHeader";
import { Thread } from "../session/Thread";
import { ViewSwitch, type ThreadOrLog } from "../session/ViewSwitch";
import { useShellData } from "../shell/shellData";
import { Screen } from "./Screen";
import styles from "./SessionScreen.module.css";

const VIEW_TITLES: Record<SessionView, string> = {
  chat: "Session",
  decisions: "Decisions",
  edits: "Edits",
};

export function SessionScreen({ view }: { view: SessionView }) {
  const { id = "" } = useParams();
  const { openCrew } = useShellData();
  return (
    <SessionPage
      key={id}
      id={id}
      view={view}
      state={openCrew.state}
      changes={openCrew.changes}
    />
  );
}

/** Session `id` of the crew `state` holds: the lead's header, the
 * conversation's machines, chat and composer for the root, or an agent's
 * screen for a child. `changes` is the root's working copy. */
export function SessionPage({
  id,
  view,
  state,
  changes,
}: {
  id: string;
  view: SessionView;
  state: CrewStream;
  changes: Polled<SessionChanges>;
}) {
  const [shown, setShown] = useState<ThreadOrLog>("thread");
  const { crew, live, ended, missing } = state;
  const root = crew?.members.find((member) => member.id === crew.root_id);
  const shownMember = crew?.members.find((member) => member.id === id);
  // An agent's screen shows no place, so only the root's reads it.
  const place = usePlace(crew !== undefined && crew.root_id === id ? id : null);

  if (crew === undefined || root === undefined || shownMember === undefined) {
    return (
      <Screen title={VIEW_TITLES[view]}>
        <p className={styles.note}>
          {missing ? "This session no longer exists." : "Loading the session…"}
        </p>
      </Screen>
    );
  }
  if (shownMember.id !== root.id) {
    return <AgentScreen crew={crew} live={live} agent={shownMember} />;
  }
  const question = openQuestion(crew);
  return (
    <>
      <SessionHeader
        crew={crew}
        root={root}
        view={view}
        changes={changes.data}
      />
      <div className={styles.page}>
        {view === "decisions" ? (
          <DecisionsView crew={crew} />
        ) : view === "edits" ? (
          <EditsView root={root} changes={changes} place={place.data} />
        ) : (
          <>
            <ViewSwitch shown={shown} onShow={setShown} />
            {shown === "log" ? (
              <LogView sessionId={root.id} />
            ) : (
              <section aria-label="Chat with the lead" className={styles.chat}>
                <DecisionsLink rootId={root.id} decisions={crew.decisions} />
                <Place
                  sessionId={root.id}
                  place={place}
                  members={crew.members}
                />
                <FollowEnd
                  dock={
                    ended
                      ? undefined
                      : (jumpToEnd) => (
                          <Composer crew={crew} onSend={jumpToEnd} />
                        )
                  }
                >
                  <Thread
                    crew={crew}
                    live={live}
                    memberId={crew.root_id}
                    hiddenId={question?.id}
                  />
                  {ended && (
                    <p className={styles.note}>This session has ended.</p>
                  )}
                </FollowEnd>
              </section>
            )}
          </>
        )}
      </div>
    </>
  );
}
