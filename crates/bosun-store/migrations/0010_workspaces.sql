-- Workspaces: where a conversation's agents work. A conversation is a root
-- session and every session below it, named by the root's id. A workspace
-- is a path on a machine, a sandbox or a persistent node, and a clone is a
-- repository cloned into a subdirectory of a workspace.

-- A sandbox belongs to its conversation, which counts its sandboxes. A trial
-- names no session, so its conversation is its own id.
ALTER TABLE sandboxes ADD COLUMN conversation_id TEXT NOT NULL DEFAULT '';
CREATE INDEX sandboxes_by_conversation ON sandboxes (team_id, conversation_id);

-- A workspace. made_dir is true when the workspace tool made the directory,
-- so removing the workspace deletes it; a workspace at a directory that
-- existed is only forgotten. created_by is the session that made it.
CREATE TABLE workspaces (
  team_id TEXT NOT NULL,
  id TEXT NOT NULL,
  conversation_id TEXT NOT NULL,
  machine TEXT NOT NULL,
  path TEXT NOT NULL,
  note TEXT NOT NULL DEFAULT '',
  made_dir BOOLEAN NOT NULL,
  created_by TEXT NOT NULL,
  created_at_secs BIGINT NOT NULL,
  PRIMARY KEY (team_id, id),
  UNIQUE (team_id, conversation_id, machine, path),
  CONSTRAINT team_id_not_empty CHECK (team_id <> '')
);
ALTER TABLE workspaces ENABLE ROW LEVEL SECURITY;
ALTER TABLE workspaces FORCE ROW LEVEL SECURITY;
CREATE POLICY team_isolation ON workspaces
  USING (team_id = current_setting('app.team_id', true))
  WITH CHECK (team_id = current_setting('app.team_id', true));

-- A clone of a repository into <workspace path>/<name>. The name '.' is the
-- workspace's own directory: only a converted session has it. standards are
-- the repo-standard files the clone held when it was made.
CREATE TABLE clones (
  team_id TEXT NOT NULL,
  id TEXT NOT NULL,
  workspace_id TEXT NOT NULL,
  name TEXT NOT NULL,
  repo_url TEXT NOT NULL,
  git_ref TEXT,
  standards TEXT[] NOT NULL DEFAULT '{}',
  created_by TEXT NOT NULL,
  created_at_secs BIGINT NOT NULL,
  PRIMARY KEY (team_id, id),
  UNIQUE (team_id, workspace_id, name),
  FOREIGN KEY (team_id, workspace_id) REFERENCES workspaces (team_id, id) ON DELETE CASCADE,
  CONSTRAINT team_id_not_empty CHECK (team_id <> '')
);
ALTER TABLE clones ENABLE ROW LEVEL SECURITY;
ALTER TABLE clones FORCE ROW LEVEL SECURITY;
CREATE POLICY team_isolation ON clones
  USING (team_id = current_setting('app.team_id', true))
  WITH CHECK (team_id = current_setting('app.team_id', true));

-- The conversion of the sessions made before workspaces. Row-level security
-- would hide every team's rows from this migration, so it is lifted for the
-- conversion and put back after it, in the same transaction.
ALTER TABLE sessions NO FORCE ROW LEVEL SECURITY;
ALTER TABLE sandboxes NO FORCE ROW LEVEL SECURITY;
ALTER TABLE workspaces NO FORCE ROW LEVEL SECURITY;
ALTER TABLE clones NO FORCE ROW LEVEL SECURITY;

UPDATE sandboxes b SET conversation_id = COALESCE(
  (SELECT s.owner_id FROM sessions s WHERE s.team_id = b.team_id AND s.id = b.session_id),
  CASE WHEN b.purpose = 'trial' THEN b.id ELSE b.session_id END);

-- Each session that has a machine and has not stopped keeps working where it
-- is: a workspace at its directory, in its root's conversation. A child that
-- shares its parent's directory shares the workspace.
INSERT INTO workspaces (team_id, id, conversation_id, machine, path, note, made_dir,
  created_by, created_at_secs)
SELECT DISTINCT ON (team_id, owner_id, node, dir)
  team_id, 'w-' || id, owner_id, node, dir, '', false, id, created_at_secs
FROM sessions
WHERE node <> '' AND dir <> '' AND state <> 'stopped'
ORDER BY team_id, owner_id, node, dir, created_at_secs, id;

-- A session with a repository has a clone named '.', whose path is the
-- workspace's own path.
INSERT INTO clones (team_id, id, workspace_id, name, repo_url, git_ref, created_by,
  created_at_secs)
SELECT DISTINCT ON (w.team_id, w.id)
  s.team_id, 'c-' || s.id, w.id, '.', s.repo_url, s.git_ref, s.id, s.created_at_secs
FROM sessions s
JOIN workspaces w ON w.team_id = s.team_id AND w.conversation_id = s.owner_id
  AND w.machine = s.node AND w.path = s.dir
WHERE s.repo_url IS NOT NULL AND s.repo_url <> '' AND s.state <> 'stopped'
ORDER BY w.team_id, w.id, s.created_at_secs, s.id;

ALTER TABLE sessions FORCE ROW LEVEL SECURITY;
ALTER TABLE sandboxes FORCE ROW LEVEL SECURITY;
ALTER TABLE workspaces FORCE ROW LEVEL SECURITY;
ALTER TABLE clones FORCE ROW LEVEL SECURITY;
