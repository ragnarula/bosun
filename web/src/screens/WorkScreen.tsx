import { useState } from "react";
import { useSinceYouLeft, useTreeSearch } from "../data/queries";
import { useNow } from "../data/useNow";
import { useShellData } from "../shell/shellData";
import { FilterChips, type WorkFilter } from "../work/FilterChips";
import { SinceYouLeftCard } from "../work/SinceYouLeft";
import { StartBox } from "../work/StartBox";
import { EmptyWork, WorkList } from "../work/WorkList";
import { Screen } from "./Screen";
import styles from "./WorkScreen.module.css";

const MINUTE_MS = 60_000;

export function WorkScreen() {
  const { trees, nodes } = useShellData();
  const [query, setQuery] = useState("");
  const [filter, setFilter] = useState<WorkFilter>("all");
  const found = useTreeSearch(query, trees);
  const since = useSinceYouLeft().data;
  const now = useNow(MINUTE_MS);
  const shown =
    filter === "all" ? found : found?.filter((tree) => tree.group === filter);

  return (
    <Screen
      title="Work"
      actions={
        <label className={styles.search}>
          <span className="visually-hidden">Search all work</span>
          <input
            type="search"
            placeholder="Search all work, old and new"
            value={query}
            onChange={(event) => setQuery(event.target.value)}
          />
        </label>
      }
    >
      <div className={styles.top}>
        <StartBox nodes={nodes} />
        <SinceYouLeftCard since={since} trees={trees} now={now} />
      </div>
      {trees?.length === 0 && (
        <EmptyWork title="No work yet" hint="Say above what should get done." />
      )}
      {trees !== undefined && trees.length > 0 && found && shown && (
        <>
          <FilterChips trees={found} value={filter} onChange={setFilter} />
          {shown.length > 0 ? (
            <WorkList
              trees={shown}
              now={now}
              parkedAfterDays={since?.parked_after_days}
            />
          ) : (
            <EmptyWork title="No work matches" />
          )}
        </>
      )}
    </Screen>
  );
}
