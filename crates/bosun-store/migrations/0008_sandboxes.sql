-- Sandboxes: a session's compute, made by a team's template on one of its
-- provisioners. A sandbox joins the team as a node of its own, through an
-- enrolment token the control plane makes for it.

-- A template's versions. Each save is a new row; the highest version is the
-- one a new sandbox uses, and a sandbox keeps the version that made it.
CREATE TABLE sandbox_templates (
  team_id TEXT NOT NULL,
  name TEXT NOT NULL,
  version BIGINT NOT NULL,
  description TEXT NOT NULL,
  isolation TEXT NOT NULL,
  labels TEXT[] NOT NULL,
  main_tf TEXT NOT NULL,
  created_by TEXT NOT NULL,
  created_at_secs BIGINT NOT NULL,
  PRIMARY KEY (team_id, name, version),
  CONSTRAINT team_id_not_empty CHECK (team_id <> '')
);
ALTER TABLE sandbox_templates ENABLE ROW LEVEL SECURITY;
ALTER TABLE sandbox_templates FORCE ROW LEVEL SECURITY;
CREATE POLICY team_isolation ON sandbox_templates
  USING (team_id = current_setting('app.team_id', true))
  WITH CHECK (team_id = current_setting('app.team_id', true));

-- A sandbox. purpose is 'session' for a session's compute, or 'trial' for a
-- test of a template that an admin started; a trial's session_id names no
-- session. node_name is the node the sandbox joins as. tofu_state is the
-- OpenTofu state after the last job, sealed with the team's key.
-- ready_at_secs is when it joined and was ready.
CREATE TABLE sandboxes (
  team_id TEXT NOT NULL,
  id TEXT NOT NULL,
  purpose TEXT NOT NULL,
  session_id TEXT NOT NULL,
  created_by TEXT NOT NULL,
  template TEXT NOT NULL,
  template_version BIGINT NOT NULL,
  node_name TEXT NOT NULL,
  status TEXT NOT NULL,
  error TEXT,
  tofu_state BYTEA,
  created_at_secs BIGINT NOT NULL,
  updated_at_secs BIGINT NOT NULL,
  ready_at_secs BIGINT,
  PRIMARY KEY (team_id, id),
  FOREIGN KEY (team_id, template, template_version)
    REFERENCES sandbox_templates (team_id, name, version) ON DELETE RESTRICT,
  CONSTRAINT team_id_not_empty CHECK (team_id <> '')
);
CREATE INDEX sandboxes_by_session ON sandboxes (team_id, session_id);
ALTER TABLE sandboxes ENABLE ROW LEVEL SECURITY;
ALTER TABLE sandboxes FORCE ROW LEVEL SECURITY;
CREATE POLICY team_isolation ON sandboxes
  USING (team_id = current_setting('app.team_id', true))
  WITH CHECK (team_id = current_setting('app.team_id', true));

-- A template job: one apply or destroy of one sandbox. A provisioner claims
-- a queued job and sends back its outcome.
CREATE TABLE sandbox_jobs (
  team_id TEXT NOT NULL,
  id TEXT NOT NULL,
  sandbox_id TEXT NOT NULL,
  action TEXT NOT NULL,
  status TEXT NOT NULL,
  provisioner TEXT,
  log TEXT NOT NULL DEFAULT '',
  created_at_secs BIGINT NOT NULL,
  started_at_secs BIGINT,
  finished_at_secs BIGINT,
  PRIMARY KEY (team_id, id),
  FOREIGN KEY (team_id, sandbox_id) REFERENCES sandboxes (team_id, id) ON DELETE CASCADE,
  CONSTRAINT team_id_not_empty CHECK (team_id <> '')
);
CREATE INDEX sandbox_jobs_queued ON sandbox_jobs (team_id, status, created_at_secs);
ALTER TABLE sandbox_jobs ENABLE ROW LEVEL SECURITY;
ALTER TABLE sandbox_jobs FORCE ROW LEVEL SECURITY;
CREATE POLICY team_isolation ON sandbox_jobs
  USING (team_id = current_setting('app.team_id', true))
  WITH CHECK (team_id = current_setting('app.team_id', true));

-- A provisioner's check of a template version: `tofu init` and
-- `tofu validate`. Each provisioner that may run the version checks it once.
-- A provisioner whose check failed gets no job of that version.
CREATE TABLE template_checks (
  team_id TEXT NOT NULL,
  id TEXT NOT NULL,
  template TEXT NOT NULL,
  version BIGINT NOT NULL,
  provisioner TEXT NOT NULL,
  status TEXT NOT NULL,
  log TEXT NOT NULL DEFAULT '',
  created_at_secs BIGINT NOT NULL,
  finished_at_secs BIGINT,
  PRIMARY KEY (team_id, id),
  UNIQUE (team_id, template, version, provisioner),
  FOREIGN KEY (team_id, template, version)
    REFERENCES sandbox_templates (team_id, name, version) ON DELETE CASCADE,
  CONSTRAINT team_id_not_empty CHECK (team_id <> '')
);
ALTER TABLE template_checks ENABLE ROW LEVEL SECURITY;
ALTER TABLE template_checks FORCE ROW LEVEL SECURITY;
CREATE POLICY team_isolation ON template_checks
  USING (team_id = current_setting('app.team_id', true))
  WITH CHECK (team_id = current_setting('app.team_id', true));

-- The sandbox an enrolment token is for, and the sandbox a node is. NULL for
-- a machine an administrator enrolled.
ALTER TABLE enrolment_tokens ADD COLUMN sandbox_id TEXT;
ALTER TABLE nodes ADD COLUMN sandbox_id TEXT;
