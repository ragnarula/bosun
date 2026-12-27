-- The tokens that let a program call a team's routes as the user who made
-- them. A service table: the control plane reads it before it knows the
-- team, to find the team and user of a token. It keeps only the SHA-256 hash
-- of each token.
CREATE TABLE api_tokens (
  id TEXT PRIMARY KEY,
  token_hash BYTEA NOT NULL UNIQUE,
  team_id TEXT NOT NULL REFERENCES teams (id),
  user_id TEXT NOT NULL REFERENCES users (id),
  name TEXT NOT NULL,
  created_at_secs BIGINT NOT NULL,
  expires_at_secs BIGINT NOT NULL,
  last_used_at_secs BIGINT
);

CREATE INDEX api_tokens_team_user ON api_tokens (team_id, user_id);
