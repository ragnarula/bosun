//! `bosun serve admin import`: reads a single-user SQLite store and copies
//! its rows into a new team through `Directory::import_store`.

use std::path::Path;

use anyhow::Context;
use bosun_common::config::ControlConfig;
use bosun_common::seal::MasterKey;
use bosun_store::import::ImportError;
use bosun_store::import::ImportSource;
use bosun_store::import::ImportedTeam;
use bosun_store::import::Importer;
use bosun_store::import::OLD_TABLES;
use bosun_store::import::OldTable;
use bosun_store::import::OldValue;
use bosun_store::team_store::Directory;
use rusqlite::Connection;
use rusqlite::OpenFlags;
use rusqlite::types::ValueRef;
use thiserror::Error;

use crate::invite::PublicUrlMissing;
use crate::invite::invitation_link;
use crate::invite::public_url;
use crate::open_database;

/// Rows read from the old store and written to Postgres at a time, so memory
/// use does not grow with the size of the store.
const BATCH_ROWS: i64 = 1000;

#[derive(Debug, Error)]
pub enum AdminImportError {
    #[error(transparent)]
    PublicUrlMissing(#[from] PublicUrlMissing),

    #[error("{path} is not a Bosun store: it has no sessions table")]
    NotABosunStore { path: String },

    #[error(
        "{path}-wal exists, so the store has changes SQLite has not yet written to {path}: \
         stop the old control plane cleanly and run the import again"
    )]
    StoreStillOpen { path: String },

    #[error(transparent)]
    Import(#[from] ImportError),

    #[error("internal error")]
    Internal(#[from] anyhow::Error),
}

/// Imports the store at `store` into a new team and returns what the
/// command prints: the invitation link for the team's user, and a warning
/// when the imported push subscriptions will not work. It checks
/// `public_url` before it reads anything. Secret values and MCP server
/// tokens are sealed with the new team's key, derived from `master_key`.
pub async fn run_admin_import(
    config: &ControlConfig,
    master_key: &MasterKey,
    store: &Path,
) -> Result<String, AdminImportError> {
    let public_url = public_url(config)?;
    let directory = open_database(config).await?;
    let imported = import_store(&directory, master_key, store).await?;
    let mut output = invitation_link(public_url, &imported.invitation);
    if imported.push_key_differs {
        output.push_str(PUSH_KEY_WARNING);
    }
    Ok(output)
}

const PUSH_KEY_WARNING: &str = "\nThe database already had a different push key, so the imported \
push subscriptions will not work. Each browser must turn push notifications on again.";

/// Copies every row of the store at `path` into a new team.
pub async fn import_store(
    directory: &Directory,
    master_key: &MasterKey,
    path: &Path,
) -> Result<ImportedTeam, AdminImportError> {
    // The canonical path, so the same file named two ways is refused the
    // second time.
    let path = std::fs::canonicalize(path)
        .with_context(|| format!("failed to find {}", path.display()))?;
    let shown = path.display().to_string();
    // The old control plane runs SQLite in WAL mode, and empties or removes
    // the -wal file when it closes the store cleanly. A read-only connection
    // cannot write the file's changes back to the store. It leaves an empty
    // -wal file itself, so a second import of the same file gets here too.
    let mut wal = path.clone().into_os_string();
    wal.push("-wal");
    if std::fs::metadata(&wal).is_ok_and(|wal| wal.len() > 0) {
        return Err(AdminImportError::StoreStillOpen { path: shown });
    }
    let size_bytes = std::fs::metadata(&path)
        .with_context(|| format!("failed to read the size of {shown}"))?
        .len();
    let old = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("failed to open {shown}"))?;
    match has_table(&old, "sessions") {
        Ok(true) => {}
        Ok(false) => return Err(AdminImportError::NotABosunStore { path: shown }),
        Err(rusqlite::Error::SqliteFailure(error, _))
            if error.code == rusqlite::ErrorCode::NotADatabase =>
        {
            return Err(AdminImportError::NotABosunStore { path: shown });
        }
        Err(error) => {
            return Err(anyhow::Error::new(error)
                .context(format!("failed to read the tables of {shown}"))
                .into());
        }
    }
    let source = ImportSource {
        path: shown,
        size_bytes: i64::try_from(size_bytes).context("the store is too large")?,
    };
    // The rusqlite reads block the runtime's thread, which is acceptable for
    // a one-shot command that runs nothing else.
    let imported = directory
        .import_store(master_key, &source, async |importer| {
            for table in OLD_TABLES {
                copy_table(&old, importer, table).await?;
            }
            Ok(())
        })
        .await?;
    Ok(imported)
}

/// Copies the rows of `table`, in batches of `BATCH_ROWS`. A table the old
/// store does not have copies no rows.
async fn copy_table(
    old: &Connection,
    importer: &Importer<'_>,
    table: &OldTable,
) -> Result<(), anyhow::Error> {
    if !has_table(old, table.name)? {
        return Ok(());
    }
    let present = column_names(old, table.name)?;
    let mut selected = Vec::with_capacity(table.columns.len());
    for column in table.columns {
        if present.iter().any(|name| name == column) {
            selected.push(*column);
        } else {
            selected.push(
                missing_column_value(table.name, column)
                    .with_context(|| format!("{} has no column {column}", table.name))?,
            );
        }
    }
    let sql = format!(
        "SELECT rowid, {} FROM {} WHERE rowid > ?1 ORDER BY rowid LIMIT {BATCH_ROWS}",
        selected.join(", "),
        table.name
    );
    let mut after = i64::MIN;
    loop {
        let (rows, last) = read_batch(old, &sql, after, table.columns.len())
            .with_context(|| format!("failed to read {}", table.name))?;
        let Some(last) = last else {
            return Ok(());
        };
        importer.insert_rows(table, &rows).await?;
        after = last;
    }
}

/// The rows after rowid `after`, and the last rowid read.
fn read_batch(
    old: &Connection,
    sql: &str,
    after: i64,
    width: usize,
) -> Result<(Vec<Vec<OldValue>>, Option<i64>), anyhow::Error> {
    let mut statement = old.prepare_cached(sql)?;
    let mut rows = statement.query([after])?;
    let mut batch = Vec::new();
    let mut last = None;
    while let Some(row) = rows.next()? {
        last = Some(row.get::<_, i64>(0)?);
        let mut values = Vec::with_capacity(width);
        for index in 1..=width {
            values.push(old_value(row.get_ref(index)?)?);
        }
        batch.push(values);
    }
    Ok((batch, last))
}

fn old_value(value: ValueRef<'_>) -> Result<OldValue, anyhow::Error> {
    Ok(match value {
        ValueRef::Null => OldValue::Null,
        ValueRef::Integer(value) => OldValue::Integer(value),
        ValueRef::Real(value) => OldValue::Real(value),
        ValueRef::Text(bytes) => {
            OldValue::Text(String::from_utf8(bytes.to_vec()).context("a text value is not UTF-8")?)
        }
        ValueRef::Blob(bytes) => OldValue::Blob(bytes.to_vec()),
    })
}

/// The value the single-user store gave existing rows when it added a
/// column to an older store, as SQL over the row's other columns. A store
/// last opened by an older release may not have the column yet.
fn missing_column_value(table: &str, column: &str) -> Option<&'static str> {
    match (table, column) {
        ("sessions", "allowed_tools") => Some("'*'"),
        ("sessions", "mcp_servers") => Some("''"),
        ("sessions", "owner_id") => Some("id"),
        ("sessions", "persona" | "parent_id" | "interrupt_cause" | "summary" | "todos")
        | ("mcp_servers", "oauth_scope")
        | ("model_calls", "cached_input_tokens")
        | ("decisions", "at_message_id" | "chat_session_id") => Some("NULL"),
        ("pending_asks", "origin_leaf") => Some("child_id"),
        _ => None,
    }
}

fn has_table(old: &Connection, name: &str) -> Result<bool, rusqlite::Error> {
    old.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [name],
        |row| row.get::<_, i64>(0),
    )
    .map(|count| count > 0)
}

fn column_names(old: &Connection, table: &str) -> Result<Vec<String>, anyhow::Error> {
    let mut statement = old
        .prepare(&format!("PRAGMA table_info({table})"))
        .with_context(|| format!("failed to read the columns of {table}"))?;
    let names = statement
        .query_map([], |row| row.get::<_, String>("name"))?
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("failed to read the columns of {table}"))?;
    Ok(names)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use bosun_common::crew::FileOp;
    use bosun_common::session::Block;
    use bosun_common::session::Event;
    use bosun_common::session::Message;
    use bosun_common::session::Permission;
    use bosun_common::session::Role;
    use bosun_common::session::SessionState;
    use bosun_store::import::IMPORTED_OWNER;
    use bosun_store::team_store::TeamStore;
    use bosun_store::testing::MigratedDatabase;
    use bosun_store::testing::app_url;
    use bosun_store::testing::connect_as_server;
    use bosun_store::testing::migrated_database;
    use bosun_store::testing::test_master_key;
    use tempfile::TempDir;

    use super::*;

    /// The single-user store's schema, as the last release with SQLite made
    /// it.
    const OLD_SCHEMA: &str = "
CREATE TABLE sessions (
  id TEXT PRIMARY KEY,
  node TEXT NOT NULL,
  repo_url TEXT,
  git_ref TEXT,
  dir TEXT NOT NULL,
  model TEXT NOT NULL,
  persona TEXT,
  permission TEXT NOT NULL,
  allowed_tools TEXT NOT NULL DEFAULT '*',
  mcp_servers TEXT NOT NULL DEFAULT '',
  state TEXT NOT NULL,
  created_at_secs INTEGER NOT NULL,
  prompt TEXT,
  parent_id TEXT,
  owner_id TEXT NOT NULL,
  interrupt_cause TEXT,
  summary TEXT,
  todos TEXT
);
CREATE TABLE messages (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id TEXT NOT NULL,
  role TEXT NOT NULL,
  block TEXT NOT NULL,
  archived INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE tool_calls (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id TEXT NOT NULL,
  call_id TEXT NOT NULL,
  name TEXT NOT NULL,
  args TEXT NOT NULL,
  result TEXT,
  is_error INTEGER NOT NULL DEFAULT 0,
  UNIQUE(session_id, call_id)
);
CREATE TABLE pending_asks (
  session_id TEXT PRIMARY KEY,
  child_id TEXT NOT NULL,
  origin_leaf TEXT NOT NULL,
  question TEXT NOT NULL,
  ask_message_id INTEGER NOT NULL
);
CREATE TABLE model_calls (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id TEXT NOT NULL,
  model TEXT NOT NULL,
  provider TEXT NOT NULL,
  kind TEXT NOT NULL,
  input_tokens INTEGER,
  cached_input_tokens INTEGER,
  output_tokens INTEGER,
  cost REAL,
  started_at_secs INTEGER NOT NULL
);
CREATE TABLE events (
  seq INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id TEXT NOT NULL,
  payload TEXT NOT NULL
);
CREATE INDEX idx_events_session ON events(session_id, seq);
CREATE INDEX idx_messages_session ON messages(session_id, id);
CREATE TABLE skill_repos (
  repo TEXT PRIMARY KEY,
  host TEXT NOT NULL DEFAULT 'github.com',
  ref TEXT,
  sha TEXT,
  enabled INTEGER NOT NULL DEFAULT 1,
  added_at_secs INTEGER NOT NULL,
  updated_at_secs INTEGER,
  last_error TEXT
);
CREATE TABLE skill_packages (
  address TEXT PRIMARY KEY,
  repo TEXT NOT NULL,
  name TEXT NOT NULL,
  description TEXT NOT NULL,
  when_to_use TEXT,
  license TEXT,
  author TEXT,
  instructions TEXT NOT NULL,
  sha TEXT NOT NULL,
  updated_at_secs INTEGER NOT NULL
);
CREATE INDEX idx_skill_packages_name ON skill_packages(name);
CREATE INDEX idx_skill_packages_repo ON skill_packages(repo);
CREATE TABLE skill_references (
  package TEXT NOT NULL,
  path TEXT NOT NULL,
  content TEXT NOT NULL,
  PRIMARY KEY (package, path)
);
CREATE TABLE push_subscriptions (
  endpoint TEXT PRIMARY KEY,
  p256dh TEXT NOT NULL,
  auth TEXT NOT NULL,
  origin TEXT NOT NULL,
  added_at_secs INTEGER NOT NULL
);
CREATE TABLE push_key (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  pkcs8 BLOB NOT NULL
);
CREATE TABLE tree_files (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  root_id TEXT NOT NULL,
  path TEXT NOT NULL,
  op TEXT NOT NULL,
  added INTEGER,
  removed INTEGER,
  by_session TEXT NOT NULL,
  at_ms INTEGER,
  diff TEXT NOT NULL,
  UNIQUE(root_id, path)
);
CREATE INDEX idx_tree_files_root ON tree_files(root_id, id);
CREATE TABLE mcp_servers (
  name TEXT PRIMARY KEY,
  url TEXT NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 1,
  auth TEXT NOT NULL,
  bearer_token TEXT,
  oauth_client_id TEXT,
  oauth_client_secret TEXT,
  oauth_access_token TEXT,
  oauth_refresh_token TEXT,
  oauth_expires_at_secs INTEGER,
  oauth_scope TEXT,
  added_at_secs INTEGER NOT NULL,
  updated_at_secs INTEGER,
  last_error TEXT
);
CREATE TABLE secrets (
  name TEXT PRIMARY KEY,
  value TEXT NOT NULL,
  created_at_secs INTEGER NOT NULL,
  updated_at_secs INTEGER NOT NULL,
  last_used_at_secs INTEGER,
  uses INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE reader (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  seen_at_ms INTEGER NOT NULL
);
CREATE TABLE decisions (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  root_id TEXT NOT NULL,
  session_id TEXT NOT NULL,
  title TEXT NOT NULL,
  why TEXT NOT NULL,
  options_considered TEXT NOT NULL,
  files TEXT NOT NULL,
  made TEXT NOT NULL,
  state TEXT NOT NULL,
  created_at_ms INTEGER NOT NULL,
  at_message_id INTEGER,
  chat_session_id TEXT
);
CREATE INDEX idx_decisions_root ON decisions(root_id, id);
";

    /// The ids the fixture gives each identity column, above any id a fresh
    /// sequence would give.
    const IDENTITY_IDS: &[(&str, &str, i64)] = &[
        ("messages", "id", 41),
        ("tool_calls", "id", 42),
        ("model_calls", "id", 43),
        ("events", "seq", 44),
        ("tree_files", "id", 45),
        ("decisions", "id", 46),
    ];

    /// An old store with one row in each table.
    fn old_store(dir: &TempDir) -> PathBuf {
        let path = dir.path().join("store.db");
        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.execute_batch(OLD_SCHEMA).unwrap();
        let message = Message {
            role: Role::User,
            block: Block::Text {
                text: "hello".to_string(),
            },
        };
        let event = Event::Message {
            at_ms: Some(5),
            message: message.clone(),
        };
        conn.execute(
            "INSERT INTO sessions (id, node, repo_url, git_ref, dir, model, persona, permission,
               allowed_tools, mcp_servers, state, created_at_secs, prompt, parent_id, owner_id,
               interrupt_cause, summary, todos)
             VALUES ('s1', 'alpha', 'https://github.com/o/r', 'main', '/w', 'm', 'lead', ?1,
               'shell', 'docs', ?2, 100, 'build it', NULL, 's1', NULL, 'a summary', '[]')",
            [
                serde_json::to_string(&Permission::ReadWrite).unwrap(),
                serde_json::to_string(&SessionState::Stopped).unwrap(),
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages (id, session_id, role, block, archived)
             VALUES (41, 's1', ?1, ?2, 0)",
            [
                serde_json::to_string(&message.role).unwrap(),
                serde_json::to_string(&message.block).unwrap(),
            ],
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO tool_calls (id, session_id, call_id, name, args, result, is_error)
               VALUES (42, 's1', 'c1', 'shell', '{\"command\":\"ls\"}', '\"ok\"', 0);
             INSERT INTO pending_asks (session_id, child_id, origin_leaf, question, ask_message_id)
               VALUES ('s1', 's2', 's3', 'which one?', 41);
             INSERT INTO model_calls (id, session_id, model, provider, kind, input_tokens,
               cached_input_tokens, output_tokens, cost, started_at_secs)
               VALUES (43, 's1', 'm', 'anthropic', 'turn', 10, 2, 20, 0.5, 100);
             INSERT INTO skill_repos (repo, host, ref, sha, enabled, added_at_secs,
               updated_at_secs, last_error)
               VALUES ('o/skills', 'github.com', 'main', 'abc', 1, 100, 101, NULL);
             INSERT INTO skill_packages (address, repo, name, description, when_to_use, license,
               author, instructions, sha, updated_at_secs)
               VALUES ('github.com/o/skills/skills/review', 'o/skills', 'review', 'Reviews',
                 NULL, NULL, NULL, 'Review the change.', 'abc', 101);
             INSERT INTO skill_references (package, path, content)
               VALUES ('github.com/o/skills/skills/review', 'a.md', 'reference text');
             INSERT INTO push_subscriptions (endpoint, p256dh, auth, origin, added_at_secs)
               VALUES ('https://push.example/1', 'k', 'a', 'https://bosun.example', 100);
             INSERT INTO push_key (id, pkcs8) VALUES (1, x'0102');
             INSERT INTO mcp_servers (name, url, enabled, auth, bearer_token, added_at_secs)
               VALUES ('docs', 'https://mcp.example', 1, 'bearer', 'token-1', 100);
             INSERT INTO secrets (name, value, created_at_secs, updated_at_secs,
               last_used_at_secs, uses)
               VALUES ('GITHUB_TOKEN', 'secret-value', 100, 101, NULL, 3);
             INSERT INTO reader (id, seen_at_ms) VALUES (1, 9000);
             INSERT INTO decisions (id, root_id, session_id, title, why, options_considered,
               files, made, state, created_at_ms, at_message_id, chat_session_id)
               VALUES (46, 's1', 's1', 'Use Postgres', 'One store', '[\"SQLite\"]',
                 '[\"a.rs\"]', 'alone', 'open', 7000, 41, NULL);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO events (seq, session_id, payload) VALUES (44, 's1', ?1)",
            [serde_json::to_string(&event).unwrap()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tree_files (id, root_id, path, op, added, removed, by_session, at_ms,
               diff)
             VALUES (45, 's1', 'a.rs', ?1, 3, 1, 's1', 6000, ?2)",
            [
                serde_json::to_string(&FileOp::Edited).unwrap(),
                serde_json::to_string(&bosun_common::crew::Diff::default()).unwrap(),
            ],
        )
        .unwrap();
        path
    }

    fn store_of(database: &MigratedDatabase, imported: &ImportedTeam) -> TeamStore {
        TeamStore::for_team(
            database.pool.clone(),
            &test_master_key(),
            imported.team_id.clone(),
        )
    }

    #[tokio::test]
    async fn every_row_of_an_old_store_reads_back_through_the_team_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = old_store(&dir);
        let database = migrated_database().await;
        let directory = Directory::new(database.pool.clone());

        let imported = import_store(&directory, &test_master_key(), &path)
            .await
            .unwrap();

        let store = store_of(&database, &imported);
        let session = store.get_session("s1").await.unwrap().unwrap();
        assert_eq!(session.node, "alpha");
        assert_eq!(session.persona.as_deref(), Some("lead"));
        assert_eq!(session.allowed_tools, "shell");
        assert_eq!(session.mcp_servers, "docs");
        assert_eq!(session.state, SessionState::Stopped);
        assert_eq!(session.summary.as_deref(), Some("a summary"));
        let messages = store.messages("s1", true).await.unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].0, 41);
        let tool_calls = store.tool_calls("s1").await.unwrap();
        assert_eq!(tool_calls.len(), 1);
        assert_eq!(tool_calls[0].id, 42);
        assert_eq!(tool_calls[0].call_id, "c1");
        let ask = store.get_pending_ask("s1").await.unwrap().unwrap();
        assert_eq!(ask.origin_leaf, "s3");
        assert_eq!(ask.ask_message_id, 41);
        let model_calls = store.model_calls("s1").await.unwrap();
        assert_eq!(model_calls.len(), 1);
        assert_eq!(model_calls[0].id, 43);
        assert_eq!(model_calls[0].cached_input_tokens, Some(2));
        assert_eq!(model_calls[0].cost, Some(0.5));
        let events = store.events_after("s1", 0).await.unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, 44);
        let repos = store.list_skill_repos().await.unwrap();
        assert_eq!(repos.len(), 1);
        assert_eq!(repos[0].package_count, 1);
        let (instructions, references) = store
            .load_skill_package("github.com/o/skills/skills/review")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(instructions, "Review the change.");
        assert_eq!(references, vec!["a.md".to_string()]);
        assert_eq!(
            store
                .read_skill_reference("github.com/o/skills/skills/review", "a.md")
                .await
                .unwrap()
                .as_deref(),
            Some("reference text")
        );
        let subscriptions = store.push_subscriptions().await.unwrap();
        assert_eq!(subscriptions.len(), 1);
        assert_eq!(subscriptions[0].user_id, IMPORTED_OWNER);
        let files = store.tree_files("s1").await.unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].lines, Some((3, 1)));
        let server = store.load_mcp_server("docs").await.unwrap().unwrap();
        assert_eq!(server.url, "https://mcp.example");
        assert_eq!(server.bearer_token.as_deref(), Some("token-1"));
        assert_eq!(
            store.secret_value("GITHUB_TOKEN").await.unwrap().as_deref(),
            Some("secret-value")
        );
        assert_eq!(store.list_secrets().await.unwrap()[0].uses, 3);
        assert_eq!(
            store.reader_seen_at_ms(IMPORTED_OWNER).await.unwrap(),
            Some(9000)
        );
        let decisions = store.all_decisions().await.unwrap();
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].id, 46);
        assert_eq!(decisions[0].options_considered, vec!["SQLite".to_string()]);

        let server = connect_as_server(&database.database).await;
        let push_key: Vec<u8> = server
            .query_one("SELECT pkcs8 FROM push_key WHERE id = 1", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(push_key, vec![1, 2]);
        for (sql, plain) in [
            ("SELECT value FROM secrets", "secret-value"),
            ("SELECT bearer_token FROM mcp_servers", "token-1"),
        ] {
            let stored: Vec<u8> = server.query_one(sql, &[]).await.unwrap().get(0);
            assert!(
                !stored
                    .windows(plain.len())
                    .any(|window| window == plain.as_bytes()),
                "{plain} is stored plain"
            );
        }
        let created_by: String = server
            .query_one("SELECT created_by FROM sessions WHERE id = 's1'", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(created_by, IMPORTED_OWNER);
        let invitation_team: String = server
            .query_one(
                "SELECT team_id FROM invitations WHERE code_hash = $1 AND kind = 'service'",
                &[&imported.invitation.hash()],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(invitation_team, imported.team_id.as_str());
    }

    #[tokio::test]
    async fn each_identity_sequence_continues_after_the_largest_imported_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = old_store(&dir);
        let database = migrated_database().await;
        import_store(
            &Directory::new(database.pool.clone()),
            &test_master_key(),
            &path,
        )
        .await
        .unwrap();

        let server = connect_as_server(&database.database).await;
        for (table, column, imported_id) in IDENTITY_IDS {
            let next: i64 = server
                .query_one(
                    &format!("SELECT nextval(pg_get_serial_sequence('{table}', '{column}'))"),
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            assert!(next > *imported_id, "{table}.{column} gave {next}");
        }
    }

    #[tokio::test]
    async fn a_second_import_of_the_same_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = old_store(&dir);
        let database = migrated_database().await;
        let directory = Directory::new(database.pool.clone());
        import_store(&directory, &test_master_key(), &path)
            .await
            .unwrap();
        let wal = std::fs::metadata(dir.path().join("store.db-wal")).map_or(0, |wal| wal.len());
        assert_eq!(wal, 0, "the import leaves no changes in a -wal file");

        // The same file under another name of its path.
        let same_file = dir.path().join(".").join("store.db");
        let error = import_store(&directory, &test_master_key(), &same_file)
            .await
            .err()
            .expect("a second import must be refused");

        assert!(
            matches!(
                error,
                AdminImportError::Import(ImportError::AlreadyImported { .. })
            ),
            "{error:?}"
        );
        assert_eq!(directory.teams().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_store_with_a_wal_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = old_store(&dir);
        let open = Connection::open(&path).unwrap();
        open.execute("UPDATE reader SET seen_at_ms = 1", [])
            .unwrap();
        let wal = std::fs::metadata(dir.path().join("store.db-wal")).unwrap();
        assert!(wal.len() > 0);
        let database = migrated_database().await;
        let directory = Directory::new(database.pool.clone());

        let error = import_store(&directory, &test_master_key(), &path)
            .await
            .err()
            .expect("the import must be refused");

        assert!(matches!(error, AdminImportError::StoreStillOpen { .. }));
        assert!(directory.teams().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_import_warns_when_the_database_has_a_different_push_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = old_store(&dir);
        let database = migrated_database().await;
        Directory::new(database.pool.clone())
            .keep_push_key(vec![9])
            .await
            .unwrap();
        let config = ControlConfig {
            database_url: app_url(&database.database),
            public_url: Some("https://bosun.example.com".to_string()),
            ..ControlConfig::default()
        };

        let output = run_admin_import(&config, &test_master_key(), &path)
            .await
            .unwrap();

        assert!(output.ends_with(PUSH_KEY_WARNING));
    }

    #[tokio::test]
    async fn a_file_that_is_not_a_bosun_store_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let database = migrated_database().await;
        let directory = Directory::new(database.pool.clone());
        let other_database = dir.path().join("other.db");
        Connection::open(&other_database)
            .unwrap()
            .execute_batch("CREATE TABLE notes (text TEXT)")
            .unwrap();
        let text_file = dir.path().join("notes.txt");
        std::fs::write(
            &text_file,
            "not a database, but long enough to have a header",
        )
        .unwrap();

        for path in [other_database, text_file] {
            let error = import_store(&directory, &test_master_key(), &path)
                .await
                .err()
                .expect("the import must be refused");
            assert!(
                matches!(error, AdminImportError::NotABosunStore { .. }),
                "{}: {error:?}",
                path.display()
            );
        }
        assert!(directory.teams().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_store_without_later_columns_imports_with_the_values_the_old_store_gave() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE sessions (id TEXT PRIMARY KEY, node TEXT NOT NULL, repo_url TEXT,
                   git_ref TEXT, dir TEXT NOT NULL, model TEXT NOT NULL,
                   permission TEXT NOT NULL, state TEXT NOT NULL,
                   created_at_secs INTEGER NOT NULL, prompt TEXT);
                 INSERT INTO sessions VALUES ('s1', 'alpha', NULL, NULL, '/w', 'm',
                   '\"read_only\"', '\"stopped\"', 100, NULL);
                 CREATE TABLE pending_asks (session_id TEXT PRIMARY KEY, child_id TEXT NOT NULL,
                   question TEXT NOT NULL, ask_message_id INTEGER NOT NULL);
                 INSERT INTO pending_asks VALUES ('s1', 's2', 'which one?', 1);",
            )
            .unwrap();
        let database = migrated_database().await;

        let imported = import_store(
            &Directory::new(database.pool.clone()),
            &test_master_key(),
            &path,
        )
        .await
        .unwrap();

        let store = store_of(&database, &imported);
        let session = store.get_session("s1").await.unwrap().unwrap();
        assert_eq!(session.owner_id, "s1");
        assert_eq!(session.allowed_tools, "*");
        assert_eq!(session.mcp_servers, "");
        assert_eq!(session.persona, None);
        let ask = store.get_pending_ask("s1").await.unwrap().unwrap();
        assert_eq!(ask.origin_leaf, "s2");
    }

    #[tokio::test]
    async fn an_import_without_public_url_fails_before_it_imports() {
        let dir = tempfile::tempdir().unwrap();
        let path = old_store(&dir);
        let database = migrated_database().await;
        let config = ControlConfig {
            database_url: app_url(&database.database),
            ..ControlConfig::default()
        };

        let error = run_admin_import(&config, &test_master_key(), &path)
            .await
            .unwrap_err();

        assert!(matches!(error, AdminImportError::PublicUrlMissing(_)));
        let directory = Directory::new(database.pool.clone());
        assert!(directory.teams().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_import_prints_an_invitation_link_under_public_url() {
        let dir = tempfile::tempdir().unwrap();
        let path = old_store(&dir);
        let database = migrated_database().await;
        let config = ControlConfig {
            database_url: app_url(&database.database),
            public_url: Some("https://bosun.example.com/".to_string()),
            ..ControlConfig::default()
        };

        let link = run_admin_import(&config, &test_master_key(), &path)
            .await
            .unwrap();

        let code = link
            .strip_prefix("https://bosun.example.com/invite/")
            .expect("the link starts with public_url and /invite/");
        assert_eq!(code.len(), 26, "only the link is printed");
    }
}
