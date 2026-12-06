-- One model API key for each provider a team uses. The value is sealed with
-- the team's key.
CREATE TABLE provider_keys (
  team_id TEXT NOT NULL,
  provider TEXT NOT NULL,
  label TEXT NOT NULL,
  value BYTEA NOT NULL,
  created_by TEXT NOT NULL,
  created_at_secs BIGINT NOT NULL,
  last_used_at_secs BIGINT,
  PRIMARY KEY (team_id, provider),
  CONSTRAINT team_id_not_empty CHECK (team_id <> '')
);
ALTER TABLE provider_keys ENABLE ROW LEVEL SECURITY;
ALTER TABLE provider_keys FORCE ROW LEVEL SECURITY;
CREATE POLICY team_isolation ON provider_keys
  USING (team_id = current_setting('app.team_id', true))
  WITH CHECK (team_id = current_setting('app.team_id', true));

-- The user whose tree made the call. Rows from before this migration have
-- none. model_calls already has provider.
ALTER TABLE model_calls ADD COLUMN user_id TEXT;
