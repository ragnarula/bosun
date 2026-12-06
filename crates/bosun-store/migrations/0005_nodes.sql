-- The machines each team enrols. Service tables: the control plane reads
-- them before it knows the team, to find the team of an enrolment token or
-- a node token. Both keep only the SHA-256 hash of a token.
CREATE TABLE enrolment_tokens (
  token_hash BYTEA PRIMARY KEY,
  team_id TEXT NOT NULL REFERENCES teams (id),
  created_by TEXT NOT NULL REFERENCES users (id),
  expires_at_secs BIGINT NOT NULL,
  used_at_secs BIGINT
);

CREATE TABLE nodes (
  team_id TEXT NOT NULL REFERENCES teams (id),
  name TEXT NOT NULL,
  token_hash BYTEA NOT NULL UNIQUE,
  enrolled_at_secs BIGINT NOT NULL,
  PRIMARY KEY (team_id, name)
);
