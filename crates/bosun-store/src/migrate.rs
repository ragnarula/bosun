//! Applies the numbered SQL files in `migrations/` to a Postgres database.

use anyhow::Context;
use tokio_postgres::Client;
use tracing::info;

use crate::store::StoreError;

struct Migration {
    version: i64,
    sql: &'static str,
}

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        sql: include_str!("../migrations/0001_initial.sql"),
    },
    Migration {
        version: 2,
        sql: include_str!("../migrations/0002_imports.sql"),
    },
    Migration {
        version: 3,
        sql: include_str!("../migrations/0003_sealed_values.sql"),
    },
    Migration {
        version: 4,
        sql: include_str!("../migrations/0004_provider_keys.sql"),
    },
    Migration {
        version: 5,
        sql: include_str!("../migrations/0005_nodes.sql"),
    },
    Migration {
        version: 6,
        sql: include_str!("../migrations/0006_team_models.sql"),
    },
    Migration {
        version: 7,
        sql: include_str!("../migrations/0007_message_times_and_effort.sql"),
    },
    Migration {
        version: 8,
        sql: include_str!("../migrations/0008_sandboxes.sql"),
    },
    Migration {
        version: 9,
        sql: include_str!("../migrations/0009_api_tokens.sql"),
    },
    Migration {
        version: 10,
        sql: include_str!("../migrations/0010_workspaces.sql"),
    },
    Migration {
        version: 11,
        sql: include_str!("../migrations/0011_nul_escapes.sql"),
    },
];

/// Any fixed number: every migrator takes this advisory lock, so two of them
/// apply migrations one after the other.
const MIGRATION_LOCK_KEY: i64 = 0x0062_6f73_756e;

/// Applies every migration not yet recorded in `schema_migrations`, in
/// order, each in its own transaction. `client` must connect as the role
/// that owns the tables, not as `bosun_app`, and every migration must run as
/// that same role: the default privileges that grant `bosun_app` access to
/// later tables cover only tables made by the role that set them.
pub async fn migrate(client: &mut Client) -> Result<(), StoreError> {
    client
        .batch_execute(
            "CREATE TABLE IF NOT EXISTS schema_migrations (
               version BIGINT PRIMARY KEY,
               applied_at_secs BIGINT NOT NULL
             )",
        )
        .await
        .context("failed to create the schema_migrations table")?;
    for migration in MIGRATIONS {
        let transaction = client
            .transaction()
            .await
            .context("failed to start a migration transaction")?;
        transaction
            .execute("SELECT pg_advisory_xact_lock($1)", &[&MIGRATION_LOCK_KEY])
            .await
            .context("failed to take the migration lock")?;
        let applied = transaction
            .query_opt(
                "SELECT 1 FROM schema_migrations WHERE version = $1",
                &[&migration.version],
            )
            .await
            .context("failed to read schema_migrations")?
            .is_some();
        if applied {
            continue;
        }
        transaction
            .batch_execute(migration.sql)
            .await
            .with_context(|| format!("failed to apply migration {}", migration.version))?;
        transaction
            .execute(
                "INSERT INTO schema_migrations (version, applied_at_secs)
                 VALUES ($1, extract(epoch FROM now())::bigint)",
                &[&migration.version],
            )
            .await
            .with_context(|| format!("failed to record migration {}", migration.version))?;
        transaction
            .commit()
            .await
            .with_context(|| format!("failed to commit migration {}", migration.version))?;
        info!(version = migration.version, "applied migration");
    }
    Ok(())
}

/// Whether the newest migration is recorded in `schema_migrations`. An
/// empty database, with no `schema_migrations` table, is not current.
pub async fn is_current(client: &Client) -> Result<bool, StoreError> {
    let latest = MIGRATIONS.last().map_or(0, |migration| migration.version);
    let has_table: bool = client
        .query_one("SELECT to_regclass('schema_migrations') IS NOT NULL", &[])
        .await
        .context("failed to look for the schema_migrations table")?
        .try_get(0)
        .context("failed to look for the schema_migrations table")?;
    if !has_table {
        return Ok(false);
    }
    let applied = client
        .query_opt(
            "SELECT 1 FROM schema_migrations WHERE version = $1",
            &[&latest],
        )
        .await
        .context("failed to read schema_migrations")?
        .is_some();
    Ok(applied)
}

#[cfg(test)]
mod tests {
    use bosun_test_support::test_database;
    use tokio_postgres::error::SqlState;

    use super::*;
    use crate::testing::connect_as_server;
    use crate::testing::migrated_database;

    const TEAM_A: &str = "team-a";
    const TEAM_B: &str = "team-b";

    /// Every team table with an insert of one row for the team in `$1`. Both
    /// teams get the same key values, so an insert for the second team also
    /// shows that `team_id` is part of each key.
    const TEAM_TABLES: &[(&str, &str)] = &[
        (
            "sessions",
            "INSERT INTO sessions (team_id, id, node, dir, model, permission, state,
               created_at_secs, owner_id, created_by)
             VALUES ($1, 's1', 'alpha', '/w', 'm', 'auto', 'idle', 0, 's1', 'u1')",
        ),
        (
            "messages",
            "INSERT INTO messages (team_id, session_id, role, block)
             VALUES ($1, 's1', 'user', '{}')",
        ),
        (
            "tool_calls",
            "INSERT INTO tool_calls (team_id, session_id, call_id, name, args)
             VALUES ($1, 's1', 'c1', 'shell', '{}')",
        ),
        (
            "pending_asks",
            "INSERT INTO pending_asks (team_id, session_id, child_id, origin_leaf, question,
               ask_message_id)
             VALUES ($1, 's1', 's2', 's2', 'q', 1)",
        ),
        (
            "model_calls",
            "INSERT INTO model_calls (team_id, session_id, model, provider, kind, started_at_secs)
             VALUES ($1, 's1', 'm', 'anthropic', 'turn', 0)",
        ),
        (
            "events",
            "INSERT INTO events (team_id, session_id, payload) VALUES ($1, 's1', '{}')",
        ),
        (
            "skill_repos",
            "INSERT INTO skill_repos (team_id, repo, added_at_secs) VALUES ($1, 'o/r', 0)",
        ),
        (
            "skill_packages",
            "INSERT INTO skill_packages (team_id, address, repo, name, description, instructions,
               sha, updated_at_secs)
             VALUES ($1, 'o/r/p', 'o/r', 'p', 'd', 'i', 'abc', 0)",
        ),
        (
            "skill_references",
            "INSERT INTO skill_references (team_id, package, path, content)
             VALUES ($1, 'o/r/p', 'a.md', 'c')",
        ),
        (
            "push_subscriptions",
            "INSERT INTO push_subscriptions (team_id, user_id, endpoint, p256dh, auth, origin,
               added_at_secs)
             VALUES ($1, 'u1', 'https://push.example/1', 'k', 'a', 'https://bosun.example', 0)",
        ),
        (
            "sandbox_templates",
            "INSERT INTO sandbox_templates (team_id, name, version, description, isolation,
               labels, main_tf, created_by, created_at_secs)
             VALUES ($1, 'docker', 1, 'd', 'container', '{}', '', 'u1', 0)",
        ),
        (
            "sandboxes",
            "INSERT INTO sandboxes (team_id, id, purpose, session_id, created_by, template,
               template_version, node_name, status, created_at_secs, updated_at_secs)
             VALUES ($1, 'sb1', 'session', 's1', 'u1', 'docker', 1, 'sandbox-sb1',
               'provisioning', 0, 0)",
        ),
        (
            "workspaces",
            "INSERT INTO workspaces (team_id, id, conversation_id, machine, path, made_dir,
               created_by, created_at_secs)
             VALUES ($1, 'w1', 's1', 'alpha', '/w', true, 's1', 0)",
        ),
        (
            "clones",
            "INSERT INTO clones (team_id, id, workspace_id, name, repo_url, created_by,
               created_at_secs)
             VALUES ($1, 'k1', 'w1', 'r', 'https://github.com/o/r', 's1', 0)",
        ),
        (
            "template_checks",
            "INSERT INTO template_checks (team_id, id, template, version, provisioner, status,
               created_at_secs)
             VALUES ($1, 'c1', 'docker', 1, 'p1', 'running', 0)",
        ),
        (
            "sandbox_jobs",
            "INSERT INTO sandbox_jobs (team_id, id, sandbox_id, action, status, created_at_secs)
             VALUES ($1, 'j1', 'sb1', 'apply', 'queued', 0)",
        ),
        (
            "tree_files",
            "INSERT INTO tree_files (team_id, root_id, path, op, by_session, diff)
             VALUES ($1, 's1', 'a.rs', 'write', 's1', '')",
        ),
        (
            "mcp_servers",
            "INSERT INTO mcp_servers (team_id, name, url, auth, added_at_secs)
             VALUES ($1, 'docs', 'https://mcp.example', 'none', 0)",
        ),
        (
            "secrets",
            "INSERT INTO secrets (team_id, name, value, created_at_secs, updated_at_secs)
             VALUES ($1, 'TOKEN', 'v', 0, 0)",
        ),
        (
            "reader",
            "INSERT INTO reader (team_id, user_id, seen_at_ms) VALUES ($1, 'u1', 0)",
        ),
        (
            "decisions",
            "INSERT INTO decisions (team_id, root_id, session_id, title, why, options_considered,
               files, made, state, created_at_ms)
             VALUES ($1, 's1', 's1', 't', 'w', '[]', '[]', 'alone', 'open', 0)",
        ),
        (
            "model_connections",
            "INSERT INTO model_connections (team_id, name, kind, base_url, label, key,
               created_by, created_at_secs, updated_at_secs)
             VALUES ($1, 'proxy', 'openai', '', 'l', '\\x00', 'u1', 0, 0)",
        ),
        (
            "team_models",
            "INSERT INTO team_models (team_id, slot, connection, model_name, updated_by,
               updated_at_secs)
             VALUES ($1, 'flash', 'proxy', 'm', 'u1', 0)",
        ),
    ];

    const SERVICE_TABLES: &[&str] = &[
        "users",
        "identities",
        "teams",
        "members",
        "invitations",
        "auth_tokens",
        "push_key",
        "imports",
        "enrolment_tokens",
        "api_tokens",
        "nodes",
        "schema_migrations",
    ];

    /// Inserts one row in every team table for `team`, in one transaction
    /// whose `app.team_id` is `team`.
    async fn seed(app: &mut Client, team: &str) {
        let transaction = app.transaction().await.unwrap();
        set_team(&transaction, team).await;
        for (table, insert) in TEAM_TABLES {
            transaction
                .execute(*insert, &[&team])
                .await
                .unwrap_or_else(|e| panic!("failed to seed {table}: {e}"));
        }
        transaction.commit().await.unwrap();
    }

    /// The same as `SET LOCAL app.team_id`, with the team as a parameter.
    async fn set_team(transaction: &tokio_postgres::Transaction<'_>, team: &str) {
        transaction
            .execute("SELECT set_config('app.team_id', $1, true)", &[&team])
            .await
            .unwrap();
    }

    #[test]
    fn migrations_are_numbered_from_one_without_gaps() {
        for (index, migration) in MIGRATIONS.iter().enumerate() {
            assert_eq!(migration.version, index as i64 + 1);
        }
    }

    #[tokio::test]
    async fn a_migrated_database_is_current_for_the_app_role() {
        let migrated = migrated_database().await;
        assert!(is_current(&migrated.app).await.unwrap());
    }

    #[tokio::test]
    async fn an_empty_database_is_not_current() {
        let database = test_database().await;
        let server = connect_as_server(&database).await;
        assert!(!is_current(&server).await.unwrap());
    }

    #[tokio::test]
    async fn a_database_without_the_newest_migration_is_not_current() {
        let migrated = migrated_database().await;
        let server = connect_as_server(&migrated.database).await;
        let latest = MIGRATIONS.last().unwrap().version;
        server
            .execute(
                "DELETE FROM schema_migrations WHERE version = $1",
                &[&latest],
            )
            .await
            .unwrap();
        assert!(!is_current(&server).await.unwrap());
    }

    #[tokio::test]
    async fn applying_the_migrations_twice_changes_nothing() {
        let migrated = migrated_database().await;
        let mut server = connect_as_server(&migrated.database).await;
        migrate(&mut server).await.unwrap();
        let versions: Vec<i64> = server
            .query(
                "SELECT version FROM schema_migrations ORDER BY version",
                &[],
            )
            .await
            .unwrap()
            .iter()
            .map(|row| row.get(0))
            .collect();
        let expected: Vec<i64> = MIGRATIONS.iter().map(|m| m.version).collect();
        assert_eq!(versions, expected);
    }

    /// Migration 11 run again over rows stored before it: each `\u0000`
    /// escape becomes `\ufffd`, two next to each other included, and an
    /// escaped backslash followed by `u0000` is kept.
    #[tokio::test]
    async fn migration_11_replaces_the_nul_escapes_already_stored() {
        let migrated = migrated_database().await;
        let mut server = connect_as_server(&migrated.database).await;
        server
            .batch_execute("DELETE FROM schema_migrations WHERE version = 11;")
            .await
            .unwrap();
        let transaction = server.transaction().await.unwrap();
        set_team(&transaction, TEAM_A).await;
        let stored = r#"{"content":"a\u0000\u0000b\\u0000c\\\u0000"}"#;
        transaction
            .execute(
                "INSERT INTO sessions (team_id, id, node, dir, model, permission, state,
                   created_at_secs, owner_id, created_by)
                 VALUES ($1, 's1', 'alpha', '/w', 'm', 'auto', 'idle', 0, 's1', 'u1')",
                &[&TEAM_A],
            )
            .await
            .unwrap();
        transaction
            .execute(
                "INSERT INTO events (team_id, session_id, payload) VALUES ($1, 's1', $2)",
                &[&TEAM_A, &stored],
            )
            .await
            .unwrap();
        transaction
            .execute(
                "INSERT INTO messages (team_id, session_id, role, block) VALUES ($1, 's1', 'user', $2)",
                &[&TEAM_A, &stored],
            )
            .await
            .unwrap();
        transaction.commit().await.unwrap();
        migrate(&mut server).await.unwrap();

        let transaction = server.transaction().await.unwrap();
        set_team(&transaction, TEAM_A).await;
        let expected = r#"{"content":"a\ufffd\ufffdb\\u0000c\\\ufffd"}"#;
        let payload: String = transaction
            .query_one("SELECT payload FROM events", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(payload, expected);
        let block: String = transaction
            .query_one("SELECT block FROM messages", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(block, expected);
        let kind: Option<String> = transaction
            .query_one("SELECT payload::jsonb ->> 'kind' FROM events", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(kind, None);
    }

    /// Migration 10 run again over sessions made before it: each session
    /// with a machine that has not stopped gets a workspace in its root's
    /// conversation, and one with a repository a clone named `.`.
    #[tokio::test]
    async fn migration_10_converts_the_sessions_that_have_a_machine() {
        let migrated = migrated_database().await;
        let mut server = connect_as_server(&migrated.database).await;
        server
            .batch_execute(
                "DROP TABLE clones; DROP TABLE workspaces;
                 DROP INDEX sandboxes_by_conversation;
                 ALTER TABLE sandboxes DROP COLUMN conversation_id;
                 DELETE FROM schema_migrations WHERE version = 10;",
            )
            .await
            .unwrap();
        let transaction = server.transaction().await.unwrap();
        set_team(&transaction, TEAM_A).await;
        for (id, node, dir, repo, state, owner, at) in [
            (
                "r1",
                "alpha",
                "/w/r1",
                Some("https://github.com/o/r"),
                "idle",
                "r1",
                1_i64,
            ),
            (
                "c1",
                "alpha",
                "/w/r1",
                Some("https://github.com/o/r"),
                "running",
                "r1",
                2,
            ),
            ("c2", "beta", "/home/x", None, "idle", "r1", 3),
            ("f1", "alpha", "/home/f", None, "idle", "f1", 4),
            ("n1", "", "", None, "idle", "n1", 5),
            (
                "s1",
                "alpha",
                "/w/s1",
                Some("https://github.com/o/s"),
                "stopped",
                "s1",
                6,
            ),
        ] {
            transaction
                .execute(
                    "INSERT INTO sessions (team_id, id, node, dir, repo_url, model, permission,
                       state, created_at_secs, owner_id, created_by)
                     VALUES ($1, $2, $3, $4, $5, 'm', 'auto', $6, $7, $8, 'u1')",
                    &[&TEAM_A, &id, &node, &dir, &repo, &state, &at, &owner],
                )
                .await
                .unwrap();
        }
        transaction.commit().await.unwrap();
        migrate(&mut server).await.unwrap();

        let transaction = server.transaction().await.unwrap();
        set_team(&transaction, TEAM_A).await;
        let workspaces: Vec<(String, String, String, String, bool)> = transaction
            .query(
                "SELECT conversation_id, machine, path, created_by, made_dir FROM workspaces
                 ORDER BY conversation_id, path",
                &[],
            )
            .await
            .unwrap()
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4)))
            .collect();
        let expected: Vec<(String, String, String, String, bool)> = [
            ("f1", "alpha", "/home/f", "f1"),
            ("r1", "beta", "/home/x", "c2"),
            ("r1", "alpha", "/w/r1", "r1"),
        ]
        .iter()
        .map(|(c, m, p, by)| {
            (
                c.to_string(),
                m.to_string(),
                p.to_string(),
                by.to_string(),
                false,
            )
        })
        .collect();
        assert_eq!(workspaces, expected);
        let clones: Vec<(String, String, String)> = transaction
            .query(
                "SELECT w.path, c.name, c.repo_url FROM clones c
                 JOIN workspaces w ON w.id = c.workspace_id",
                &[],
            )
            .await
            .unwrap()
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2)))
            .collect();
        assert_eq!(
            clones,
            vec![(
                "/w/r1".to_string(),
                ".".to_string(),
                "https://github.com/o/r".to_string()
            )]
        );
    }

    #[tokio::test]
    async fn a_team_reads_none_of_another_teams_rows() {
        let mut migrated = migrated_database().await;
        seed(&mut migrated.app, TEAM_A).await;
        seed(&mut migrated.app, TEAM_B).await;
        let transaction = migrated.app.transaction().await.unwrap();
        set_team(&transaction, TEAM_A).await;
        for (table, _) in TEAM_TABLES {
            let teams: Vec<String> = transaction
                .query(&format!("SELECT team_id FROM {table}"), &[])
                .await
                .unwrap()
                .iter()
                .map(|row| row.get(0))
                .collect();
            assert_eq!(teams, vec![TEAM_A.to_string()], "rows read from {table}");
        }
    }

    #[tokio::test]
    async fn a_team_cannot_insert_a_row_for_another_team() {
        let mut migrated = migrated_database().await;
        for (table, insert) in TEAM_TABLES {
            let transaction = migrated.app.transaction().await.unwrap();
            set_team(&transaction, TEAM_A).await;
            let error = transaction
                .execute(*insert, &[&TEAM_B])
                .await
                .expect_err(&format!(
                    "an insert into {table} for another team must fail"
                ));
            assert_eq!(
                error.code(),
                Some(&SqlState::INSUFFICIENT_PRIVILEGE),
                "{table}: {error}"
            );
        }
    }

    #[tokio::test]
    async fn without_a_team_every_team_table_reads_empty() {
        let mut migrated = migrated_database().await;
        seed(&mut migrated.app, TEAM_A).await;
        // The connection has run a transaction with app.team_id set, as a
        // pooled connection has, and the setting ended with it.
        for (table, _) in TEAM_TABLES {
            let count: i64 = migrated
                .app
                .query_one(&format!("SELECT count(*) FROM {table}"), &[])
                .await
                .unwrap()
                .get(0);
            assert_eq!(count, 0, "rows read from {table}");
        }
    }

    #[tokio::test]
    async fn without_a_team_no_row_can_be_written_with_an_empty_team() {
        let mut migrated = migrated_database().await;
        seed(&mut migrated.app, TEAM_A).await;
        // app.team_id now reads as '', which the policy alone lets through.
        for (table, insert) in TEAM_TABLES {
            let error = migrated
                .app
                .execute(*insert, &[&""])
                .await
                .expect_err(&format!(
                    "an insert into {table} with an empty team must fail"
                ));
            assert_eq!(
                error.code(),
                Some(&SqlState::CHECK_VIOLATION),
                "{table}: {error}"
            );
            let count: i64 = migrated
                .app
                .query_one(&format!("SELECT count(*) FROM {table}"), &[])
                .await
                .unwrap()
                .get(0);
            assert_eq!(count, 0, "rows read from {table}");
        }
    }

    #[tokio::test]
    async fn every_table_but_the_service_tables_has_forced_row_level_security() {
        let migrated = migrated_database().await;
        let server = connect_as_server(&migrated.database).await;
        let rows = server
            .query(
                "SELECT c.relname, c.relrowsecurity, c.relforcerowsecurity,
                   (SELECT count(*) FROM pg_policy p WHERE p.polrelid = c.oid),
                   (SELECT count(*) FROM pg_constraint k
                    WHERE k.conrelid = c.oid AND k.contype = 'c'
                      AND pg_get_constraintdef(k.oid) = 'CHECK ((team_id <> ''''::text))')
                 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
                 WHERE n.nspname = 'public' AND c.relkind = 'r'
                 ORDER BY c.relname",
                &[],
            )
            .await
            .unwrap();
        let mut protected: Vec<String> = Vec::new();
        for row in rows {
            let table: String = row.get(0);
            if SERVICE_TABLES.contains(&table.as_str()) {
                continue;
            }
            let enabled: bool = row.get(1);
            let forced: bool = row.get(2);
            let policies: i64 = row.get(3);
            let non_empty_team_checks: i64 = row.get(4);
            assert!(
                enabled && forced && policies == 1 && non_empty_team_checks == 1,
                "{table} is not protected"
            );
            protected.push(table);
        }
        let mut expected: Vec<String> = TEAM_TABLES.iter().map(|(t, _)| t.to_string()).collect();
        expected.sort();
        assert_eq!(protected, expected);
    }

    #[tokio::test]
    async fn the_app_role_uses_service_tables_without_a_team() {
        let migrated = migrated_database().await;
        migrated
            .app
            .batch_execute(
                "INSERT INTO users (id, email, created_at_secs) VALUES ('u1', 'a@example.com', 0);
                 INSERT INTO teams (id, name, personal_of) VALUES ('t1', 'a', 'u1');
                 INSERT INTO members (team_id, user_id, role) VALUES ('t1', 'u1', 'admin');",
            )
            .await
            .unwrap();
        let count: i64 = migrated
            .app
            .query_one("SELECT count(*) FROM members", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn the_app_role_cannot_change_or_drop_a_table() {
        let migrated = migrated_database().await;
        let tables = TEAM_TABLES
            .iter()
            .map(|(t, _)| *t)
            .chain(SERVICE_TABLES.iter().copied());
        for table in tables {
            for statement in [
                format!("ALTER TABLE {table} ADD COLUMN extra TEXT"),
                format!("ALTER TABLE {table} NO FORCE ROW LEVEL SECURITY"),
                format!("ALTER TABLE {table} DISABLE ROW LEVEL SECURITY"),
                format!("DROP TABLE {table}"),
            ] {
                let error = migrated
                    .app
                    .batch_execute(&statement)
                    .await
                    .expect_err(&format!("{statement} must fail"));
                assert_eq!(
                    error.code(),
                    Some(&SqlState::INSUFFICIENT_PRIVILEGE),
                    "{statement}: {error}"
                );
            }
        }
    }
}
