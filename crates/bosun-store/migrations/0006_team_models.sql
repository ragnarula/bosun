-- A team sends model calls only through its own connections, so it keeps no
-- key per provider.
DROP TABLE provider_keys;

-- The endpoints a team sends model calls to. `kind` is the provider API the
-- endpoint speaks; an empty `base_url` means that provider's public API. The
-- key is sealed with the team's key.
CREATE TABLE model_connections (
  team_id TEXT NOT NULL,
  name TEXT NOT NULL,
  kind TEXT NOT NULL,
  base_url TEXT NOT NULL,
  label TEXT NOT NULL,
  key BYTEA NOT NULL,
  created_by TEXT NOT NULL,
  created_at_secs BIGINT NOT NULL,
  updated_at_secs BIGINT NOT NULL,
  last_used_at_secs BIGINT,
  PRIMARY KEY (team_id, name),
  CONSTRAINT team_id_not_empty CHECK (team_id <> '')
);
ALTER TABLE model_connections ENABLE ROW LEVEL SECURITY;
ALTER TABLE model_connections FORCE ROW LEVEL SECURITY;
CREATE POLICY team_isolation ON model_connections
  USING (team_id = current_setting('app.team_id', true))
  WITH CHECK (team_id = current_setting('app.team_id', true));

-- A team's choice for one of the operator's model slots: the connection and
-- the model name sent to it. A NULL price is unknown; a NULL budget comes
-- from the slot's entry in serve.toml.
CREATE TABLE team_models (
  team_id TEXT NOT NULL,
  slot TEXT NOT NULL,
  connection TEXT NOT NULL,
  model_name TEXT NOT NULL,
  price_input_per_mtok DOUBLE PRECISION,
  price_output_per_mtok DOUBLE PRECISION,
  max_output_tokens BIGINT,
  thinking_budget_tokens BIGINT,
  updated_by TEXT NOT NULL,
  updated_at_secs BIGINT NOT NULL,
  PRIMARY KEY (team_id, slot),
  FOREIGN KEY (team_id, connection) REFERENCES model_connections (team_id, name)
    ON DELETE RESTRICT,
  CONSTRAINT team_id_not_empty CHECK (team_id <> '')
);
ALTER TABLE team_models ENABLE ROW LEVEL SECURITY;
ALTER TABLE team_models FORCE ROW LEVEL SECURITY;
CREATE POLICY team_isolation ON team_models
  USING (team_id = current_setting('app.team_id', true))
  WITH CHECK (team_id = current_setting('app.team_id', true));

-- The model name sent to the endpoint, and the team connection the call went
-- through. Rows from before this migration have neither.
ALTER TABLE model_calls ADD COLUMN model_name TEXT;
ALTER TABLE model_calls ADD COLUMN connection TEXT;
