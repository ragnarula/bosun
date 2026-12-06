-- Runs once, when the postgres-data volume is empty. The control plane's
-- migration skips creating bosun_app when it exists, so the role keeps this
-- password. Tests make their own databases on this server.
CREATE ROLE bosun_app LOGIN PASSWORD 'bosun';
CREATE DATABASE bosun;
