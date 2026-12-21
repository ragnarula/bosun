-- When each message row was written, in unix milliseconds UTC. The loop
-- shows the model the time of each input that wakes a session. Rows from
-- before this migration have none.
ALTER TABLE messages ADD COLUMN created_at_ms BIGINT;

-- The reasoning effort a team sends with each call for a slot, on a
-- connection that speaks the OpenAI API. NULL sends none, so the provider's
-- default applies.
ALTER TABLE team_models ADD COLUMN reasoning_effort TEXT;
