-- Secret values and MCP server tokens are sealed with the team's key, so
-- they are stored as bytes. SQL cannot seal a plain value, so the plain
-- values stored before this migration are removed: the operator enters each
-- secret again, and sets each MCP server's tokens again or authorizes it
-- again. TRUNCATE and ALTER TABLE reach every team's rows, where row-level
-- security would hide them from DELETE and UPDATE.
TRUNCATE secrets;
ALTER TABLE secrets ALTER COLUMN value TYPE BYTEA USING NULL;

ALTER TABLE mcp_servers
  ALTER COLUMN bearer_token TYPE BYTEA USING NULL,
  ALTER COLUMN oauth_client_secret TYPE BYTEA USING NULL,
  ALTER COLUMN oauth_access_token TYPE BYTEA USING NULL,
  ALTER COLUMN oauth_refresh_token TYPE BYTEA USING NULL;
