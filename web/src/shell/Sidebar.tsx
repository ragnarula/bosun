import { usePaths } from "../account/account";
import { useState, type ReactNode } from "react";
import { Link, NavLink, useMatch } from "react-router";
import type { ChangedFile, NodeHealth, TreeCard } from "../api/types";
import { useChanges, useTreeSearch } from "../data/queries";
import { usePlatform } from "../platform/context";
import { patterns } from "../routes";
import { Disclosure } from "./Disclosure";
import type { OpenCrew } from "./shellData";
import styles from "./Sidebar.module.css";
import {
  groupTrees,
  lineCounts,
  memberTitle,
  type GroupBy,
} from "./sidebarGroups";
import { SetupIcon } from "./icons";
import { StatusDot } from "./StatusDot";
import { Unreachable } from "./Unreachable";

const GROUP_BY_KEY = "sidebar.group-by";

/** Every tree, each root openable into its agents and edits, with the Setup
 * link at the foot. `undefined` means not loaded yet. */
export function Sidebar({
  trees,
  treesFailed,
  nodes,
  openCrew,
  account,
}: {
  trees: TreeCard[] | undefined;
  /** Whether the newest load of the trees failed. */
  treesFailed: boolean;
  nodes: NodeHealth[] | undefined;
  openCrew: OpenCrew;
  /** The account menu, under the brand. */
  account?: ReactNode;
}) {
  const paths = usePaths();
  const { storage } = usePlatform();
  const [query, setQuery] = useState("");
  const [groupBy, setGroupBy] = useState<GroupBy>(() =>
    storage.get(GROUP_BY_KEY) === "machine" ? "machine" : "state",
  );
  const chooseGroupBy = (by: GroupBy) => {
    setGroupBy(by);
    storage.set(GROUP_BY_KEY, by);
  };
  const found = useTreeSearch(query, trees);
  const groups = groupTrees(found ?? [], groupBy);
  const up = nodes?.filter((node) => node.up).length;

  return (
    <nav aria-label="Sessions" className={styles.sidebar}>
      <div className={styles.brand}>
        <span aria-hidden="true" className={styles.logo}>
          <span />
        </span>
        Bosun
      </div>
      {account}

      <label className={styles.search}>
        <span className="visually-hidden">Find a session</span>
        <input
          type="search"
          placeholder="Find a session"
          value={query}
          onChange={(event) => setQuery(event.target.value)}
        />
      </label>

      <div
        role="group"
        aria-label="Group sessions by"
        className={styles.groupBy}
      >
        <span>Group by</span>
        <div className={styles.segments}>
          {(["state", "machine"] as const).map((by) => (
            <button
              key={by}
              type="button"
              aria-pressed={groupBy === by}
              onClick={() => chooseGroupBy(by)}
            >
              {by === "state" ? "State" : "Machine"}
            </button>
          ))}
        </div>
      </div>

      {treesFailed && <Unreachable />}

      <div className={styles.groups}>
        {groups.map((group) => (
          <div key={group.label} role="group" aria-label={group.label}>
            <div className={styles.groupHeader}>
              {group.machine && (
                <StatusDot state={group.machine.up ? "working" : "down"} />
              )}
              <span className={group.machine ? styles.machineName : undefined}>
                {group.label}
              </span>
              <span className={styles.groupNote}>
                {group.machine && !group.machine.up
                  ? "down"
                  : group.trees.length}
              </span>
            </div>
            {group.trees.map((tree) => (
              <TreeRow key={tree.root.id} tree={tree} openCrew={openCrew} />
            ))}
          </div>
        ))}
      </div>

      <NavLink to={paths.setup} className={styles.setup}>
        <SetupIcon />
        <span className={styles.setupLabel}>Setup</span>
        {nodes && (
          <span className={styles.setupNote}>
            {up} of {nodes.length} machines up
          </span>
        )}
      </NavLink>
    </nav>
  );
}

function TreeRow({ tree, openCrew }: { tree: TreeCard; openCrew: OpenCrew }) {
  const paths = usePaths();
  const current = useMatch(patterns.anySessionView)?.params.id;
  const isCurrent = tree.members.some((member) => member.id === current);
  const [toggled, setToggled] = useState<boolean | undefined>(undefined);
  const open = toggled ?? isCurrent;
  const title = memberTitle(tree.root);

  return (
    <div>
      <div className={styles.row}>
        <button
          type="button"
          className={styles.chevron}
          aria-expanded={open}
          aria-label={`${open ? "Hide" : "Show"} agents and edits of ${title}`}
          onClick={() => setToggled(!open)}
        >
          {open ? "▾" : "▸"}
        </button>
        <NavLink to={paths.session(tree.root.id)} className={styles.treeLink}>
          <StatusDot state={tree.root.status.state} />
          <span className={styles.title}>{title}</span>
          <span className="visually-hidden">{tree.root.status.word}</span>
        </NavLink>
      </div>
      {open && (
        <TreeDetails tree={tree} isCurrent={isCurrent} openCrew={openCrew} />
      )}
    </div>
  );
}

function TreeDetails({
  tree,
  isCurrent,
  openCrew,
}: {
  tree: TreeCard;
  /** Whether the tree holds the open session. */
  isCurrent: boolean;
  openCrew: OpenCrew;
  /** The account menu, under the brand. */
  account?: ReactNode;
}) {
  const paths = usePaths();
  const onEdits = useMatch(patterns.edits)?.params.id === tree.root.id;
  // The open tree's changes come from the shell, and show nothing while its
  // crew loads. An expanded tree that is not open reads its working copy's
  // changes itself: one git call on its node per interval.
  const polled = useChanges(isCurrent ? null : tree.root.id);
  const changes = isCurrent ? openCrew.changes.data : polled.data;
  const agents = tree.members.filter((member) => member.id !== tree.root.id);
  const active = agents.filter(
    (agent) => agent.status.state === "working",
  ).length;

  return (
    <div className={styles.details}>
      <Disclosure
        label="Agents"
        note={active > 0 ? `${active} active` : undefined}
        initiallyOpen
      >
        {agents.length === 0 && (
          <span className={styles.empty}>No subagents</span>
        )}
        {agents.map((agent) => (
          <NavLink
            key={agent.id}
            to={paths.session(agent.id)}
            className={styles.agent}
          >
            <StatusDot state={agent.status.state} />
            <span className={styles.title}>{agent.name}</span>
            <span className="visually-hidden">{agent.status.word}</span>
          </NavLink>
        ))}
      </Disclosure>
      {changes && (
        <Disclosure
          key={String(onEdits)}
          label="Edits"
          note={changes.files.length > 0 ? lineCounts(changes) : undefined}
          initiallyOpen={onEdits}
        >
          {changes.files.length === 0 && (
            <span className={styles.empty}>No edits</span>
          )}
          <FileList rootId={tree.root.id} files={changes.files} />
        </Disclosure>
      )}
    </div>
  );
}

function FileList({ rootId, files }: { rootId: string; files: ChangedFile[] }) {
  const paths = usePaths();
  const byDir = new Map<string, ChangedFile[]>();
  for (const file of files) {
    const dir = file.path.slice(0, file.path.lastIndexOf("/") + 1);
    byDir.set(dir, [...(byDir.get(dir) ?? []), file]);
  }
  return [...byDir].map(([dir, inDir]) => (
    <div key={dir} className={styles.dir}>
      {dir && <span className={styles.dirName}>{dir}</span>}
      {inDir.map((file) => (
        <Link
          key={file.path}
          to={paths.session(rootId, "edits")}
          title={file.path}
          className={dir ? `${styles.file} ${styles.inDir}` : styles.file}
        >
          <span className={styles.title}>{file.path.slice(dir.length)}</span>{" "}
          <span className={styles.added}>+{file.added}</span>{" "}
          <span className={styles.removed}>−{file.removed}</span>
        </Link>
      ))}
    </div>
  ));
}
