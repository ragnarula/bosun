-- One row for each single-user store imported with `bosun serve admin
-- import`, so a second import of the same file is refused. A service table:
-- the import writes it before the team has any rows.
CREATE TABLE imports (
  path TEXT NOT NULL,
  size_bytes BIGINT NOT NULL,
  team_id TEXT NOT NULL REFERENCES teams (id),
  imported_at_secs BIGINT NOT NULL,
  PRIMARY KEY (path, size_bytes)
);

-- An import keeps the store's ids and then moves each identity sequence past
-- them with setval, which needs UPDATE on the sequence.
GRANT UPDATE ON SEQUENCE
  messages_id_seq, tool_calls_id_seq, model_calls_id_seq, events_seq_seq,
  tree_files_id_seq, decisions_id_seq
TO bosun_app;
