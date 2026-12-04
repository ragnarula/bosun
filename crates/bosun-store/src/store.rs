//! The control plane's SQLite session store. Synchronous rusqlite calls
//! wrapped for async use: every method runs its work on a blocking thread and
//! returns a future, so the store is usable from axum handlers and the agent
//! loop.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::SystemTime;

use anyhow::Context;
use bosun_common::ask::Ask;
use bosun_common::crew::FileChange;
use bosun_common::crew::FileOp;
use bosun_common::crew::MAX_FILES;
use bosun_common::crew::record_file;
use bosun_common::decision::Decision;
use bosun_common::decision::DecisionMade;
use bosun_common::decision::DecisionMoves;
use bosun_common::decision::DecisionState;
use bosun_common::decision::MAX_TITLE_CHARS;
use bosun_common::decision::MAX_TREE_DECISIONS;
use bosun_common::decision::NewDecision;
use bosun_common::decision::change_message;
use bosun_common::decision::chat_instructions;
use bosun_common::decision::chat_window;
use bosun_common::mcp::McpAuth;
use bosun_common::mcp::McpServer;
use bosun_common::mcp::McpServerSecret;
use bosun_common::secrets::Redactor;
use bosun_common::secrets::SecretEnv;
use bosun_common::secrets::SecretInfo;
use bosun_common::session::ActivityAt;
use bosun_common::session::Block;
use bosun_common::session::Event;
use bosun_common::session::InterruptCause;
use bosun_common::session::Message;
use bosun_common::session::Permission;
use bosun_common::session::Role;
use bosun_common::session::Session;
use bosun_common::session::SessionOverview;
use bosun_common::session::SessionState;
use bosun_common::session::TaskCounts;
use bosun_common::skills::SkillAd;
use bosun_common::skills::SkillPackage;
use bosun_common::skills::SkillRepo;
use rusqlite::OptionalExtension;
use rusqlite::params;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use thiserror::Error;
use tracing::warn;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("internal error")]
    Internal(#[from] anyhow::Error),
    #[error("session {id} was not found")]
    SessionNotFound { id: String },

    #[error("session {id} is no longer forkable: it is {state}")]
    ForkSourceChanged { id: String, state: String },
    #[error("skill repo {repo} already exists")]
    RepoAlreadyExists { repo: String },
    #[error("skill repo {repo} was not found")]
    RepoNotFound { repo: String },
    #[error("MCP server {name} already exists")]
    McpServerAlreadyExists { name: String },
    #[error("MCP server {name} was not found")]
    McpServerNotFound { name: String },
    #[error("secret {name} was not found")]
    SecretNotFound { name: String },
    #[error(
        "skill package {address} belongs to repo {package_repo}, not the repo being replaced ({repo})"
    )]
    PackageRepoMismatch {
        repo: String,
        address: String,
        package_repo: String,
    },
}

/// One recorded model call. `started_at_secs` is when the call was appended.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ModelCall {
    pub id: i64,
    pub session_id: String,
    pub model: String,
    pub provider: String,
    pub kind: String,
    pub input_tokens: Option<u64>,
    /// How many of `input_tokens` the provider read from its prompt cache.
    /// `None` when the provider did not report it.
    pub cached_input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cost: Option<f64>,
    pub started_at_secs: i64,
}

/// One recorded tool call. `result` and `is_error` are set by
/// `complete_tool_call`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: i64,
    pub session_id: String,
    pub call_id: String,
    pub name: String,
    pub args: Value,
    pub result: Option<Value>,
    pub is_error: bool,
}

/// A session's pending raised ask, one per session that raised: the session
/// that surfaced a question awaits its answer. The row names the DIRECT child
/// whose question the session raised, at every level: the one-pending-raise
/// gate's refusal names that child, `message_child` to it clears the row, and
/// its next authored event proves the question closed and clears the row too.
/// `origin_leaf` is the session whose own question the raise carries — where
/// a user's answer routes — which at the root is not the direct child when
/// the question was re-raised up a chain. `ask_message_id` is the surfaced
/// Ask block's row in the raiser's own thread, so the answer can be recorded
/// on it. The row outlives compaction, which archives the Ask block without
/// deleting it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingAsk {
    pub session_id: String,
    pub child_id: String,
    pub origin_leaf: String,
    pub question: String,
    pub ask_message_id: i64,
}

/// A session and its window's messages, read together: what a fork copies.
#[derive(Debug, Clone)]
pub struct ForkSource {
    pub session: Session,
    pub window: Vec<(i64, Message)>,
}

/// One page of a session's events, oldest first, and whether the session has
/// events older than the page.
#[derive(Debug, Clone)]
pub struct EventsPage {
    pub events: Vec<(i64, Event)>,
    pub more: bool,
}

/// A browser's push subscription: the push service's endpoint and the keys a
/// message to it is encrypted with, base64url as the browser gives them, and
/// the origin of the pane that subscribed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushSubscription {
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
    pub origin: String,
}

/// Which events a read covers: one session's, or every session's in one tree.
#[derive(Debug, Clone)]
pub enum EventScope {
    /// The session with this id.
    Session(String),
    /// Every session whose `owner_id` is this root's id, the root included.
    Tree(String),
}

impl EventScope {
    /// The SQL condition on `events` that selects the scope, with the scope's
    /// key bound as `?1`.
    fn filter(&self) -> &'static str {
        match self {
            EventScope::Session(_) => "session_id = ?1",
            EventScope::Tree(_) => "session_id IN (SELECT id FROM sessions WHERE owner_id = ?1)",
        }
    }

    fn key(&self) -> &str {
        match self {
            EventScope::Session(id) | EventScope::Tree(id) => id,
        }
    }
}

/// One stored event with the session that wrote it.
#[derive(Debug, Clone)]
pub struct ScopedEvent {
    pub seq: i64,
    pub session_id: String,
    pub event: Event,
}

/// A scope's events in seq order. `last_seq` is the newest seq read, counting
/// the rows skipped because their payload does not parse, so a cursor set to
/// it moves past them. None when no row was read.
#[derive(Debug, Clone)]
pub struct ScopedEvents {
    pub events: Vec<ScopedEvent>,
    pub last_seq: Option<i64>,
}

/// A page of a scope's events, as `EventsPage` is for one session.
#[derive(Debug, Clone)]
pub struct ScopedEventsPage {
    pub events: Vec<ScopedEvent>,
    pub more: bool,
    /// As `ScopedEvents::last_seq`.
    pub last_seq: Option<i64>,
}

/// What routing a user's answer to a pending raised ask did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteAnswer {
    /// No raised ask was pending; the answer was not routed to a session.
    NoBinding,
    /// The answer was appended to the origin leaf's thread; the caller must
    /// wake that leaf's loop.
    Routed { leaf_id: String },
    /// The origin leaf is gone; the stale binding was cleared and the answer
    /// was not routed.
    LeafGone { leaf_id: String },
}

/// What a chat about a decision starts from, read in one call: the decision,
/// the session that made it, and that session's window cut at the decision.
#[derive(Debug, Clone)]
pub struct DecisionChatSource {
    pub decision: Decision,
    pub maker: Session,
    pub window: Vec<(i64, Message)>,
}

/// What a request to open the chat about a decision did.
#[derive(Debug, Clone, PartialEq)]
pub enum DecisionChatOpen {
    NotFound,
    /// The reader changed the decision, which ends its chat.
    Changed,
    /// The decision already has a chat, in this session.
    Exists {
        chat_id: String,
    },
    /// The chat now exists, and the decision names it.
    Opened(Decision),
}

/// What a request to move a decision to another state did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecisionStateChange {
    NotFound,
    /// The decision's state cannot become the one asked for.
    Refused {
        from: DecisionState,
    },
    Changed(Decision),
}

/// The sessions table is the source of truth for sessions; the node registry
/// keeps only liveness. rusqlite's Connection is not Sync, so one connection
/// is shared behind a std Mutex and serialized through it.
#[derive(Clone)]
pub struct Store {
    conn: Arc<Mutex<rusqlite::Connection>>,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS sessions (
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
CREATE TABLE IF NOT EXISTS messages (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id TEXT NOT NULL,
  role TEXT NOT NULL,
  block TEXT NOT NULL,
  archived INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS tool_calls (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id TEXT NOT NULL,
  call_id TEXT NOT NULL,
  name TEXT NOT NULL,
  args TEXT NOT NULL,
  result TEXT,
  is_error INTEGER NOT NULL DEFAULT 0,
  UNIQUE(session_id, call_id)
);
CREATE TABLE IF NOT EXISTS pending_asks (
  session_id TEXT PRIMARY KEY,
  child_id TEXT NOT NULL,
  origin_leaf TEXT NOT NULL,
  question TEXT NOT NULL,
  ask_message_id INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS model_calls (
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
CREATE TABLE IF NOT EXISTS events (
  seq INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id TEXT NOT NULL,
  payload TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_events_session ON events(session_id, seq);
CREATE INDEX IF NOT EXISTS idx_messages_session ON messages(session_id, id);
CREATE TABLE IF NOT EXISTS skill_repos (
  repo TEXT PRIMARY KEY,
  host TEXT NOT NULL DEFAULT 'github.com',
  ref TEXT,
  sha TEXT,
  enabled INTEGER NOT NULL DEFAULT 1,
  added_at_secs INTEGER NOT NULL,
  updated_at_secs INTEGER,
  last_error TEXT
);
CREATE TABLE IF NOT EXISTS skill_packages (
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
CREATE INDEX IF NOT EXISTS idx_skill_packages_name ON skill_packages(name);
CREATE INDEX IF NOT EXISTS idx_skill_packages_repo ON skill_packages(repo);
CREATE TABLE IF NOT EXISTS skill_references (
  package TEXT NOT NULL,
  path TEXT NOT NULL,
  content TEXT NOT NULL,
  PRIMARY KEY (package, path)
);
CREATE TABLE IF NOT EXISTS push_subscriptions (
  endpoint TEXT PRIMARY KEY,
  p256dh TEXT NOT NULL,
  auth TEXT NOT NULL,
  origin TEXT NOT NULL,
  added_at_secs INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS push_key (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  pkcs8 BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS tree_files (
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
CREATE INDEX IF NOT EXISTS idx_tree_files_root ON tree_files(root_id, id);
CREATE TABLE IF NOT EXISTS mcp_servers (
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
CREATE TABLE IF NOT EXISTS secrets (
  name TEXT PRIMARY KEY,
  value TEXT NOT NULL,
  created_at_secs INTEGER NOT NULL,
  updated_at_secs INTEGER NOT NULL,
  last_used_at_secs INTEGER,
  uses INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS reader (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  seen_at_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS decisions (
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
CREATE INDEX IF NOT EXISTS idx_decisions_root ON decisions(root_id, id);
";

impl Store {
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create data directory {}", parent.display()))?;
        }
        let conn = rusqlite::Connection::open(path).context("failed to open database")?;
        conn.pragma_update(None, "journal_mode", "WAL")
            .context("failed to enable WAL mode")?;
        // Deletions of sessions remove dependent rows explicitly in
        // remove_session, so foreign keys stay off.
        conn.pragma_update(None, "foreign_keys", "OFF")
            .context("failed to disable foreign keys")?;
        conn.execute_batch(SCHEMA)
            .context("failed to create tables")?;
        // Additive migrations for databases created by an older schema. The
        // column list is checked first, so the migration does not depend on
        // the wording of SQLite's duplicate-column error. Old rows then mean
        // what the defaults say: '*' for allowed_tools, no persona, no MCP
        // servers, and, for rows older than the session tree, no parent and
        // the session as its own owner.
        if !column_exists(&conn, "sessions", "allowed_tools")? {
            conn.execute(
                "ALTER TABLE sessions ADD COLUMN allowed_tools TEXT NOT NULL DEFAULT '*'",
                [],
            )
            .context("failed to add the allowed_tools column")?;
        }
        if !column_exists(&conn, "sessions", "mcp_servers")? {
            conn.execute(
                "ALTER TABLE sessions ADD COLUMN mcp_servers TEXT NOT NULL DEFAULT ''",
                [],
            )
            .context("failed to add the mcp_servers column")?;
        }
        if !column_exists(&conn, "sessions", "persona")? {
            conn.execute("ALTER TABLE sessions ADD COLUMN persona TEXT", [])
                .context("failed to add the persona column")?;
        }
        if !column_exists(&conn, "sessions", "parent_id")? {
            conn.execute("ALTER TABLE sessions ADD COLUMN parent_id TEXT", [])
                .context("failed to add the parent_id column")?;
        }
        if !column_exists(&conn, "sessions", "owner_id")? {
            // SQLite cannot add a NOT NULL column without a constant default,
            // so the column is added nullable and existing rows are backfilled
            // with their own id: every pre-tree session is a root and owns
            // itself. New rows always carry an owner.
            conn.execute("ALTER TABLE sessions ADD COLUMN owner_id TEXT", [])
                .context("failed to add the owner_id column")?;
            conn.execute(
                "UPDATE sessions SET owner_id = id WHERE owner_id IS NULL",
                [],
            )
            .context("failed to backfill the owner_id column")?;
        }
        if !column_exists(&conn, "sessions", "interrupt_cause")? {
            conn.execute("ALTER TABLE sessions ADD COLUMN interrupt_cause TEXT", [])
                .context("failed to add the interrupt_cause column")?;
        }
        if !column_exists(&conn, "sessions", "summary")? {
            conn.execute("ALTER TABLE sessions ADD COLUMN summary TEXT", [])
                .context("failed to add the summary column")?;
        }
        if !column_exists(&conn, "sessions", "todos")? {
            conn.execute("ALTER TABLE sessions ADD COLUMN todos TEXT", [])
                .context("failed to add the todos column")?;
        }
        if !column_exists(&conn, "pending_asks", "origin_leaf")? {
            // Rows written before the origin column held the origin leaf in
            // child_id, so the leaf is copied over. The direct child such a
            // row raised is not recoverable, but the column's job — naming
            // where a user's answer routes — is what child_id held.
            conn.execute("ALTER TABLE pending_asks ADD COLUMN origin_leaf TEXT", [])
                .context("failed to add the origin_leaf column")?;
            conn.execute(
                "UPDATE pending_asks SET origin_leaf = child_id WHERE origin_leaf IS NULL",
                [],
            )
            .context("failed to backfill the origin_leaf column")?;
        }
        if !column_exists(&conn, "mcp_servers", "oauth_scope")? {
            // A server authorized before the scope was stored has no record
            // of what its token was granted for, so a step-up asks only for
            // the challenge's scope.
            conn.execute("ALTER TABLE mcp_servers ADD COLUMN oauth_scope TEXT", [])
                .context("failed to add the oauth_scope column")?;
        }
        if !column_exists(&conn, "model_calls", "cached_input_tokens")? {
            // A call recorded before the column existed has no cache count,
            // which NULL states.
            conn.execute(
                "ALTER TABLE model_calls ADD COLUMN cached_input_tokens INTEGER",
                [],
            )
            .context("failed to add the cached_input_tokens column")?;
        }
        if !column_exists(&conn, "decisions", "at_message_id")? {
            // A decision recorded before the column has no row to cut its
            // chat at, which NULL states: its chat copies the whole window.
            conn.execute("ALTER TABLE decisions ADD COLUMN at_message_id INTEGER", [])
                .context("failed to add the at_message_id column")?;
        }
        if !column_exists(&conn, "decisions", "chat_session_id")? {
            conn.execute("ALTER TABLE decisions ADD COLUMN chat_session_id TEXT", [])
                .context("failed to add the chat_session_id column")?;
        }
        // A database from an older release can hold tables that nothing
        // reads.
        conn.execute_batch(
            "DROP TABLE IF EXISTS merged_lanes;
             DROP TABLE IF EXISTS persona_avatars;",
        )
        .context("failed to drop the unused tables")?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Runs `f` against the shared connection on a blocking thread.
    async fn with_conn<T, F>(&self, f: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: FnOnce(&mut rusqlite::Connection) -> Result<T, anyhow::Error> + Send + 'static,
    {
        blocking(self.conn.clone(), f).await
    }

    /// Runs `f` on the shared connection after checking the session exists.
    async fn with_session<T, F>(&self, session_id: &str, f: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: FnOnce(&mut rusqlite::Connection, &str) -> Result<T, anyhow::Error> + Send + 'static,
    {
        let session_id = session_id.to_string();
        blocking(self.conn.clone(), move |conn| {
            ensure_session_exists(conn, &session_id)?;
            f(conn, &session_id)
        })
        .await
    }

    /// Runs `f` on the shared connection after checking the skill repo row
    /// exists, so writes to a repo or its packages fail with `RepoNotFound`
    /// instead of silently succeeding or inserting orphan rows.
    async fn with_skill_repo<T, F>(&self, repo: &str, f: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: FnOnce(&mut rusqlite::Connection, &str) -> Result<T, anyhow::Error> + Send + 'static,
    {
        let repo = repo.to_string();
        blocking(self.conn.clone(), move |conn| {
            ensure_skill_repo_exists(conn, &repo)?;
            f(conn, &repo)
        })
        .await
    }

    pub async fn create_session(&self, session: &Session) -> Result<(), StoreError> {
        let session = session.clone();
        self.with_conn(move |conn| {
            insert_session(conn, &session)?;
            Ok(())
        })
        .await
    }

    /// The two answers a fork needs, from one moment: the session's row and its
    /// window's messages. The caller holds those and copies exactly them, so what
    /// the fork carries is what the state check saw — not whatever the original
    /// appended while the clone ran, and not a row another writer rewrote in
    /// place in the meantime.
    pub async fn fork_source(&self, session_id: &str) -> Result<Option<ForkSource>, StoreError> {
        let session_id = session_id.to_string();
        self.with_conn(move |conn| {
            let Some(session) = read_session(conn, &session_id)? else {
                return Ok(None);
            };
            let window = read_window(conn, &session_id)?;
            Ok(Some(ForkSource { session, window }))
        })
        .await
    }

    /// Forks a session's thread into `fork`, in one transaction: the fork's own
    /// row, the rows `window` names, and the tool-call rows those messages carry.
    /// The original is not written to — it keeps its thread, its events and no
    /// note that it was forked — so the two sessions are independent from here
    /// on.
    ///
    /// The rows are the caller's, taken from a [`Store::fork_source`] read: the
    /// copy is that snapshot and nothing newer. The transaction re-checks that
    /// the session is still waiting for input, because a session that stopped,
    /// or was interrupted, while the fork's clone ran is no longer forkable and
    /// must not be copied silently. The copied messages land as the fork's own
    /// message events, so the fork's readers replay the thread it started from:
    /// the original's active thread, which for a compacted session is its kept
    /// rows with the summary that closed them. Returns how many messages were
    /// copied.
    pub async fn fork_session(
        &self,
        fork: &Session,
        original_id: &str,
        window: &[(i64, Message)],
    ) -> Result<usize, StoreError> {
        let fork = fork.clone();
        let original_id = original_id.to_string();
        let window = window.to_vec();
        self.with_conn(move |conn| {
            let tx = transaction(conn)?;
            let state: Option<String> = {
                let mut stmt = tx
                    .prepare("SELECT state FROM sessions WHERE id = ?1")
                    .context("failed to prepare the source state query")?;
                let mut rows = stmt
                    .query([&original_id])
                    .context("failed to query the source state")?;
                match rows.next().context("failed to read the source state")? {
                    Some(row) => Some(row.get(0).context("failed to read the source state")?),
                    None => None,
                }
            };
            // A source that vanished while the clone ran is gone rather than
            // unforkable: the caller reports it the way the first check does.
            let Some(state) = state else {
                return Err(anyhow::Error::new(StoreError::SessionNotFound {
                    id: original_id.clone(),
                }));
            };
            let state: SessionState =
                serde_json::from_str(&state).context("failed to parse the source state")?;
            if state != SessionState::WaitingForInput {
                return Err(anyhow::Error::new(StoreError::ForkSourceChanged {
                    id: original_id.clone(),
                    state: state.as_str().to_string(),
                }));
            }
            insert_session(&tx, &fork)?;
            let copied: Vec<Message> = window.iter().map(|(_, message)| message.clone()).collect();
            for message in &copied {
                insert_message(&tx, &fork.id, message)?;
            }
            copy_tool_calls(&tx, &fork.id, &original_id, &copied)?;
            tx.commit().context("failed to commit the fork")?;
            Ok(copied.len())
        })
        .await
    }

    pub async fn get_session(&self, id: &str) -> Result<Option<Session>, StoreError> {
        let id = id.to_string();
        self.with_conn(move |conn| read_session(conn, &id)).await
    }

    /// Every session, the chats about decisions included.
    pub async fn list_sessions(&self) -> Result<Vec<Session>, StoreError> {
        self.with_conn(move |conn| read_sessions(conn, "1 = 1", []))
            .await
    }

    /// Every session the reader works with: every session but the chats
    /// about decisions, which belong to their decisions.
    pub async fn list_work_sessions(&self) -> Result<Vec<Session>, StoreError> {
        self.with_conn(move |conn| read_sessions(conn, NOT_A_DECISION_CHAT, []))
            .await
    }

    /// The sessions of the tree `root_id`, the root included, ordered by id.
    pub async fn tree_sessions(&self, root_id: &str) -> Result<Vec<Session>, StoreError> {
        let root_id = root_id.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {SESSION_COLUMNS} FROM sessions WHERE owner_id = ?1 ORDER BY id"
                ))
                .context("failed to prepare the tree's session query")?;
            let mut rows = stmt
                .query([root_id])
                .context("failed to query the tree's sessions")?;
            let mut sessions = Vec::new();
            while let Some(row) = rows.next().context("failed to read session row")? {
                sessions.push(session_from_row(row)?);
            }
            Ok(sessions)
        })
        .await
    }

    /// The sessions `parent_id` spawned, ordered by id. The loop reads this
    /// per wake to build the parent's manifest of live children.
    pub async fn child_sessions(&self, parent_id: &str) -> Result<Vec<Session>, StoreError> {
        let parent_id = parent_id.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {SESSION_COLUMNS} FROM sessions WHERE parent_id = ?1 ORDER BY id"
                ))
                .context("failed to prepare child session query")?;
            let mut rows = stmt
                .query([parent_id])
                .context("failed to query child sessions")?;
            let mut sessions = Vec::new();
            while let Some(row) = rows.next().context("failed to read session row")? {
                sessions.push(session_from_row(row)?);
            }
            Ok(sessions)
        })
        .await
    }

    /// Updates the session state and emits the matching `Event::State` in one
    /// transaction, so the SSE stream and the sessions table never diverge.
    /// Callers must not append the event separately.
    pub async fn set_state(&self, id: &str, state: SessionState) -> Result<(), StoreError> {
        self.with_session(id, move |conn, session_id| {
            let tx = transaction(conn)?;
            set_state_tx(&tx, session_id, state)?;
            tx.commit().context("failed to commit state change")?;
            Ok(())
        })
        .await
    }

    /// Marks the session interrupted, recording why, and emits the matching
    /// `Event::State` in one transaction, so the SSE stream, the sessions
    /// table and the recorded cause never diverge. Callers must not append
    /// the event separately. A later `set_state` keeps the recorded cause,
    /// which is why the session was last interrupted.
    pub async fn mark_interrupted(
        &self,
        id: &str,
        cause: InterruptCause,
    ) -> Result<(), StoreError> {
        self.with_session(id, move |conn, session_id| {
            let cause_json = serde_json::to_string(&cause)?;
            let tx = transaction(conn)?;
            tx.execute(
                "UPDATE sessions SET state = ?1, interrupt_cause = ?2 WHERE id = ?3",
                params![
                    serde_json::to_string(&SessionState::Interrupted)?,
                    cause_json,
                    session_id,
                ],
            )
            .context("failed to mark the session interrupted")?;
            append_event(
                &tx,
                session_id,
                "state",
                &Event::State {
                    at_ms: Some(bosun_common::time::unix_ms(SystemTime::now())),
                    state: SessionState::Interrupted,
                    interrupt_cause: Some(cause),
                },
            )?;
            tx.commit().context("failed to commit the interrupt")?;
            Ok(())
        })
        .await
    }

    /// Updates the session permission and emits the matching
    /// `Event::Permission` in one transaction. Callers must not append the
    /// event separately.
    pub async fn set_permission(&self, id: &str, permission: Permission) -> Result<(), StoreError> {
        self.with_session(id, move |conn, session_id| {
            let permission_json = serde_json::to_string(&permission)?;
            let tx = transaction(conn)?;
            tx.execute(
                "UPDATE sessions SET permission = ?1 WHERE id = ?2",
                params![permission_json, session_id],
            )
            .context("failed to update session permission")?;
            append_event(
                &tx,
                session_id,
                "permission",
                &Event::Permission {
                    at_ms: Some(bosun_common::time::unix_ms(SystemTime::now())),
                    permission,
                },
            )?;
            tx.commit().context("failed to commit permission change")?;
            Ok(())
        })
        .await
    }

    /// Applies a persona switch: the session's persona, model, permission and
    /// allowed-tools spec are replaced in one transaction, so the event
    /// stream and the sessions table never diverge. The `persona` event is
    /// always emitted; when the new permission differs from the stored one,
    /// the matching `Event::Permission` is emitted in the same transaction.
    /// Callers must not append either event separately.
    pub async fn switch_persona(
        &self,
        id: &str,
        persona: &str,
        model: &str,
        permission: Permission,
        allowed_tools: &str,
    ) -> Result<(), StoreError> {
        let persona = persona.to_string();
        let model = model.to_string();
        let allowed_tools = allowed_tools.to_string();
        self.with_session(id, move |conn, session_id| {
            let permission_json = serde_json::to_string(&permission)?;
            let tx = transaction(conn)?;
            let previous: String = tx
                .query_row(
                    "SELECT permission FROM sessions WHERE id = ?1",
                    [session_id],
                    |row| row.get(0),
                )
                .context("failed to read the stored permission")?;
            tx.execute(
                "UPDATE sessions SET persona = ?1, model = ?2, permission = ?3, allowed_tools = ?4
                 WHERE id = ?5",
                params![persona, model, permission_json, allowed_tools, session_id],
            )
            .context("failed to update the session persona")?;
            append_event(
                &tx,
                session_id,
                "persona",
                &Event::Persona {
                    at_ms: Some(bosun_common::time::unix_ms(SystemTime::now())),
                    persona,
                },
            )?;
            if previous != permission_json {
                append_event(
                    &tx,
                    session_id,
                    "permission",
                    &Event::Permission {
                        at_ms: Some(bosun_common::time::unix_ms(SystemTime::now())),
                        permission,
                    },
                )?;
            }
            tx.commit().context("failed to commit persona change")?;
            Ok(())
        })
        .await
    }

    /// Records the model's description of the session: what it is for and
    /// what it is doing now. It is a field of the session row, not a
    /// transcript message, so the thread and the model's context are
    /// untouched. No event is written: a client reads the summary from the
    /// session list it already fetches.
    pub async fn set_summary(&self, id: &str, summary: &str) -> Result<(), StoreError> {
        let summary = summary.to_string();
        self.with_session(id, move |conn, session_id| {
            conn.execute(
                "UPDATE sessions SET summary = ?1 WHERE id = ?2",
                params![summary, session_id],
            )
            .context("failed to update the session summary")?;
            Ok(())
        })
        .await
    }

    /// Replaces the session's task list and appends the matching
    /// `Event::Todos` in one transaction, so a client following the stream and
    /// a loop reading the row back after a restart see the same list.
    pub async fn set_todos(&self, id: &str, items: &[Value]) -> Result<(), StoreError> {
        let items = items.to_vec();
        self.with_session(id, move |conn, session_id| {
            let tx = transaction(conn)?;
            tx.execute(
                "UPDATE sessions SET todos = ?1 WHERE id = ?2",
                params![serde_json::to_string(&items)?, session_id],
            )
            .context("failed to update the session task list")?;
            append_event(
                &tx,
                session_id,
                "todos",
                &Event::Todos {
                    at_ms: Some(bosun_common::time::unix_ms(SystemTime::now())),
                    items,
                },
            )?;
            tx.commit().context("failed to commit the task list")?;
            Ok(())
        })
        .await
    }

    /// The session's task list as `todowrite` last replaced it; empty when it
    /// never wrote one.
    pub async fn todos(&self, id: &str) -> Result<Vec<Value>, StoreError> {
        self.with_session(id, move |conn, session_id| {
            let todos: Option<String> = conn
                .query_row(
                    "SELECT todos FROM sessions WHERE id = ?1",
                    [session_id],
                    |row| row.get(0),
                )
                .context("failed to read the session task list")?;
            match todos {
                Some(text) => {
                    Ok(serde_json::from_str(&text).context("failed to parse the task list")?)
                }
                None => Ok(Vec::new()),
            }
        })
        .await
    }

    /// Appends the message and the matching `Event::Message` in one
    /// transaction, so the SSE stream and the transcript never diverge.
    pub async fn append_message(
        &self,
        session_id: &str,
        role: Role,
        block: &Block,
    ) -> Result<i64, StoreError> {
        Ok(self
            .append_message_as_stored(session_id, role, block)
            .await?
            .0)
    }

    /// `append_message`, returning the message as stored as well: a tool
    /// result comes back with its secret values replaced.
    pub async fn append_message_as_stored(
        &self,
        session_id: &str,
        role: Role,
        block: &Block,
    ) -> Result<(i64, Message), StoreError> {
        let block = block.clone();
        self.with_session(session_id, move |conn, session_id| {
            let tx = transaction(conn)?;
            let stored = insert_stored_message(&tx, session_id, Message { role, block })?;
            tx.commit().context("failed to commit message")?;
            Ok(stored)
        })
        .await
    }

    /// Appends a tool result and merges each path it changed into its tree's
    /// file list, in one transaction. The tree is the session's owner. A path
    /// written again gets a new row id, so the ids order the list newest
    /// first, and only the newest `MAX_FILES` paths of a tree are kept.
    /// Returns the row's id and the message as stored, with its secret values
    /// replaced.
    pub async fn append_tool_result(
        &self,
        session_id: &str,
        message: &Message,
        files: Vec<FileChange>,
    ) -> Result<(i64, Message), StoreError> {
        let message = message.clone();
        self.with_session(session_id, move |conn, session_id| {
            let tx = transaction(conn)?;
            if !files.is_empty() {
                let root_id: String = tx
                    .query_row(
                        "SELECT owner_id FROM sessions WHERE id = ?1",
                        [session_id],
                        |row| row.get(0),
                    )
                    .context("failed to read the session's tree")?;
                for file in files {
                    merge_tree_file(&tx, &root_id, file)?;
                }
                tx.execute(
                    "DELETE FROM tree_files WHERE root_id = ?1 AND id NOT IN
                     (SELECT id FROM tree_files WHERE root_id = ?1 ORDER BY id DESC LIMIT ?2)",
                    params![root_id, MAX_FILES as i64],
                )
                .context("failed to trim the tree's files")?;
            }
            let stored = insert_stored_message(&tx, session_id, message)?;
            tx.commit().context("failed to commit the tool result")?;
            Ok(stored)
        })
        .await
    }

    /// The files the tree `root_id` changed, newest first.
    pub async fn tree_files(&self, root_id: &str) -> Result<Vec<FileChange>, StoreError> {
        let root_id = root_id.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT path, op, added, removed, by_session, at_ms, diff
                     FROM tree_files WHERE root_id = ?1 ORDER BY id DESC",
                )
                .context("failed to prepare the tree files query")?;
            let mut rows = stmt
                .query([&root_id])
                .context("failed to query the tree's files")?;
            let mut files = Vec::new();
            while let Some(row) = rows.next().context("failed to read a tree file row")? {
                files.push(tree_file_from_row(row)?);
            }
            Ok(files)
        })
        .await
    }

    /// Appends an arbitrary event. The store's own write methods emit their
    /// matching events, so this is only for events they do not produce.
    pub async fn append_event(&self, session_id: &str, event: &Event) -> Result<i64, StoreError> {
        let event = event.clone();
        self.with_session(session_id, move |conn, session_id| {
            append_event(conn, session_id, "event", &event)
        })
        .await
    }

    pub async fn events_after(
        &self,
        session_id: &str,
        after: i64,
    ) -> Result<Vec<(i64, Event)>, StoreError> {
        let events = self
            .scoped_events_after(EventScope::Session(session_id.to_string()), after)
            .await?;
        Ok(events
            .events
            .into_iter()
            .map(|event| (event.seq, event.event))
            .collect())
    }

    /// The events `scope` covers past `after`, in seq order, each with the
    /// session that wrote it. Seqs are global across sessions, so one cursor
    /// orders a whole tree.
    pub async fn scoped_events_after(
        &self,
        scope: EventScope,
        after: i64,
    ) -> Result<ScopedEvents, StoreError> {
        let read = self
            .with_conn(move |conn| {
                let mut stmt = conn
                    .prepare(&format!(
                        "SELECT seq, session_id, payload FROM events
                         WHERE {} AND seq > ?2 ORDER BY seq",
                        scope.filter()
                    ))
                    .context("failed to prepare event query")?;
                let mut rows = stmt
                    .query(params![scope.key(), after])
                    .context("failed to query events")?;
                read_event_rows(&mut rows)
            })
            .await?;
        read.log_skipped();
        Ok(ScopedEvents {
            events: read.events,
            last_seq: read.last_seq,
        })
    }

    /// The newest message event of session `id`, with its seq.
    pub async fn newest_message_event(&self, id: &str) -> Result<Option<ScopedEvent>, StoreError> {
        let id = id.to_string();
        let read = self
            .with_conn(move |conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT seq, session_id, payload FROM events
                         WHERE session_id = ?1 AND json_extract(payload, '$.kind') = 'message'
                         ORDER BY seq DESC LIMIT 1",
                    )
                    .context("failed to prepare the newest message query")?;
                let mut rows = stmt
                    .query([id])
                    .context("failed to query the newest message")?;
                read_event_rows(&mut rows)
            })
            .await?;
        read.log_skipped();
        Ok(read.events.into_iter().next())
    }

    /// The last `messages` message events before `before`, and every other
    /// event between the first of them and `before`, in seq order. With no
    /// `before` the page ends at the session's newest event. Counting message
    /// events, not all events, keeps the page the same size to a reader
    /// whatever the loop's activity and metering add between messages.
    /// `more` says whether the session has events older than the page. A page
    /// holds at least one message: an empty page would say `more` without
    /// moving back, and a reader that follows `more` would never stop.
    pub async fn events_page(
        &self,
        session_id: &str,
        before: Option<i64>,
        messages: usize,
    ) -> Result<EventsPage, StoreError> {
        let page = self
            .scoped_events_page(
                EventScope::Session(session_id.to_string()),
                before,
                messages,
            )
            .await?;
        Ok(EventsPage {
            events: page
                .events
                .into_iter()
                .map(|event| (event.seq, event.event))
                .collect(),
            more: page.more,
        })
    }

    /// `events_page` over the events `scope` covers: for a tree, the messages
    /// counted are every member's, so a page of a crew holds the newest
    /// `messages` messages whoever wrote them.
    pub async fn scoped_events_page(
        &self,
        scope: EventScope,
        before: Option<i64>,
        messages: usize,
    ) -> Result<ScopedEventsPage, StoreError> {
        let before = before.unwrap_or(i64::MAX);
        let offset = i64::try_from(messages.max(1) - 1).unwrap_or(i64::MAX);
        let (read, more) = self
            .with_conn(move |conn| {
                let filter = scope.filter();
                let key = scope.key();
                // The page starts at the oldest message it holds. When the scope
                // has fewer messages than the page, it starts at the first event.
                let start: Option<i64> = conn
                    .query_row(
                        &format!(
                            "SELECT seq FROM events
                         WHERE {filter} AND seq < ?2
                           AND json_extract(payload, '$.kind') = 'message'
                         ORDER BY seq DESC LIMIT 1 OFFSET ?3"
                        ),
                        params![key, before, offset],
                        |row| row.get(0),
                    )
                    .optional()
                    .context("failed to find the page's first message")?;
                let start = start.unwrap_or(0);
                let more: bool = conn
                    .query_row(
                        &format!("SELECT EXISTS(SELECT 1 FROM events WHERE {filter} AND seq < ?2)"),
                        params![key, start],
                        |row| row.get(0),
                    )
                    .context("failed to check for older events")?;
                let mut stmt = conn
                    .prepare(&format!(
                        "SELECT seq, session_id, payload FROM events
                     WHERE {filter} AND seq >= ?2 AND seq < ?3 ORDER BY seq"
                    ))
                    .context("failed to prepare event page query")?;
                let mut rows = stmt
                    .query(params![key, start, before])
                    .context("failed to query event page")?;
                Ok((read_event_rows(&mut rows)?, more))
            })
            .await?;
        read.log_skipped();
        Ok(ScopedEventsPage {
            events: read.events,
            more,
            last_seq: read.last_seq,
        })
    }

    /// Returns the session's messages with their row ids, in insertion order.
    /// The id lets compaction compute the archive boundary after a restart.
    pub async fn messages(
        &self,
        session_id: &str,
        include_archived: bool,
    ) -> Result<Vec<(i64, Message)>, StoreError> {
        let session_id = session_id.to_string();
        self.with_conn(move |conn| {
            let mut stmt = if include_archived {
                conn.prepare(
                    "SELECT id, role, block FROM messages WHERE session_id = ?1 ORDER BY id",
                )
            } else {
                conn.prepare(
                    "SELECT id, role, block FROM messages WHERE session_id = ?1 AND archived = 0 ORDER BY id",
                )
            }
            .context("failed to prepare message query")?;
            let mut rows = stmt.query([session_id]).context("failed to query messages")?;
            let mut messages = Vec::new();
            while let Some(row) = rows.next().context("failed to read message row")? {
                let id: i64 = row.get("id")?;
                let role: String = row.get("role")?;
                let block: String = row.get("block")?;
                messages.push((
                    id,
                    Message {
                        role: serde_json::from_str(&role).context("failed to parse role")?,
                        block: serde_json::from_str(&block).context("failed to parse block")?,
                    },
                ));
            }
            Ok(messages)
        })
        .await
    }

    pub async fn mark_archived(
        &self,
        session_id: &str,
        upto_message_id: i64,
    ) -> Result<(), StoreError> {
        self.with_session(session_id, move |conn, session_id| {
            conn.execute(
                "UPDATE messages SET archived = 1 WHERE session_id = ?1 AND id <= ?2",
                params![session_id, upto_message_id],
            )
            .context("failed to archive messages")?;
            Ok(())
        })
        .await
    }

    /// Clears a session's context: the marker row, the archive cut at it, the
    /// rows another writer appended while the turn that cleared was running
    /// (which the cut would otherwise swallow), and the fresh instructions —
    /// all in one transaction and one lock hold. No row can land between the
    /// steps and be lost, and a restart mid-clear leaves the thread as it was
    /// rather than half-cut.
    ///
    /// `own` names the rows the turn itself wrote, which the boundary retires
    /// with the history. Every other row that was in the model's window goes
    /// back into it: the session has not read those, and a clear is the
    /// session's own act, not theirs. A row that was already archived before
    /// the clear stays archived, so a clear never resurrects history.
    ///
    /// Returns the marker's id and the instructions row's id.
    pub async fn clear_context(
        &self,
        session_id: &str,
        own: &[i64],
        reason: &str,
        instructions: &str,
    ) -> Result<(i64, i64), StoreError> {
        let own: Vec<i64> = own.to_vec();
        let reason = reason.to_string();
        let instructions = instructions.to_string();
        self.with_session(session_id, move |conn, session_id| {
            let tx = transaction(conn)?;
            let marker_id = cut_context_tx(&tx, session_id, Some(&own), &reason, &instructions)?;
            let instructions_id = insert_message(
                &tx,
                session_id,
                &Message {
                    role: Role::User,
                    block: Block::Text { text: instructions },
                },
            )?;
            tx.commit().context("failed to commit the clear")?;
            Ok((marker_id, instructions_id))
        })
        .await
    }

    /// Clears a session's context for its reader: the marker row and the
    /// archive cut at it, in one transaction and one lock hold, and no
    /// instructions row — the session waits for the reader's next message,
    /// which starts the new thread. The marker records an empty `instructions`
    /// field, because the reader gives none.
    ///
    /// The cut retires every active row and restores none. Unlike the agent's
    /// clear this runs outside a turn: there is no row the session has not
    /// read to put back, and the reader's next message is a new row, above the
    /// boundary and active like any other.
    ///
    /// Returns the marker row's id.
    pub async fn clear_context_by_reader(
        &self,
        session_id: &str,
        reason: &str,
    ) -> Result<i64, StoreError> {
        let reason = reason.to_string();
        self.with_session(session_id, move |conn, session_id| {
            let tx = transaction(conn)?;
            let marker_id = cut_context_tx(&tx, session_id, None, &reason, "")?;
            tx.commit().context("failed to commit the clear")?;
            Ok(marker_id)
        })
        .await
    }

    /// Records the tool call row only; the agent loop emits the tool-call
    /// transcript message itself via `append_message`, so no event is written
    /// here or in `complete_tool_call`. A call the thread already holds is left
    /// as it is: a resumed session re-runs it, and an attempt that stopped
    /// between its message and its row leaves the row missing, which the
    /// completion below updates rather than inserts.
    pub async fn append_tool_call(
        &self,
        session_id: &str,
        call_id: &str,
        name: &str,
        args: &Value,
    ) -> Result<i64, StoreError> {
        let call_id = call_id.to_string();
        let name = name.to_string();
        let args = args.clone();
        self.with_session(session_id, move |conn, session_id| {
            conn.execute(
                "INSERT INTO tool_calls (session_id, call_id, name, args) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(session_id, call_id) DO NOTHING",
                params![session_id, call_id, name, serde_json::to_string(&args)?],
            )
            .context("failed to insert tool call")?;
            Ok(conn.last_insert_rowid())
        })
        .await
    }

    /// Fills in the result of the tool call identified by the session and the
    /// call id; the UNIQUE(session_id, call_id) index keeps the update scoped
    /// to that one row. See `append_tool_call` for why no event is written.
    pub async fn complete_tool_call(
        &self,
        session_id: &str,
        call_id: &str,
        result: &Value,
        is_error: bool,
    ) -> Result<(), StoreError> {
        let call_id = call_id.to_string();
        let mut result = result.clone();
        self.with_session(session_id, move |conn, session_id| {
            stored_redactor(conn)?.redact_value(&mut result);
            conn.execute(
                "UPDATE tool_calls SET result = ?1, is_error = ?2 WHERE session_id = ?3 AND call_id = ?4",
                params![serde_json::to_string(&result)?, is_error, session_id, call_id],
            )
            .context("failed to complete tool call")?;
            Ok(())
        })
        .await
    }

    pub async fn tool_calls(&self, session_id: &str) -> Result<Vec<ToolCall>, StoreError> {
        let session_id = session_id.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, session_id, call_id, name, args, result, is_error
                     FROM tool_calls WHERE session_id = ?1 ORDER BY id",
                )
                .context("failed to prepare tool call query")?;
            let mut rows = stmt
                .query([session_id])
                .context("failed to query tool calls")?;
            let mut calls = Vec::new();
            while let Some(row) = rows.next().context("failed to read tool call row")? {
                let args: String = row.get("args")?;
                let result: Option<String> = row.get("result")?;
                calls.push(ToolCall {
                    id: row.get("id")?,
                    session_id: row.get("session_id")?,
                    call_id: row.get("call_id")?,
                    name: row.get("name")?,
                    args: serde_json::from_str(&args).context("failed to parse tool call args")?,
                    result: result
                        .map(|raw| {
                            serde_json::from_str(&raw).context("failed to parse tool call result")
                        })
                        .transpose()?,
                    is_error: row.get("is_error")?,
                });
            }
            Ok(calls)
        })
        .await
    }

    // The argument count is fixed by the store API: one value per column.
    #[allow(clippy::too_many_arguments)]
    pub async fn append_model_call(
        &self,
        session_id: &str,
        model: &str,
        provider: &str,
        kind: &str,
        input_tokens: Option<u64>,
        cached_input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        cost: Option<f64>,
    ) -> Result<i64, StoreError> {
        let model = model.to_string();
        let provider = provider.to_string();
        let kind = kind.to_string();
        self.with_session(session_id, move |conn, session_id| {
            // The row's own column and the event's stamp describe the same
            // moment, so one clock reading fills both.
            let at_ms = bosun_common::time::unix_ms(SystemTime::now());
            let started_at_secs = (at_ms / 1000) as i64;
            let tx = transaction(conn)?;
            tx.execute(
                "INSERT INTO model_calls (session_id, model, provider, kind, input_tokens, cached_input_tokens, output_tokens, cost, started_at_secs)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    session_id,
                    model,
                    provider,
                    kind,
                    input_tokens,
                    cached_input_tokens,
                    output_tokens,
                    cost,
                    started_at_secs,
                ],
            )
            .context("failed to insert model call")?;
            let model_call_id = tx.last_insert_rowid();
            append_event(&tx, session_id, "model call", &Event::ModelCall {
                at_ms: Some(at_ms),
                model,
                provider,
                kind,
                input_tokens,
                cached_input_tokens,
                output_tokens,
                cost,
            })?;
            tx.commit().context("failed to commit model call")?;
            Ok(model_call_id)
        })
        .await
    }

    pub async fn model_calls(&self, session_id: &str) -> Result<Vec<ModelCall>, StoreError> {
        let session_id = session_id.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, session_id, model, provider, kind, input_tokens, cached_input_tokens, output_tokens, cost, started_at_secs
                     FROM model_calls WHERE session_id = ?1 ORDER BY id",
                )
                .context("failed to prepare model call query")?;
            let mut rows = stmt
                .query([session_id])
                .context("failed to query model calls")?;
            let mut calls = Vec::new();
            while let Some(row) = rows.next().context("failed to read model call row")? {
                calls.push(ModelCall {
                    id: row.get("id")?,
                    session_id: row.get("session_id")?,
                    model: row.get("model")?,
                    provider: row.get("provider")?,
                    kind: row.get("kind")?,
                    input_tokens: row.get("input_tokens")?,
                    cached_input_tokens: row.get("cached_input_tokens")?,
                    output_tokens: row.get("output_tokens")?,
                    cost: row.get("cost")?,
                    started_at_secs: row.get("started_at_secs")?,
                });
            }
            Ok(calls)
        })
        .await
    }

    /// The append time of the session's newest stamped event, in unix
    /// seconds: the store's record of when the session last did anything.
    /// None when the session has no stamped event. The stamp lives inside the
    /// event payload, so the newest row that carries one is read and its stamp
    /// taken; a row without one — an MCP warning, or an event appended before
    /// events were stamped — is skipped rather than reported as no activity.
    /// The query walks the `(session_id, seq)` index backwards and stops at
    /// the first row it keeps, so it reads that row and the stamp-less rows
    /// after it, never the session's whole history.
    pub async fn last_activity_secs(&self, session_id: &str) -> Result<Option<i64>, StoreError> {
        self.with_session(session_id, move |conn, session_id| {
            let row = conn.query_row(
                "SELECT payload FROM events
                 WHERE session_id = ?1 AND json_extract(payload, '$.at_ms') IS NOT NULL
                 ORDER BY seq DESC LIMIT 1",
                [session_id],
                |row| row.get::<_, String>(0),
            );
            let payload = match row {
                Ok(payload) => payload,
                Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
                Err(error) => return Err(error.into()),
            };
            let event: Event =
                serde_json::from_str(&payload).context("failed to parse event payload")?;
            Ok(event.at_ms().map(|at_ms| (at_ms / 1000) as i64))
        })
        .await
    }

    /// What the session is doing, for the session list: its summed model-call
    /// cost, its newest activity, whether its newest message is an unanswered
    /// question, and its task list counted by status. Each part reads one row
    /// or one aggregate, so a list of sessions costs a few small queries each.
    pub async fn session_overview(&self, id: &str) -> Result<SessionOverview, StoreError> {
        let (overview, bad_activity) = self
            .with_session(id, move |conn, session_id| {
                let cost: f64 = conn
                    .query_row(
                        "SELECT COALESCE(SUM(cost), 0) FROM model_calls WHERE session_id = ?1",
                        [session_id],
                        |row| row.get(0),
                    )
                    .context("failed to sum the session's cost")?;
                // The index walks back from the newest event to the first activity,
                // and activity is most of what a working session writes.
                let activity: Option<String> = conn
                    .query_row(
                        "SELECT payload FROM events
                     WHERE session_id = ?1 AND json_extract(payload, '$.kind') = 'activity'
                     ORDER BY seq DESC LIMIT 1",
                        [session_id],
                        |row| row.get(0),
                    )
                    .optional()
                    .context("failed to read the newest activity")?;
                let mut bad_activity = None;
                let activity = match activity.map(|payload| serde_json::from_str(&payload)) {
                    Some(Ok(Event::Activity { at_ms, phase })) => Some(ActivityAt { at_ms, phase }),
                    Some(Err(error)) => {
                        bad_activity = Some(error.to_string());
                        None
                    }
                    _ => None,
                };
                let active_at_ms: Option<i64> = conn
                    .query_row(
                        "SELECT json_extract(payload, '$.at_ms') FROM events
                     WHERE session_id = ?1 AND json_extract(payload, '$.kind') = 'activity'
                       AND json_extract(payload, '$.phase') != 'wake_dropped'
                     ORDER BY seq DESC LIMIT 1",
                        [session_id],
                        |row| row.get(0),
                    )
                    .optional()
                    .context("failed to read the newest work")?;
                let newest: Option<String> = conn
                    .query_row(
                        "SELECT block FROM messages WHERE session_id = ?1 ORDER BY id DESC LIMIT 1",
                        [session_id],
                        |row| row.get(0),
                    )
                    .optional()
                    .context("failed to read the newest message")?;
                let asking = match newest {
                    Some(block) => matches!(
                        serde_json::from_str(&block).context("failed to parse a block")?,
                        Block::Ask(Ask { answer: None, .. })
                    ),
                    None => false,
                };
                let todos: Option<String> = conn
                    .query_row(
                        "SELECT todos FROM sessions WHERE id = ?1",
                        [session_id],
                        |row| row.get(0),
                    )
                    .context("failed to read the task list")?;
                let items: Vec<Value> = match todos {
                    Some(text) => {
                        serde_json::from_str(&text).context("failed to parse the task list")?
                    }
                    None => Vec::new(),
                };
                let status =
                    |wanted: &str| items.iter().filter(|item| item["status"] == wanted).count();
                let overview = SessionOverview {
                    cost,
                    activity,
                    active_at_ms: active_at_ms.map(|ms| ms as u64),
                    asking,
                    tasks: TaskCounts {
                        total: items.len(),
                        done: status("done"),
                        in_progress: status("in_progress"),
                    },
                };
                Ok((overview, bad_activity))
            })
            .await?;
        // Logged after the blocking read, so the line carries the caller's span.
        if let Some(error) = bad_activity {
            warn!(
                session_id = %id,
                error = %error,
                "skipped an activity whose payload does not parse"
            );
        }
        Ok(overview)
    }

    /// Stores `candidate` as the control plane's push signing key unless a key
    /// is stored already, and returns the stored key. Two callers racing on an
    /// empty store both get the key that won.
    pub async fn keep_push_key(&self, candidate: Vec<u8>) -> Result<Vec<u8>, StoreError> {
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT OR IGNORE INTO push_key (id, pkcs8) VALUES (1, ?1)",
                params![candidate],
            )
            .context("failed to store the push key")?;
            conn.query_row("SELECT pkcs8 FROM push_key WHERE id = 1", [], |row| {
                row.get(0)
            })
            .context("failed to read the push key")
        })
        .await
    }

    /// Records a decision session `session_id` made with the `decide` call
    /// `call_id`, in its tree, with the event that carries it, in one
    /// transaction. A decision made alone starts open. The call's row in the
    /// thread is where a chat about the decision cuts the thread.
    pub async fn record_decision(
        &self,
        session_id: &str,
        decision: &NewDecision,
        call_id: &str,
    ) -> Result<Decision, StoreError> {
        let decision = decision.clone();
        let call_id = call_id.to_string();
        self.with_session(session_id, move |conn, session_id| {
            let tx = transaction(conn)?;
            let call_row: Option<i64> = tx
                .query_row(
                    "SELECT MAX(id) FROM messages WHERE session_id = ?1
                     AND json_extract(block, '$.kind') = 'tool_call'
                     AND json_extract(block, '$.id') = ?2",
                    params![session_id, call_id],
                    |row| row.get(0),
                )
                .context("failed to read the decide call's row")?;
            let recorded = insert_decision(&tx, session_id, &decision, call_row)?;
            tx.commit().context("failed to commit the decision")?;
            Ok(recorded)
        })
        .await
    }

    /// The decisions of the tree rooted at `root_id`, newest first, at most
    /// `MAX_TREE_DECISIONS`.
    pub async fn tree_decisions(&self, root_id: &str) -> Result<Vec<Decision>, StoreError> {
        let root_id = root_id.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {DECISION_COLUMNS} FROM decisions WHERE root_id = ?1
                     ORDER BY id DESC LIMIT {MAX_TREE_DECISIONS}"
                ))
                .context("failed to prepare the decisions query")?;
            let mut rows = stmt
                .query([&root_id])
                .context("failed to query the tree's decisions")?;
            let mut decisions = Vec::new();
            while let Some(row) = rows.next().context("failed to read a decision row")? {
                decisions.push(decision_from_row(row)?);
            }
            Ok(decisions)
        })
        .await
    }

    pub async fn get_decision(&self, id: i64) -> Result<Option<Decision>, StoreError> {
        self.with_conn(move |conn| read_decision(conn, id)).await
    }

    /// Moves decision `id` to `to` when its state allows it, and appends the
    /// event that carries the changed decision, in one transaction.
    pub async fn set_decision_state(
        &self,
        id: i64,
        to: DecisionState,
    ) -> Result<DecisionStateChange, StoreError> {
        self.with_conn(move |conn| {
            let tx = transaction(conn)?;
            let Some(decision) = read_decision(&tx, id)? else {
                return Ok(DecisionStateChange::NotFound);
            };
            if !decision.state.can_become(to) {
                return Ok(DecisionStateChange::Refused {
                    from: decision.state,
                });
            }
            tx.execute(
                "UPDATE decisions SET state = ?1 WHERE id = ?2",
                params![to.as_str(), id],
            )
            .context("failed to store the decision's state")?;
            let changed = decision.in_state(to);
            append_decision_event(&tx, &changed)?;
            tx.commit()
                .context("failed to commit the decision's state")?;
            Ok(DecisionStateChange::Changed(changed))
        })
        .await
    }

    /// Changes decision `id` for the reader, in one transaction: the
    /// decision becomes changed, the event that carries it is appended, and
    /// the tree's root receives `instruction` with the decision named, as a
    /// message from the reader. When the decision has a chat, the message
    /// carries the chat's text and the chat session stops; its rows stay for
    /// the reader. Waking the root, and stopping the chat's loop and
    /// executor, are the caller's to do.
    pub async fn change_decision(
        &self,
        id: i64,
        instruction: &str,
    ) -> Result<DecisionStateChange, StoreError> {
        let instruction = instruction.to_string();
        self.with_conn(move |conn| {
            let tx = transaction(conn)?;
            let Some(decision) = read_decision(&tx, id)? else {
                return Ok(DecisionStateChange::NotFound);
            };
            if !decision.state.can_become(DecisionState::Changed) {
                return Ok(DecisionStateChange::Refused {
                    from: decision.state,
                });
            }
            tx.execute(
                "UPDATE decisions SET state = ?1 WHERE id = ?2",
                params![DecisionState::Changed.as_str(), id],
            )
            .context("failed to store the decision's state")?;
            let changed = decision.in_state(DecisionState::Changed);
            append_decision_event(&tx, &changed)?;
            let chat = match &changed.chat_session_id {
                Some(chat_id) => {
                    set_state_tx(&tx, chat_id, SessionState::Stopped)?;
                    chat_messages(&tx, chat_id)?
                }
                None => Vec::new(),
            };
            insert_message(
                &tx,
                &changed.root_id,
                &Message {
                    role: Role::User,
                    block: Block::Text {
                        text: change_message(&changed, &instruction, &chat),
                    },
                },
            )?;
            tx.commit()
                .context("failed to commit the changed decision")?;
            Ok(DecisionStateChange::Changed(changed))
        })
        .await
    }

    /// What a chat about decision `id` starts from. None when the decision
    /// or the session that made it is gone.
    pub async fn decision_chat_source(
        &self,
        id: i64,
    ) -> Result<Option<DecisionChatSource>, StoreError> {
        self.with_conn(move |conn| {
            let Some(decision) = read_decision(conn, id)? else {
                return Ok(None);
            };
            let at: Option<i64> = conn
                .query_row(
                    "SELECT at_message_id FROM decisions WHERE id = ?1",
                    [id],
                    |row| row.get(0),
                )
                .context("failed to read the decision's row")?;
            let Some(maker) = read_session(conn, &decision.session_id)? else {
                return Ok(None);
            };
            let window = read_window(conn, &maker.id)?;
            Ok(Some(DecisionChatSource {
                decision,
                maker,
                window: chat_window(window, at),
            }))
        })
        .await
    }

    /// Opens the chat about decision `id` in session `chat`, in one
    /// transaction: the chat's row, `window` copied from the maker as rows
    /// with no events, so the reader's view of the chat starts with the
    /// chat, the tool-call rows those messages name, the chat's instructions
    /// as a row the reader does not see, and the reader's `content` as the
    /// chat's first message. The decision then names the chat, and its event
    /// carries that. A decision that has a chat already, or that the reader
    /// changed, gets no second one. Starting the chat's loop is the caller's
    /// to do.
    pub async fn open_decision_chat(
        &self,
        id: i64,
        chat: &Session,
        window: &[(i64, Message)],
        content: &str,
    ) -> Result<DecisionChatOpen, StoreError> {
        let chat = chat.clone();
        let window = window.to_vec();
        let content = content.to_string();
        self.with_conn(move |conn| {
            let tx = transaction(conn)?;
            let Some(decision) = read_decision(&tx, id)? else {
                return Ok(DecisionChatOpen::NotFound);
            };
            if decision.state == DecisionState::Changed {
                return Ok(DecisionChatOpen::Changed);
            }
            if let Some(chat_id) = decision.chat_session_id {
                return Ok(DecisionChatOpen::Exists { chat_id });
            }
            insert_session(&tx, &chat)?;
            let copied: Vec<Message> = window.into_iter().map(|(_, message)| message).collect();
            for message in &copied {
                insert_message_row(&tx, &chat.id, message)?;
            }
            copy_tool_calls(&tx, &chat.id, &decision.session_id, &copied)?;
            insert_message_row(
                &tx,
                &chat.id,
                &Message {
                    role: Role::User,
                    block: Block::Text {
                        text: chat_instructions(&decision),
                    },
                },
            )?;
            insert_message(
                &tx,
                &chat.id,
                &Message {
                    role: Role::User,
                    block: Block::Text { text: content },
                },
            )?;
            tx.execute(
                "UPDATE decisions SET chat_session_id = ?1 WHERE id = ?2",
                params![chat.id, id],
            )
            .context("failed to name the decision's chat")?;
            let opened = Decision {
                chat_session_id: Some(chat.id.clone()),
                ..decision
            };
            append_decision_event(&tx, &opened)?;
            tx.commit()
                .context("failed to commit the decision's chat")?;
            Ok(DecisionChatOpen::Opened(opened))
        })
        .await
    }

    /// Every decision of every tree, newest first.
    pub async fn all_decisions(&self) -> Result<Vec<Decision>, StoreError> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {DECISION_COLUMNS} FROM decisions ORDER BY id DESC"
                ))
                .context("failed to prepare the decisions query")?;
            let mut rows = stmt.query([]).context("failed to query the decisions")?;
            let mut decisions = Vec::new();
            while let Some(row) = rows.next().context("failed to read a decision row")? {
                decisions.push(decision_from_row(row)?);
            }
            Ok(decisions)
        })
        .await
    }

    /// How many decisions were made alone after `since_ms`.
    pub async fn decisions_alone_since_ms(&self, since_ms: u64) -> Result<usize, StoreError> {
        self.with_conn(move |conn| {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM decisions WHERE made = 'alone' AND created_at_ms > ?1",
                    params![since_ms as i64],
                    |row| row.get(0),
                )
                .context("failed to count the decisions made alone")?;
            Ok(count as usize)
        })
        .await
    }

    /// Stores when the reader last left the Work list, in unix milliseconds.
    pub async fn set_reader_seen_at_ms(&self, seen_at_ms: u64) -> Result<(), StoreError> {
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO reader (id, seen_at_ms) VALUES (1, ?1)
                 ON CONFLICT(id) DO UPDATE SET seen_at_ms = ?1",
                params![seen_at_ms as i64],
            )
            .context("failed to store when the reader left")?;
            Ok(())
        })
        .await
    }

    /// When the reader last left the Work list, in unix milliseconds. None
    /// until it is first set.
    pub async fn reader_seen_at_ms(&self) -> Result<Option<u64>, StoreError> {
        self.with_conn(|conn| {
            let seen: Option<i64> = conn
                .query_row("SELECT seen_at_ms FROM reader WHERE id = 1", [], |row| {
                    row.get(0)
                })
                .optional()
                .context("failed to read when the reader left")?;
            Ok(seen.map(|ms| ms as u64))
        })
        .await
    }

    /// The summed cost of every model call recorded after `since_ms`. A
    /// call's time is stored in whole seconds when its response is recorded,
    /// so a call in the same second as `since_ms` counts only when that
    /// second begins after it.
    pub async fn cost_since_ms(&self, since_ms: u64) -> Result<f64, StoreError> {
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT COALESCE(SUM(cost), 0) FROM model_calls
                 WHERE started_at_secs * 1000 > ?1",
                params![since_ms as i64],
                |row| row.get(0),
            )
            .context("failed to sum the cost since a time")
        })
        .await
    }

    /// Adds a browser's subscription, or replaces the keys of one already
    /// stored for the same endpoint.
    pub async fn add_push_subscription(
        &self,
        subscription: &PushSubscription,
    ) -> Result<(), StoreError> {
        let subscription = subscription.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT OR REPLACE INTO push_subscriptions
                   (endpoint, p256dh, auth, origin, added_at_secs)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    subscription.endpoint,
                    subscription.p256dh,
                    subscription.auth,
                    subscription.origin,
                    bosun_common::time::unix_secs(SystemTime::now())
                ],
            )
            .context("failed to store the push subscription")?;
            Ok(())
        })
        .await
    }

    /// Removes the subscription for `endpoint`. Returns whether one was stored.
    pub async fn remove_push_subscription(&self, endpoint: &str) -> Result<bool, StoreError> {
        let endpoint = endpoint.to_string();
        self.with_conn(move |conn| {
            let removed = conn
                .execute(
                    "DELETE FROM push_subscriptions WHERE endpoint = ?1",
                    params![endpoint],
                )
                .context("failed to remove the push subscription")?;
            Ok(removed > 0)
        })
        .await
    }

    /// Every stored subscription, oldest first.
    pub async fn push_subscriptions(&self) -> Result<Vec<PushSubscription>, StoreError> {
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT endpoint, p256dh, auth, origin FROM push_subscriptions
                     ORDER BY added_at_secs, endpoint",
                )
                .context("failed to prepare the push subscription query")?;
            let rows = stmt
                .query_map([], |row| {
                    Ok(PushSubscription {
                        endpoint: row.get(0)?,
                        p256dh: row.get(1)?,
                        auth: row.get(2)?,
                        origin: row.get(3)?,
                    })
                })
                .context("failed to query push subscriptions")?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
    }

    /// The session's pending raised ask — the direct child whose question it
    /// surfaced, that question's origin leaf, and the surfaced Ask block's
    /// row — when one is.
    pub async fn get_pending_ask(
        &self,
        session_id: &str,
    ) -> Result<Option<PendingAsk>, StoreError> {
        self.with_session(session_id, move |conn, session_id| {
            read_pending_ask(conn, session_id)
        })
        .await
    }

    /// Records that the session raised `question` as an Ask block in its own
    /// thread at `ask_message_id`, bound to the direct child `child_id` whose
    /// question it raised and to that question's `origin_leaf`. There is one
    /// raised ask per session, so recording again replaces the earlier one.
    pub async fn set_pending_ask(
        &self,
        session_id: &str,
        child_id: &str,
        origin_leaf: &str,
        question: &str,
        ask_message_id: i64,
    ) -> Result<(), StoreError> {
        let child_id = child_id.to_string();
        let origin_leaf = origin_leaf.to_string();
        let question = question.to_string();
        self.with_session(session_id, move |conn, session_id| {
            conn.execute(
                "INSERT INTO pending_asks (session_id, child_id, origin_leaf, question, ask_message_id)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(session_id) DO UPDATE SET
                   child_id = excluded.child_id,
                   origin_leaf = excluded.origin_leaf,
                   question = excluded.question,
                   ask_message_id = excluded.ask_message_id",
                params![session_id, child_id, origin_leaf, question, ask_message_id],
            )
            .context("failed to store the pending ask")?;
            Ok(())
        })
        .await
    }

    /// Drops the session's pending raised ask, when one is. Called when the
    /// ask is answered, when the raised child's next authored event proves
    /// its question closed, or when the session's model takes the raised ask
    /// over by messaging its raised child.
    pub async fn clear_pending_ask(&self, session_id: &str) -> Result<(), StoreError> {
        self.with_session(session_id, move |conn, session_id| {
            conn.execute(
                "DELETE FROM pending_asks WHERE session_id = ?1",
                [session_id],
            )
            .context("failed to clear the pending ask")?;
            Ok(())
        })
        .await
    }

    /// Routes a user's answer to the origin leaf whose raised ask is pending
    /// for this session, in one transaction: the text is appended verbatim to
    /// the leaf's thread, the answer is recorded on the surfaced Ask block,
    /// and the binding is cleared. Routing and clearing in one transaction
    /// means a crash cannot route the answer twice. Waking the leaf's loop is
    /// the caller's to do after a [`RouteAnswer::Routed`]. The row's direct
    /// child — the session the raiser messages to cancel — is not the answer
    /// target when the question was re-raised up a chain, so routing follows
    /// the row's origin leaf.
    pub async fn route_answer(
        &self,
        session_id: &str,
        answer: &str,
        answers: &[String],
    ) -> Result<RouteAnswer, StoreError> {
        let answer = answer.to_string();
        let answers = answers.to_vec();
        self.with_session(session_id, move |conn, session_id| {
            let tx = transaction(conn)?;
            let Some(binding) = read_pending_ask(&tx, session_id)? else {
                return Ok(RouteAnswer::NoBinding);
            };
            let leaf_id = binding.origin_leaf;
            let leaf_exists: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1)",
                    [&leaf_id],
                    |row| row.get(0),
                )
                .context("failed to check the origin leaf session")?;
            if !leaf_exists {
                tx.execute(
                    "DELETE FROM pending_asks WHERE session_id = ?1",
                    [session_id],
                )
                .context("failed to clear a stale pending ask")?;
                tx.commit()
                    .context("failed to commit the stale-ask clear")?;
                return Ok(RouteAnswer::LeafGone { leaf_id });
            }
            insert_message(
                &tx,
                &leaf_id,
                &Message {
                    role: Role::User,
                    block: Block::Text {
                        text: answer.clone(),
                    },
                },
            )?;
            // The answer resolves a raised ask on the raising session's own
            // stream: the surfaced Ask block the user saw is now answered, so a
            // client that replays from the start (or is connected and polls)
            // sees the resolved form and stops offering the live question.
            record_ask_answer(&tx, session_id, binding.ask_message_id, &answer, &answers)?;
            tx.execute(
                "DELETE FROM pending_asks WHERE session_id = ?1",
                [session_id],
            )
            .context("failed to clear the pending ask")?;
            tx.commit().context("failed to commit the routed answer")?;
            Ok(RouteAnswer::Routed { leaf_id })
        })
        .await
    }

    /// The ask the session's thread ends in, while it has no answer.
    pub async fn open_ask(&self, session_id: &str) -> Result<Option<Ask>, StoreError> {
        self.with_session(session_id, move |conn, session_id| {
            Ok(read_open_ask(conn, session_id)?.map(|(_, ask)| ask))
        })
        .await
    }

    /// Answers the ask the session's thread ends in, in one transaction: the
    /// answer's text is appended to the thread for the session's model to
    /// read, and the answer to each question is recorded on the ask. Returns
    /// false when the thread does not end in an unanswered ask.
    pub async fn answer_open_ask(
        &self,
        session_id: &str,
        answer: &str,
        answers: &[String],
    ) -> Result<bool, StoreError> {
        let answer = answer.to_string();
        let answers = answers.to_vec();
        self.with_session(session_id, move |conn, session_id| {
            let tx = transaction(conn)?;
            let Some((ask_id, _)) = read_open_ask(&tx, session_id)? else {
                return Ok(false);
            };
            insert_message(
                &tx,
                session_id,
                &Message {
                    role: Role::User,
                    block: Block::Text {
                        text: answer.clone(),
                    },
                },
            )?;
            record_ask_answer(&tx, session_id, ask_id, &answer, &answers)?;
            tx.commit().context("failed to commit the answered ask")?;
            Ok(true)
        })
        .await
    }

    /// Records that the user rejected the question on screen instead of
    /// answering it, in one transaction: the durable rejection marker is
    /// appended to the session's own thread and, when the ask is a raised
    /// child question, its binding is cleared so the user's next message is
    /// not routed to that child as an answer. The marker is a user message so
    /// the session's model reads it when the user's next message wakes it.
    /// No wake is issued here; the session keeps waiting until the user gives
    /// further input. Returns false when the session's thread does not end in
    /// an unanswered question, which the caller reports as a conflict.
    pub async fn reject_ask(&self, session_id: &str, marker: &str) -> Result<bool, StoreError> {
        let marker = marker.to_string();
        self.with_session(session_id, move |conn, session_id| {
            let tx = transaction(conn)?;
            if read_open_ask(&tx, session_id)?.is_none() {
                return Ok(false);
            }
            // A raised question binds this session to its direct child; the
            // rejection ends that raise, so the user's next message is a new
            // instruction, not a routed answer to the raised child.
            tx.execute(
                "DELETE FROM pending_asks WHERE session_id = ?1",
                params![session_id],
            )
            .context("failed to clear the rejected pending ask")?;
            insert_message(
                &tx,
                session_id,
                &Message {
                    role: Role::User,
                    block: Block::Text { text: marker },
                },
            )?;
            tx.commit().context("failed to commit the rejected ask")?;
            Ok(true)
        })
        .await
    }

    /// Deletes the session and its messages, events, tool calls and model
    /// calls in one transaction, and the tree's files when it is a root.
    /// Returns the chats about the decisions it deleted, whose sessions are
    /// the caller's to remove.
    pub async fn remove_session(&self, id: &str) -> Result<Vec<String>, StoreError> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            let tx = transaction(conn)?;
            let chats: Vec<String> = {
                let mut stmt = tx
                    .prepare(
                        "SELECT chat_session_id FROM decisions
                         WHERE (session_id = ?1 OR root_id = ?1) AND chat_session_id IS NOT NULL",
                    )
                    .context("failed to prepare the chats query")?;
                stmt.query_map([&id], |row| row.get(0))
                    .context("failed to query the chats")?
                    .collect::<Result<_, _>>()
                    .context("failed to read the chats")?
            };
            tx.execute("DELETE FROM events WHERE session_id = ?1", [&id])
                .context("failed to delete session events")?;
            tx.execute("DELETE FROM messages WHERE session_id = ?1", [&id])
                .context("failed to delete session messages")?;
            tx.execute("DELETE FROM tool_calls WHERE session_id = ?1", [&id])
                .context("failed to delete session tool calls")?;
            tx.execute("DELETE FROM model_calls WHERE session_id = ?1", [&id])
                .context("failed to delete session model calls")?;
            tx.execute(
                "DELETE FROM pending_asks WHERE session_id = ?1 OR child_id = ?1 OR origin_leaf = ?1",
                [&id],
            )
            .context("failed to delete the session's pending asks")?;
            tx.execute("DELETE FROM tree_files WHERE root_id = ?1", [&id])
                .context("failed to delete the tree's files")?;
            tx.execute(
                "DELETE FROM decisions WHERE session_id = ?1 OR root_id = ?1",
                [&id],
            )
            .context("failed to delete the session's decisions")?;
            tx.execute(
                "UPDATE decisions SET chat_session_id = NULL WHERE chat_session_id = ?1",
                [&id],
            )
            .context("failed to forget the removed chat")?;
            tx.execute("DELETE FROM sessions WHERE id = ?1", [&id])
                .context("failed to delete session")?;
            tx.commit().context("failed to commit session removal")?;
            Ok(chats)
        })
        .await
    }

    /// Records a skill repo with `ref` NULL meaning the host's default
    /// branch. Errors when the repo is already tracked, so the add route can
    /// answer 409 without guessing from the database error.
    pub async fn insert_skill_repo(
        &self,
        repo: &str,
        host: &str,
        r#ref: Option<&str>,
    ) -> Result<(), StoreError> {
        let repo = repo.to_string();
        let host = host.to_string();
        let r#ref = r#ref.map(str::to_string);
        self.with_conn(move |conn| {
            let exists: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM skill_repos WHERE repo = ?1)",
                    [&repo],
                    |row| row.get(0),
                )
                .context("failed to check skill repo existence")?;
            if exists {
                return Err(anyhow::Error::new(StoreError::RepoAlreadyExists { repo }));
            }
            conn.execute(
                "INSERT INTO skill_repos (repo, host, ref, added_at_secs) VALUES (?1, ?2, ?3, ?4)",
                params![
                    repo,
                    host,
                    r#ref,
                    bosun_common::time::unix_secs(SystemTime::now()),
                ],
            )
            .context("failed to insert skill repo")?;
            Ok(())
        })
        .await
    }

    pub async fn set_skill_repo_enabled(
        &self,
        repo: &str,
        enabled: bool,
    ) -> Result<(), StoreError> {
        let repo = repo.to_string();
        self.with_skill_repo(&repo, move |conn, repo| {
            conn.execute(
                "UPDATE skill_repos SET enabled = ?1 WHERE repo = ?2",
                params![enabled, repo],
            )
            .context("failed to update the skill repo enabled flag")?;
            Ok(())
        })
        .await
    }

    /// Replaces a repo's packages and references in one transaction: the old
    /// rows are deleted, the new packages and their reference rows are
    /// inserted, and the repo row is refreshed with the indexed SHA — all or
    /// nothing, so a failed insert leaves the previous index in place. Every
    /// package must name the replaced repo; one that names another would be
    /// stored under that repo, so the call fails before the transaction.
    pub async fn replace_skill_repo(
        &self,
        repo: &str,
        sha: &str,
        packages: &[SkillPackage],
    ) -> Result<(), StoreError> {
        let repo = repo.to_string();
        let sha = sha.to_string();
        let packages = packages.to_vec();
        self.with_skill_repo(&repo, move |conn, repo| {
            if let Some(package) = packages.iter().find(|package| package.repo != repo) {
                return Err(anyhow::Error::new(StoreError::PackageRepoMismatch {
                    repo: repo.to_string(),
                    address: package.address.clone(),
                    package_repo: package.repo.clone(),
                }));
            }
            let tx = transaction(conn)?;
            tx.execute(
                "DELETE FROM skill_references WHERE package IN
                   (SELECT address FROM skill_packages WHERE repo = ?1)",
                [&repo],
            )
            .context("failed to delete the repo's skill references")?;
            tx.execute("DELETE FROM skill_packages WHERE repo = ?1", [&repo])
                .context("failed to delete the repo's skill packages")?;
            let indexed_at_secs = bosun_common::time::unix_secs(SystemTime::now());
            for package in &packages {
                tx.execute(
                    "INSERT INTO skill_packages (address, repo, name, description, when_to_use, license, author, instructions, sha, updated_at_secs)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    params![
                        package.address,
                        package.repo,
                        package.name,
                        package.description,
                        package.when_to_use,
                        package.license,
                        package.author,
                        package.instructions,
                        package.sha,
                        indexed_at_secs,
                    ],
                )
                .with_context(|| {
                    format!("failed to insert skill package {}", package.address)
                })?;
                for reference in &package.references {
                    tx.execute(
                        "INSERT INTO skill_references (package, path, content) VALUES (?1, ?2, ?3)",
                        params![package.address, reference.path, reference.content],
                    )
                    .with_context(|| {
                        format!(
                            "failed to insert skill reference {}#{}",
                            package.address, reference.path
                        )
                    })?;
                }
            }
            tx.execute(
                "UPDATE skill_repos SET sha = ?1, updated_at_secs = ?2, last_error = NULL
                 WHERE repo = ?3",
                params![sha, bosun_common::time::unix_secs(SystemTime::now()), repo],
            )
            .context("failed to update the skill repo after replace")?;
            tx.commit().context("failed to commit the skill repo replace")?;
            Ok(())
        })
        .await
    }

    /// Records a failed fetch on the repo row without touching its stored
    /// packages.
    pub async fn set_skill_repo_error(
        &self,
        repo: &str,
        last_error: &str,
    ) -> Result<(), StoreError> {
        let repo = repo.to_string();
        let last_error = last_error.to_string();
        self.with_skill_repo(&repo, move |conn, repo| {
            conn.execute(
                "UPDATE skill_repos SET last_error = ?1 WHERE repo = ?2",
                params![last_error, repo],
            )
            .context("failed to record the skill repo error")?;
            Ok(())
        })
        .await
    }

    /// Clears a repo's recorded fetch error without touching its packages: a
    /// fresh resolve that names the commit already indexed is a success.
    pub async fn clear_skill_repo_error(&self, repo: &str) -> Result<(), StoreError> {
        let repo = repo.to_string();
        self.with_skill_repo(&repo, move |conn, repo| {
            conn.execute(
                "UPDATE skill_repos SET last_error = NULL WHERE repo = ?1",
                params![repo],
            )
            .context("failed to clear the skill repo error")?;
            Ok(())
        })
        .await
    }

    /// Removes the repo row, its packages, and their references in one
    /// transaction.
    pub async fn remove_skill_repo(&self, repo: &str) -> Result<(), StoreError> {
        let repo = repo.to_string();
        self.with_skill_repo(&repo, move |conn, repo| {
            let tx = transaction(conn)?;
            tx.execute(
                "DELETE FROM skill_references WHERE package IN
                   (SELECT address FROM skill_packages WHERE repo = ?1)",
                [&repo],
            )
            .context("failed to delete the repo's skill references")?;
            tx.execute("DELETE FROM skill_packages WHERE repo = ?1", [&repo])
                .context("failed to delete the repo's skill packages")?;
            tx.execute("DELETE FROM skill_repos WHERE repo = ?1", [&repo])
                .context("failed to delete the skill repo")?;
            tx.commit()
                .context("failed to commit the skill repo removal")?;
            Ok(())
        })
        .await
    }

    /// Lists the skill repos sorted by repo, each with the count of its
    /// packages folded into the same query, so the management route needs one
    /// read.
    pub async fn list_skill_repos(&self) -> Result<Vec<SkillRepo>, StoreError> {
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT r.repo, r.host, r.ref, r.sha, r.enabled, r.added_at_secs,
                            r.updated_at_secs, r.last_error,
                            (SELECT COUNT(*) FROM skill_packages p WHERE p.repo = r.repo)
                              AS package_count
                     FROM skill_repos r ORDER BY r.repo",
                )
                .context("failed to prepare skill repo list query")?;
            let mut rows = stmt.query([]).context("failed to query skill repos")?;
            let mut repos = Vec::new();
            while let Some(row) = rows.next().context("failed to read skill repo row")? {
                repos.push(skill_repo_from_row(row)?);
            }
            Ok(repos)
        })
        .await
    }

    /// One tracked skill repo row, or None when the repo is not tracked.
    pub async fn get_skill_repo(&self, repo: &str) -> Result<Option<SkillRepo>, StoreError> {
        let repo = repo.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT r.repo, r.host, r.ref, r.sha, r.enabled, r.added_at_secs,
                            r.updated_at_secs, r.last_error,
                            (SELECT COUNT(*) FROM skill_packages p WHERE p.repo = r.repo)
                              AS package_count
                     FROM skill_repos r WHERE r.repo = ?1",
                )
                .context("failed to prepare skill repo query")?;
            let mut rows = stmt.query([repo]).context("failed to query skill repo")?;
            match rows.next().context("failed to read skill repo row")? {
                Some(row) => Ok(Some(skill_repo_from_row(row)?)),
                None => Ok(None),
            }
        })
        .await
    }

    /// The packages of enabled repos, sorted by address: the loop's
    /// advertisement source.
    pub async fn advertised_skill_packages(&self) -> Result<Vec<SkillAd>, StoreError> {
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT p.address, p.name, p.description
                     FROM skill_packages p
                     JOIN skill_repos r ON r.repo = p.repo
                     WHERE r.enabled = 1
                     ORDER BY p.address",
                )
                .context("failed to prepare advertised skill package query")?;
            let mut rows = stmt
                .query([])
                .context("failed to query advertised skill packages")?;
            let mut ads = Vec::new();
            while let Some(row) = rows
                .next()
                .context("failed to read advertised skill package row")?
            {
                ads.push(SkillAd {
                    address: row.get("address")?,
                    name: row.get("name")?,
                    description: row.get("description")?,
                });
            }
            Ok(ads)
        })
        .await
    }

    /// Every package with the short `name`, across all repos. The caller
    /// decides enabled filtering and what ambiguity means.
    pub async fn skill_packages_by_name(&self, name: &str) -> Result<Vec<SkillAd>, StoreError> {
        let name = name.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT address, name, description FROM skill_packages
                     WHERE name = ?1 ORDER BY address",
                )
                .context("failed to prepare skill package lookup")?;
            let mut rows = stmt
                .query([name])
                .context("failed to query skill packages")?;
            let mut ads = Vec::new();
            while let Some(row) = rows.next().context("failed to read skill package row")? {
                ads.push(SkillAd {
                    address: row.get("address")?,
                    name: row.get("name")?,
                    description: row.get("description")?,
                });
            }
            Ok(ads)
        })
        .await
    }

    /// The package's instructions and the sorted paths of its reference
    /// chunks, when the package exists.
    pub async fn load_skill_package(
        &self,
        address: &str,
    ) -> Result<Option<(String, Vec<String>)>, StoreError> {
        let address = address.to_string();
        self.with_conn(move |conn| {
            let row = conn.query_row(
                "SELECT instructions FROM skill_packages WHERE address = ?1",
                [&address],
                |row| row.get::<_, String>(0),
            );
            let instructions = match row {
                Ok(instructions) => instructions,
                Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
                Err(error) => return Err(error.into()),
            };
            let mut stmt = conn
                .prepare("SELECT path FROM skill_references WHERE package = ?1 ORDER BY path")
                .context("failed to prepare skill reference path query")?;
            let mut rows = stmt
                .query([&address])
                .context("failed to query skill reference paths")?;
            let mut paths = Vec::new();
            while let Some(row) = rows
                .next()
                .context("failed to read skill reference path row")?
            {
                paths.push(row.get(0)?);
            }
            Ok(Some((instructions, paths)))
        })
        .await
    }

    /// One reference chunk's content, addressed by package and path.
    pub async fn read_skill_reference(
        &self,
        address: &str,
        path: &str,
    ) -> Result<Option<String>, StoreError> {
        let address = address.to_string();
        let path = path.to_string();
        self.with_conn(move |conn| {
            let row = conn.query_row(
                "SELECT content FROM skill_references WHERE package = ?1 AND path = ?2",
                params![address, path],
                |row| row.get::<_, String>(0),
            );
            match row {
                Ok(content) => Ok(Some(content)),
                Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                Err(error) => Err(error.into()),
            }
        })
        .await
    }

    /// Lists MCP servers by name, with the secret columns omitted. This is
    /// the only shape the registry routes and web pane see.
    pub async fn list_mcp_servers(&self) -> Result<Vec<McpServer>, StoreError> {
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT name, url, enabled, auth, oauth_access_token, oauth_expires_at_secs,
                            added_at_secs, updated_at_secs, last_error
                     FROM mcp_servers ORDER BY name",
                )
                .context("failed to prepare MCP server list query")?;
            let mut rows = stmt.query([]).context("failed to query MCP servers")?;
            let mut servers = Vec::new();
            while let Some(row) = rows.next().context("failed to read MCP server row")? {
                servers.push(mcp_server_from_row(row)?);
            }
            Ok(servers)
        })
        .await
    }

    /// One MCP server's public row, or None when the server is unknown.
    pub async fn get_mcp_server(&self, name: &str) -> Result<Option<McpServer>, StoreError> {
        let name = name.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT name, url, enabled, auth, oauth_access_token, oauth_expires_at_secs,
                            added_at_secs, updated_at_secs, last_error
                     FROM mcp_servers WHERE name = ?1",
                )
                .context("failed to prepare MCP server query")?;
            let mut rows = stmt.query([name]).context("failed to query MCP server")?;
            match rows.next().context("failed to read MCP server row")? {
                Some(row) => Ok(Some(mcp_server_from_row(row)?)),
                None => Ok(None),
            }
        })
        .await
    }

    /// One MCP server's full row including secrets. The connection manager
    /// and the OAuth flow read this; it is never returned by a route.
    pub async fn load_mcp_server(&self, name: &str) -> Result<Option<McpServerSecret>, StoreError> {
        let name = name.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT name, url, enabled, auth, bearer_token, oauth_client_id,
                            oauth_client_secret, oauth_access_token, oauth_refresh_token,
                            oauth_expires_at_secs, oauth_scope, added_at_secs, updated_at_secs,
                            last_error
                     FROM mcp_servers WHERE name = ?1",
                )
                .context("failed to prepare MCP server load query")?;
            let mut rows = stmt.query([name]).context("failed to load MCP server")?;
            match rows.next().context("failed to read MCP server row")? {
                Some(row) => Ok(Some(mcp_server_secret_from_row(row)?)),
                None => Ok(None),
            }
        })
        .await
    }

    /// Loads every enabled server with its secrets, for the connection
    /// manager to connect at boot.
    pub async fn enabled_mcp_servers(&self) -> Result<Vec<McpServerSecret>, StoreError> {
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT name, url, enabled, auth, bearer_token, oauth_client_id,
                            oauth_client_secret, oauth_access_token, oauth_refresh_token,
                            oauth_expires_at_secs, oauth_scope, added_at_secs, updated_at_secs,
                            last_error
                     FROM mcp_servers WHERE enabled = 1 ORDER BY name",
                )
                .context("failed to prepare enabled MCP server query")?;
            let mut rows = stmt
                .query([])
                .context("failed to query enabled MCP servers")?;
            let mut servers = Vec::new();
            while let Some(row) = rows.next().context("failed to read MCP server row")? {
                servers.push(mcp_server_secret_from_row(row)?);
            }
            Ok(servers)
        })
        .await
    }

    /// Inserts a new MCP server, refusing a duplicate name before writing.
    pub async fn insert_mcp_server(&self, server: &McpServerSecret) -> Result<(), StoreError> {
        let server = server.clone();
        self.with_conn(move |conn| {
            let exists: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM mcp_servers WHERE name = ?1)",
                    [&server.name],
                    |row| row.get(0),
                )
                .context("failed to check MCP server existence")?;
            if exists {
                return Err(anyhow::Error::new(StoreError::McpServerAlreadyExists {
                    name: server.name.clone(),
                }));
            }
            conn.execute(
                "INSERT INTO mcp_servers (name, url, enabled, auth, bearer_token,
                        oauth_client_id, oauth_client_secret, oauth_access_token,
                        oauth_refresh_token, oauth_expires_at_secs, oauth_scope,
                        added_at_secs)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    server.name,
                    server.url,
                    server.enabled,
                    server.auth.as_str(),
                    server.bearer_token,
                    server.oauth_client_id,
                    server.oauth_client_secret,
                    server.oauth_access_token,
                    server.oauth_refresh_token,
                    server.oauth_expires_at_secs,
                    server.oauth_scope,
                    server.added_at_secs,
                ],
            )
            .context("failed to insert MCP server")?;
            Ok(())
        })
        .await
    }

    /// Replaces one server's editable fields and secrets, leaving the name,
    /// added time, and OAuth tokens untouched unless new values are supplied.
    /// An unknown name fails with `McpServerNotFound`; a failed update leaves
    /// the old row unchanged.
    pub async fn update_mcp_server(
        &self,
        name: &str,
        url: &str,
        auth: McpAuth,
        bearer_token: Option<&str>,
        oauth_client_id: Option<&str>,
        oauth_client_secret: Option<&str>,
    ) -> Result<(), StoreError> {
        let name = name.to_string();
        let url = url.to_string();
        let bearer_token = bearer_token.map(str::to_string);
        let oauth_client_id = oauth_client_id.map(str::to_string);
        let oauth_client_secret = oauth_client_secret.map(str::to_string);
        self.with_mcp_server(&name, move |conn, name| {
            conn.execute(
                "UPDATE mcp_servers SET url = ?1, auth = ?2, bearer_token = ?3,
                        oauth_client_id = ?4, oauth_client_secret = ?5,
                        updated_at_secs = ?6
                 WHERE name = ?7",
                params![
                    url,
                    auth.as_str(),
                    bearer_token,
                    oauth_client_id,
                    oauth_client_secret,
                    bosun_common::time::unix_secs(SystemTime::now()),
                    name,
                ],
            )
            .context("failed to update MCP server")?;
            Ok(())
        })
        .await
    }

    /// Flips a server's enabled flag.
    pub async fn set_mcp_server_enabled(
        &self,
        name: &str,
        enabled: bool,
    ) -> Result<(), StoreError> {
        let name = name.to_string();
        self.with_mcp_server(&name, move |conn, name| {
            conn.execute(
                "UPDATE mcp_servers SET enabled = ?1 WHERE name = ?2",
                params![enabled, name],
            )
            .context("failed to update the MCP server enabled flag")?;
            Ok(())
        })
        .await
    }

    /// Deletes a server row.
    pub async fn remove_mcp_server(&self, name: &str) -> Result<(), StoreError> {
        let name = name.to_string();
        self.with_mcp_server(&name, move |conn, name| {
            conn.execute("DELETE FROM mcp_servers WHERE name = ?1", [name])
                .context("failed to delete MCP server")?;
            Ok(())
        })
        .await
    }

    /// Replaces a server's OAuth tokens in one write: the access token, the
    /// refresh token when present, the expiry, and the scopes the token was
    /// granted. `scope` is the granted set, or None when the server named
    /// none.
    pub async fn set_mcp_oauth_tokens(
        &self,
        name: &str,
        access_token: &str,
        refresh_token: Option<&str>,
        expires_at_secs: Option<i64>,
        scope: Option<&str>,
    ) -> Result<(), StoreError> {
        let name = name.to_string();
        let access_token = access_token.to_string();
        let refresh_token = refresh_token.map(str::to_string);
        let scope = scope.map(str::to_string);
        self.with_mcp_server(&name, move |conn, name| {
            conn.execute(
                "UPDATE mcp_servers SET oauth_access_token = ?1, oauth_refresh_token = ?2,
                        oauth_expires_at_secs = ?3, oauth_scope = ?4, updated_at_secs = ?5
                 WHERE name = ?6",
                params![
                    access_token,
                    refresh_token,
                    expires_at_secs,
                    scope,
                    bosun_common::time::unix_secs(SystemTime::now()),
                    name,
                ],
            )
            .context("failed to store the MCP OAuth tokens")?;
            Ok(())
        })
        .await
    }

    /// Records a connection failure on the server row.
    pub async fn set_mcp_server_error(
        &self,
        name: &str,
        last_error: &str,
    ) -> Result<(), StoreError> {
        let name = name.to_string();
        let last_error = last_error.to_string();
        self.with_mcp_server(&name, move |conn, name| {
            conn.execute(
                "UPDATE mcp_servers SET last_error = ?1 WHERE name = ?2",
                params![last_error, name],
            )
            .context("failed to record the MCP server error")?;
            Ok(())
        })
        .await
    }

    /// Clears a server's recorded connection error.
    pub async fn clear_mcp_server_error(&self, name: &str) -> Result<(), StoreError> {
        let name = name.to_string();
        self.with_mcp_server(&name, move |conn, name| {
            conn.execute(
                "UPDATE mcp_servers SET last_error = NULL WHERE name = ?1",
                [name],
            )
            .context("failed to clear the MCP server error")?;
            Ok(())
        })
        .await
    }

    /// Clears the recorded error only when it still starts with `prefix`, so a
    /// different failure recorded since the caller read the row survives. One
    /// statement, so no write can slip between a read and a clear.
    pub async fn clear_mcp_server_error_with_prefix(
        &self,
        name: &str,
        prefix: &str,
    ) -> Result<(), StoreError> {
        let name = name.to_string();
        let prefix = prefix.to_string();
        blocking(self.conn.clone(), move |conn| {
            conn.execute(
                "UPDATE mcp_servers SET last_error = NULL WHERE name = ?1 AND instr(last_error, ?2) = 1",
                params![name, prefix],
            )
            .context("failed to clear the MCP server error")?;
            Ok(())
        })
        .await
    }

    /// Runs `f` on the shared connection after checking the MCP server row
    /// exists, so writes fail with `McpServerNotFound` instead of silently
    /// succeeding.
    /// Stores a secret's value, or replaces the value of one that exists.
    /// A replaced secret keeps its creation time and its uses.
    pub async fn set_secret(
        &self,
        name: &str,
        value: &str,
        now_secs: i64,
    ) -> Result<(), StoreError> {
        let name = name.to_string();
        let value = value.to_string();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO secrets (name, value, created_at_secs, updated_at_secs)
                 VALUES (?1, ?2, ?3, ?3)
                 ON CONFLICT(name) DO UPDATE SET value = ?2, updated_at_secs = ?3",
                params![name, value, now_secs],
            )
            .context("failed to store the secret")?;
            Ok(())
        })
        .await
    }

    /// Every secret by name, without its value.
    pub async fn list_secrets(&self) -> Result<Vec<SecretInfo>, StoreError> {
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT name, created_at_secs, updated_at_secs, last_used_at_secs, uses
                     FROM secrets ORDER BY name",
                )
                .context("failed to prepare the secret list query")?;
            let rows = stmt
                .query_map([], |row| {
                    Ok(SecretInfo {
                        name: row.get(0)?,
                        created_at_secs: row.get(1)?,
                        updated_at_secs: row.get(2)?,
                        last_used_at_secs: row.get(3)?,
                        uses: row.get(4)?,
                    })
                })
                .context("failed to query the secrets")?;
            rows.collect::<Result<Vec<_>, _>>()
                .context("failed to read a secret row")
        })
        .await
    }

    pub async fn secret_names(&self) -> Result<Vec<String>, StoreError> {
        Ok(self
            .list_secrets()
            .await?
            .into_iter()
            .map(|secret| secret.name)
            .collect())
    }

    pub async fn delete_secret(&self, name: &str) -> Result<(), StoreError> {
        let name = name.to_string();
        self.with_conn(move |conn| {
            let deleted = conn
                .execute("DELETE FROM secrets WHERE name = ?1", [&name])
                .context("failed to delete the secret")?;
            if deleted == 0 {
                return Err(anyhow::Error::new(StoreError::SecretNotFound { name }));
            }
            Ok(())
        })
        .await
    }

    /// The values of the named secrets, for one tool call, and a use counted
    /// on each. An unknown name fails the whole call with `SecretNotFound`
    /// and counts nothing.
    /// The value of secret `name`, without counting a use: for a read the
    /// control plane makes for the reader, such as a pull request's state.
    pub async fn secret_value(&self, name: &str) -> Result<Option<String>, StoreError> {
        let name = name.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT value FROM secrets WHERE name = ?1",
                [&name],
                |row| row.get(0),
            )
            .optional()
            .context("failed to read the secret")
        })
        .await
    }

    pub async fn use_secrets(
        &self,
        names: &[String],
        now_secs: i64,
    ) -> Result<SecretEnv, StoreError> {
        let names: Vec<String> = names.to_vec();
        self.with_conn(move |conn| {
            let tx = transaction(conn)?;
            let mut env = BTreeMap::new();
            for name in names {
                if env.contains_key(&name) {
                    continue;
                }
                let value: Option<String> = tx
                    .query_row(
                        "SELECT value FROM secrets WHERE name = ?1",
                        [&name],
                        |row| row.get(0),
                    )
                    .optional()
                    .context("failed to read the secret")?;
                let Some(value) = value else {
                    return Err(anyhow::Error::new(StoreError::SecretNotFound { name }));
                };
                tx.execute(
                    "UPDATE secrets SET uses = uses + 1, last_used_at_secs = ?1 WHERE name = ?2",
                    params![now_secs, name],
                )
                .context("failed to count the secret's use")?;
                env.insert(name, value);
            }
            tx.commit().context("failed to commit the secrets' use")?;
            Ok(SecretEnv(env))
        })
        .await
    }

    /// A redactor over every stored value.
    pub async fn redactor(&self) -> Result<Redactor, StoreError> {
        self.with_conn(move |conn| stored_redactor(conn)).await
    }

    async fn with_mcp_server<T, F>(&self, name: &str, f: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: FnOnce(&mut rusqlite::Connection, &str) -> Result<T, anyhow::Error> + Send + 'static,
    {
        let name = name.to_string();
        blocking(self.conn.clone(), move |conn| {
            ensure_mcp_server_exists(conn, &name)?;
            f(conn, &name)
        })
        .await
    }
}

fn stored_redactor(conn: &rusqlite::Connection) -> Result<Redactor, anyhow::Error> {
    let mut stmt = conn
        .prepare_cached("SELECT name, value FROM secrets")
        .context("failed to prepare the secret values query")?;
    let rows = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .context("failed to query the secret values")?;
    let secrets = rows
        .collect::<Result<Vec<(String, String)>, _>>()
        .context("failed to read a secret value")?;
    Ok(Redactor::new(secrets))
}

fn transaction(
    conn: &mut rusqlite::Connection,
) -> Result<rusqlite::Transaction<'_>, anyhow::Error> {
    conn.transaction().context("failed to begin transaction")
}

fn append_event(
    conn: &rusqlite::Connection,
    session_id: &str,
    label: &str,
    event: &Event,
) -> Result<i64, anyhow::Error> {
    conn.execute(
        "INSERT INTO events (session_id, payload) VALUES (?1, ?2)",
        params![session_id, serde_json::to_string(event)?],
    )
    .with_context(|| format!("failed to append {label} event"))?;
    Ok(conn.last_insert_rowid())
}

/// A decision's columns, in the order `decision_from_row` reads them.
const DECISION_COLUMNS: &str = "id, root_id, session_id, title, why, options_considered, files, made, state, created_at_ms, chat_session_id";

/// Inserts a decision of `session_id` in its session's tree, and appends the
/// event that carries it. A decision made with the reader is settled when it
/// is made, so it starts kept.
///
/// `at_message_id` is the row of the session's thread the decision was made
/// at, where a chat about it cuts the thread.
fn insert_decision(
    tx: &rusqlite::Transaction,
    session_id: &str,
    decision: &NewDecision,
    at_message_id: Option<i64>,
) -> Result<Decision, anyhow::Error> {
    let root_id: String = tx
        .query_row(
            "SELECT owner_id FROM sessions WHERE id = ?1",
            [session_id],
            |row| row.get(0),
        )
        .context("failed to read the decision's tree")?;
    let state = match decision.made {
        DecisionMade::Alone => DecisionState::Open,
        DecisionMade::WithReader => DecisionState::Kept,
    };
    let created_at_ms = bosun_common::time::unix_ms(SystemTime::now());
    tx.execute(
        "INSERT INTO decisions (root_id, session_id, title, why, options_considered, files, made, state, created_at_ms, at_message_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            root_id,
            session_id,
            decision.title,
            decision.why,
            serde_json::to_string(&decision.options_considered)?,
            serde_json::to_string(&decision.files)?,
            decision.made.as_str(),
            state.as_str(),
            created_at_ms as i64,
            at_message_id,
        ],
    )
    .context("failed to insert the decision")?;
    let recorded = Decision {
        id: tx.last_insert_rowid(),
        root_id,
        session_id: session_id.to_string(),
        title: decision.title.clone(),
        why: decision.why.clone(),
        options_considered: decision.options_considered.clone(),
        files: decision.files.clone(),
        made: decision.made,
        state,
        created_at_ms,
        chat_session_id: None,
        moves: DecisionMoves::of(decision.made, state),
    };
    append_decision_event(tx, &recorded)?;
    Ok(recorded)
}

fn append_decision_event(
    tx: &rusqlite::Transaction,
    decision: &Decision,
) -> Result<i64, anyhow::Error> {
    append_event(
        tx,
        &decision.session_id,
        "decision",
        &Event::Decision {
            at_ms: Some(bosun_common::time::unix_ms(SystemTime::now())),
            decision: decision.clone(),
        },
    )
}

/// The decisions the reader made by answering `questions`: one for each
/// question when the reader answered them one by one, else one for the whole
/// ask with the answer's text.
fn answered_decisions(
    questions: &[bosun_common::ask::Question],
    answer: &str,
    answers: &[String],
) -> Vec<NewDecision> {
    let decision = |questions: &[&bosun_common::ask::Question], why: &str| NewDecision {
        title: bosun_common::crew::clip(
            &questions
                .iter()
                .map(|question| question.message.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
            MAX_TITLE_CHARS,
        ),
        why: why.to_string(),
        options_considered: questions
            .iter()
            .flat_map(|question| question.options.iter().map(|option| option.label.clone()))
            .collect(),
        files: Vec::new(),
        made: DecisionMade::WithReader,
    };
    if answers.len() == questions.len() {
        questions
            .iter()
            .zip(answers)
            .map(|(question, answer)| decision(&[question], answer))
            .collect()
    } else {
        vec![decision(&questions.iter().collect::<Vec<_>>(), answer)]
    }
}

fn read_decision(conn: &rusqlite::Connection, id: i64) -> Result<Option<Decision>, anyhow::Error> {
    let mut stmt = conn
        .prepare_cached(&format!(
            "SELECT {DECISION_COLUMNS} FROM decisions WHERE id = ?1"
        ))
        .context("failed to prepare the decision query")?;
    let mut rows = stmt.query([id]).context("failed to query the decision")?;
    match rows.next().context("failed to read the decision row")? {
        Some(row) => Ok(Some(decision_from_row(row)?)),
        None => Ok(None),
    }
}

fn decision_from_row(row: &rusqlite::Row) -> Result<Decision, anyhow::Error> {
    let list = |index: usize| -> Result<Vec<String>, anyhow::Error> {
        let text: String = row.get(index)?;
        serde_json::from_str(&text).context("failed to parse a decision's list")
    };
    let made: DecisionMade = serde_json::from_value(Value::String(row.get(7)?))
        .context("failed to parse a decision's maker")?;
    let state: DecisionState = serde_json::from_value(Value::String(row.get(8)?))
        .context("failed to parse a decision's state")?;
    Ok(Decision {
        id: row.get(0)?,
        root_id: row.get(1)?,
        session_id: row.get(2)?,
        title: row.get(3)?,
        why: row.get(4)?,
        options_considered: list(5)?,
        files: list(6)?,
        made,
        state,
        created_at_ms: row.get::<_, i64>(9)? as u64,
        chat_session_id: row.get(10)?,
        moves: DecisionMoves::of(made, state),
    })
}

/// A session's columns, in the order `session_from_row` reads them: one place
/// names them, so a query cannot drift from the row it builds.
const SESSION_COLUMNS: &str = "id, node, repo_url, git_ref, dir, model, persona, permission, allowed_tools, mcp_servers, state, created_at_secs, prompt, parent_id, owner_id, interrupt_cause, summary";

/// The condition on `sessions` that leaves out the chats about decisions.
const NOT_A_DECISION_CHAT: &str =
    "id NOT IN (SELECT chat_session_id FROM decisions WHERE chat_session_id IS NOT NULL)";

/// The sessions that meet `filter`, a condition on `sessions` with its
/// parameters in `params`, ordered by id.
fn read_sessions<P: rusqlite::Params>(
    conn: &rusqlite::Connection,
    filter: &str,
    params: P,
) -> Result<Vec<Session>, anyhow::Error> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {SESSION_COLUMNS} FROM sessions WHERE {filter} ORDER BY id"
        ))
        .context("failed to prepare session list query")?;
    let mut rows = stmt.query(params).context("failed to query sessions")?;
    let mut sessions = Vec::new();
    while let Some(row) = rows.next().context("failed to read session row")? {
        sessions.push(session_from_row(row)?);
    }
    Ok(sessions)
}

fn read_session(conn: &rusqlite::Connection, id: &str) -> Result<Option<Session>, anyhow::Error> {
    Ok(read_sessions(conn, "id = ?1", [id])?.into_iter().next())
}

/// The session's window: its active messages with their row ids, oldest
/// first.
fn read_window(
    conn: &rusqlite::Connection,
    session_id: &str,
) -> Result<Vec<(i64, Message)>, anyhow::Error> {
    let mut stmt = conn
        .prepare(
            "SELECT id, role, block FROM messages WHERE session_id = ?1 AND archived = 0 ORDER BY id",
        )
        .context("failed to prepare the window query")?;
    let rows = stmt
        .query_map([session_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .context("failed to query the window")?;
    let mut window = Vec::new();
    for row in rows {
        let (id, role, block) = row.context("failed to read the window")?;
        window.push((
            id,
            Message {
                role: serde_json::from_str(&role).context("failed to parse role")?,
                block: serde_json::from_str(&block).context("failed to parse block")?,
            },
        ));
    }
    Ok(window)
}

/// Copies the tool-call rows of session `from` that `messages` name into
/// session `to`, so the copy's own tool-call records match the thread it
/// copied.
fn copy_tool_calls(
    tx: &rusqlite::Transaction,
    to: &str,
    from: &str,
    messages: &[Message],
) -> Result<(), anyhow::Error> {
    for message in messages {
        let Block::ToolCall { id: call_id, .. } = &message.block else {
            continue;
        };
        tx.execute(
            "INSERT INTO tool_calls (session_id, call_id, name, args, result, is_error)
             SELECT ?1, call_id, name, args, result, is_error FROM tool_calls
             WHERE session_id = ?2 AND call_id = ?3
             ON CONFLICT(session_id, call_id) DO NOTHING",
            params![to, from, call_id],
        )
        .context("failed to copy a tool call row")?;
    }
    Ok(())
}

/// Sets the session's state and appends the `Event::State` that carries it,
/// in the caller's transaction.
fn set_state_tx(
    tx: &rusqlite::Transaction,
    session_id: &str,
    state: SessionState,
) -> Result<(), anyhow::Error> {
    tx.execute(
        "UPDATE sessions SET state = ?1 WHERE id = ?2",
        params![serde_json::to_string(&state)?, session_id],
    )
    .context("failed to update session state")?;
    append_event(
        tx,
        session_id,
        "state",
        &Event::State {
            at_ms: Some(bosun_common::time::unix_ms(SystemTime::now())),
            state,
            interrupt_cause: None,
        },
    )?;
    Ok(())
}

/// The messages the session's events carry, oldest first: for a chat about
/// a decision, the chat itself and not the thread it copied.
fn chat_messages(
    tx: &rusqlite::Transaction,
    session_id: &str,
) -> Result<Vec<Message>, anyhow::Error> {
    let mut stmt = tx
        .prepare("SELECT seq, session_id, payload FROM events WHERE session_id = ?1 ORDER BY seq")
        .context("failed to prepare the chat's events query")?;
    let mut rows = stmt
        .query([session_id])
        .context("failed to query the chat's events")?;
    let read = read_event_rows(&mut rows)?;
    Ok(read
        .events
        .into_iter()
        .filter_map(|scoped| match scoped.event {
            Event::Message { message, .. } => Some(message),
            _ => None,
        })
        .collect())
}

/// Writes one message row with no event: a row the session's model reads
/// and its readers do not see.
fn insert_message_row(
    tx: &rusqlite::Transaction,
    session_id: &str,
    message: &Message,
) -> Result<i64, anyhow::Error> {
    tx.execute(
        "INSERT INTO messages (session_id, role, block) VALUES (?1, ?2, ?3)",
        params![
            session_id,
            serde_json::to_string(&message.role)?,
            serde_json::to_string(&message.block)?,
        ],
    )
    .context("failed to insert message")?;
    Ok(tx.last_insert_rowid())
}

/// Writes one session row, in whatever transaction the caller holds: a fork
/// writes its row inside the transaction that copies the thread it started from.
fn insert_session(conn: &rusqlite::Connection, session: &Session) -> Result<(), anyhow::Error> {
    let permission = serde_json::to_string(&session.permission)?;
    let state = serde_json::to_string(&session.state)?;
    let interrupt_cause = session
        .interrupt_cause
        .map(|cause| serde_json::to_string(&cause))
        .transpose()?;
    conn.execute(
        "INSERT INTO sessions (id, node, repo_url, git_ref, dir, model, persona, permission, allowed_tools, mcp_servers, state, created_at_secs, prompt, parent_id, owner_id, interrupt_cause, summary)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
        params![
            session.id,
            session.node,
            session.repo_url,
            session.git_ref,
            session.dir,
            session.model,
            session.persona,
            permission,
            session.allowed_tools,
            session.mcp_servers,
            state,
            session.created_at_secs,
            session.prompt,
            session.parent_id,
            session.owner_id,
            interrupt_cause,
            session.summary,
        ],
    )
    .context("failed to insert session")?;
    Ok(())
}

/// Appends one message row for a session, and the `message` event that carries
/// it to the session's readers, so a stored line and a replayed one are the same
/// line. Returns the row's id.
fn insert_message(
    tx: &rusqlite::Transaction,
    session_id: &str,
    message: &Message,
) -> Result<i64, anyhow::Error> {
    Ok(insert_stored_message(tx, session_id, message.clone())?.0)
}

/// Appends one message row and its event, and returns the row's id with the
/// message as stored. A tool result is stored with each secret value
/// replaced, so neither the transcript, its events nor the model's requests
/// hold a value.
fn insert_stored_message(
    tx: &rusqlite::Transaction,
    session_id: &str,
    mut message: Message,
) -> Result<(i64, Message), anyhow::Error> {
    if let Block::ToolResult { content, .. } = &mut message.block {
        stored_redactor(tx)?.redact_value(content);
    }
    let message_id = insert_message_row(tx, session_id, &message)?;
    append_event(
        tx,
        session_id,
        "message",
        &Event::Message {
            at_ms: Some(bosun_common::time::unix_ms(SystemTime::now())),
            message: message.clone(),
        },
    )?;
    Ok((message_id, message))
}

/// The one clear cut both callers run in their transaction: the marker row, the
/// archive cut at it, and the rows the cut would otherwise swallow put back in
/// the window.
///
/// `own` names the rows a clearing turn wrote itself, which the boundary
/// retires with the history; every other row that was active when the cut ran
/// is put back, because the session has not read it. `None` is the reader's
/// clear: it retires every active row and restores none.
///
/// `instructions` is what the marker records. It is the empty string when the
/// caller writes no instructions row, which is the reader's clear: the caller
/// appends that row itself, inside the same transaction, when it has one.
///
/// Returns the marker's id.
fn cut_context_tx(
    tx: &rusqlite::Transaction,
    session_id: &str,
    own: Option<&[i64]>,
    reason: &str,
    instructions: &str,
) -> Result<i64, anyhow::Error> {
    let unread: Vec<i64> = match own {
        // The window as it stands inside the transaction: what the model could
        // read, which is what the boundary is about.
        Some(own) => {
            let mut stmt = tx
                .prepare(
                    "SELECT id FROM messages WHERE session_id = ?1 AND archived = 0 ORDER BY id",
                )
                .context("failed to prepare the window query")?;
            let active: Vec<i64> = stmt
                .query_map(params![session_id], |row| row.get(0))?
                .collect::<Result<Vec<i64>, _>>()
                .context("failed to read the window")?;
            active.into_iter().filter(|id| !own.contains(id)).collect()
        }
        None => Vec::new(),
    };
    let marker_id = insert_message(
        tx,
        session_id,
        &Message {
            role: Role::Assistant,
            block: Block::ContextCleared {
                reason: reason.to_string(),
                instructions: instructions.to_string(),
            },
        },
    )?;
    tx.execute(
        "UPDATE messages SET archived = 1 WHERE session_id = ?1 AND id <= ?2",
        params![session_id, marker_id],
    )
    .context("failed to archive the cleared history")?;
    for id in unread {
        tx.execute(
            "UPDATE messages SET archived = 0 WHERE session_id = ?1 AND id = ?2",
            params![session_id, id],
        )
        .context("failed to keep an unread message in the window")?;
    }
    Ok(marker_id)
}

/// Writes `file` as the tree's newest row for its path, summed with the row
/// the path already has.
fn merge_tree_file(
    tx: &rusqlite::Transaction,
    root_id: &str,
    file: FileChange,
) -> Result<(), anyhow::Error> {
    let earlier = tx
        .query_row(
            "SELECT path, op, added, removed, by_session, at_ms, diff
             FROM tree_files WHERE root_id = ?1 AND path = ?2",
            params![root_id, file.path],
            |row| Ok(tree_file_from_row(row)),
        )
        .optional()
        .context("failed to read the path's tree file row")?
        .transpose()?;
    let file = match earlier {
        Some(earlier) => record_file(earlier, file),
        None => file,
    };
    let (added, removed) = file.lines.unzip();
    tx.execute(
        "INSERT OR REPLACE INTO tree_files (root_id, path, op, added, removed, by_session, at_ms, diff)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            root_id,
            file.path,
            serde_json::to_string(&file.op)?,
            added.map(|n| n as i64),
            removed.map(|n| n as i64),
            file.by,
            file.at_ms.map(|at| at as i64),
            serde_json::to_string(&file.diff)?,
        ],
    )
    .context("failed to write the tree file row")?;
    Ok(())
}

fn tree_file_from_row(row: &rusqlite::Row) -> Result<FileChange, anyhow::Error> {
    let op: String = row.get("op")?;
    let added: Option<i64> = row.get("added")?;
    let removed: Option<i64> = row.get("removed")?;
    let at_ms: Option<i64> = row.get("at_ms")?;
    let diff: String = row.get("diff")?;
    Ok(FileChange {
        path: row.get("path")?,
        op: serde_json::from_str::<FileOp>(&op).context("failed to parse the file op")?,
        lines: added.zip(removed).map(|(a, r)| (a as u64, r as u64)),
        by: row.get("by_session")?,
        at_ms: at_ms.map(|at| at as u64),
        diff: serde_json::from_str(&diff).context("failed to parse the file diff")?,
    })
}

/// The session's pending raised ask row, when it has one.
fn read_pending_ask(
    conn: &rusqlite::Connection,
    session_id: &str,
) -> Result<Option<PendingAsk>, anyhow::Error> {
    let row = conn.query_row(
        "SELECT session_id, child_id, origin_leaf, question, ask_message_id
         FROM pending_asks WHERE session_id = ?1",
        [session_id],
        |row| {
            Ok(PendingAsk {
                session_id: row.get(0)?,
                child_id: row.get(1)?,
                origin_leaf: row.get(2)?,
                question: row.get(3)?,
                ask_message_id: row.get(4)?,
            })
        },
    );
    match row {
        Ok(pending) => Ok(Some(pending)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Records the user's answer on the Ask block in row `message_id`, and appends
/// the answered ask as a durable event, which replays as the ask's resolved
/// form on the session's stream. Compaction archives the block's row but never
/// deletes it, so the update always finds it; a block that is no longer an
/// ask, or one that already carries an answer, is left alone.
fn record_ask_answer(
    tx: &rusqlite::Transaction,
    session_id: &str,
    message_id: i64,
    answer: &str,
    answers: &[String],
) -> Result<(), anyhow::Error> {
    let row = tx.query_row(
        "SELECT block FROM messages WHERE id = ?1 AND session_id = ?2",
        params![message_id, session_id],
        |row| row.get::<_, String>(0),
    );
    let raw = match row {
        Ok(raw) => raw,
        Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let block: Block = serde_json::from_str(&raw).context("failed to parse message block")?;
    let Block::Ask(ask @ Ask { answer: None, .. }) = block else {
        return Ok(());
    };
    for decision in answered_decisions(&ask.questions, answer, answers) {
        insert_decision(tx, session_id, &decision, Some(message_id))?;
    }
    let answered = Block::Ask(Ask {
        answer: Some(answer.to_string()),
        answers: answers.to_vec(),
        ..ask
    });
    tx.execute(
        "UPDATE messages SET block = ?1 WHERE id = ?2 AND session_id = ?3",
        params![
            serde_json::to_string(&answered).context("failed to serialize the answered ask")?,
            message_id,
            session_id,
        ],
    )
    .context("failed to record the ask answer")?;
    append_event(
        tx,
        session_id,
        "answered ask",
        &Event::Message {
            at_ms: Some(bosun_common::time::unix_ms(SystemTime::now())),
            message: Message {
                role: Role::Assistant,
                block: answered,
            },
        },
    )?;
    Ok(())
}

/// The ask the session's thread ends in, with its row id, while it has no
/// answer.
fn read_open_ask(
    conn: &rusqlite::Connection,
    session_id: &str,
) -> Result<Option<(i64, Ask)>, anyhow::Error> {
    let last = conn.query_row(
        "SELECT id, block FROM messages WHERE session_id = ?1 AND archived = 0
         ORDER BY id DESC LIMIT 1",
        params![session_id],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
    );
    let (id, raw) = match last {
        Ok(last) => last,
        Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let block: Block =
        serde_json::from_str(&raw).context("failed to parse the last message block")?;
    Ok(match block {
        Block::Ask(ask @ Ask { answer: None, .. }) => Some((id, ask)),
        _ => None,
    })
}

/// Runs `f` against the shared connection on a blocking thread, converting the
/// join error and the inner error into `StoreError`. Keeps the store usable
/// from async code without blocking the runtime.
async fn blocking<T, F>(conn: Arc<Mutex<rusqlite::Connection>>, f: F) -> Result<T, StoreError>
where
    T: Send + 'static,
    F: FnOnce(&mut rusqlite::Connection) -> Result<T, anyhow::Error> + Send + 'static,
{
    let result = tokio::task::spawn_blocking(move || {
        let mut guard = conn.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        f(&mut guard)
    })
    .await
    .context("store task failed")?;
    match result {
        Ok(value) => Ok(value),
        // A store error (a missing session) is returned verbatim instead of
        // being wrapped in Internal.
        Err(error) => match error.downcast::<StoreError>() {
            Ok(store_error) => Err(store_error),
            Err(error) => Err(StoreError::Internal(error)),
        },
    }
}

/// Checks that the session row exists, so writes to dependent tables fail
/// with `SessionNotFound` instead of silently inserting orphan rows.
fn ensure_session_exists(conn: &rusqlite::Connection, id: &str) -> Result<(), anyhow::Error> {
    let exists: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1)",
            [id],
            |row| row.get(0),
        )
        .context("failed to check session existence")?;
    if exists {
        Ok(())
    } else {
        Err(anyhow::Error::new(StoreError::SessionNotFound {
            id: id.to_string(),
        }))
    }
}

/// Checks that the skill repo row exists, so repo writes fail with
/// `RepoNotFound` instead of silently succeeding or inserting orphan
/// packages.
fn ensure_skill_repo_exists(conn: &rusqlite::Connection, repo: &str) -> Result<(), anyhow::Error> {
    let exists: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM skill_repos WHERE repo = ?1)",
            [repo],
            |row| row.get(0),
        )
        .context("failed to check skill repo existence")?;
    if exists {
        Ok(())
    } else {
        Err(anyhow::Error::new(StoreError::RepoNotFound {
            repo: repo.to_string(),
        }))
    }
}

/// Checks that the MCP server row exists, so server writes fail with
/// `McpServerNotFound` instead of silently succeeding.
fn ensure_mcp_server_exists(conn: &rusqlite::Connection, name: &str) -> Result<(), anyhow::Error> {
    let exists: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM mcp_servers WHERE name = ?1)",
            [name],
            |row| row.get(0),
        )
        .context("failed to check MCP server existence")?;
    if exists {
        Ok(())
    } else {
        Err(anyhow::Error::new(StoreError::McpServerNotFound {
            name: name.to_string(),
        }))
    }
}

/// Event rows as `read_event_rows` read them.
struct EventRows {
    events: Vec<ScopedEvent>,
    last_seq: Option<i64>,
    /// The rows whose payload does not parse: seq, session and the error.
    skipped: Vec<(i64, String, String)>,
}

impl EventRows {
    /// Logs the skipped rows. It runs after the blocking read returns, so the
    /// lines carry the caller's span.
    fn log_skipped(&self) {
        for (seq, session_id, error) in &self.skipped {
            warn!(
                session_id = %session_id,
                seq,
                error = %error,
                "skipped an event whose payload does not parse"
            );
        }
    }
}

/// Reads event rows in order. A row whose payload does not parse is skipped,
/// so one bad row does not stop every later read of its scope, and its seq
/// still counts in `last_seq`, so a cursor moves past it.
fn read_event_rows(rows: &mut rusqlite::Rows<'_>) -> Result<EventRows, anyhow::Error> {
    let mut read = EventRows {
        events: Vec::new(),
        last_seq: None,
        skipped: Vec::new(),
    };
    while let Some(row) = rows.next().context("failed to read event row")? {
        let seq: i64 = row.get("seq")?;
        let session_id: String = row.get("session_id")?;
        let payload: String = row.get("payload")?;
        read.last_seq = Some(seq);
        match serde_json::from_str(&payload) {
            Ok(event) => read.events.push(ScopedEvent {
                seq,
                session_id,
                event,
            }),
            Err(error) => read.skipped.push((seq, session_id, error.to_string())),
        }
    }
    Ok(read)
}

/// Whether `column` is one of `table`'s columns, for additive migrations.
fn column_exists(
    conn: &rusqlite::Connection,
    table: &str,
    column: &str,
) -> Result<bool, anyhow::Error> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .context("failed to prepare the table_info query")?;
    let mut rows = stmt.query([]).context("failed to query table_info")?;
    while let Some(row) = rows.next().context("failed to read table_info row")? {
        let name: String = row.get("name").context("table_info has no name column")?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn session_from_row(row: &rusqlite::Row) -> Result<Session, anyhow::Error> {
    let permission: String = row.get("permission")?;
    let state: String = row.get("state")?;
    let interrupt_cause: Option<String> = row.get("interrupt_cause")?;
    Ok(Session {
        id: row.get("id")?,
        node: row.get("node")?,
        repo_url: row.get("repo_url")?,
        git_ref: row.get("git_ref")?,
        dir: row.get("dir")?,
        model: row.get("model")?,
        persona: row.get("persona")?,
        parent_id: row.get("parent_id")?,
        owner_id: row.get("owner_id")?,
        permission: serde_json::from_str(&permission).context("failed to parse permission")?,
        allowed_tools: row.get("allowed_tools")?,
        mcp_servers: row.get("mcp_servers")?,
        state: serde_json::from_str(&state).context("failed to parse state")?,
        interrupt_cause: interrupt_cause
            .map(|raw| serde_json::from_str(&raw).context("failed to parse interrupt cause"))
            .transpose()?,
        created_at_secs: row.get("created_at_secs")?,
        prompt: row.get("prompt")?,
        summary: row.get("summary")?,
    })
}

fn skill_repo_from_row(row: &rusqlite::Row) -> Result<SkillRepo, anyhow::Error> {
    Ok(SkillRepo {
        repo: row.get("repo")?,
        host: row.get("host")?,
        r#ref: row.get("ref")?,
        sha: row.get("sha")?,
        enabled: row.get("enabled")?,
        added_at_secs: row.get("added_at_secs")?,
        updated_at_secs: row.get("updated_at_secs")?,
        last_error: row.get("last_error")?,
        package_count: row.get("package_count")?,
    })
}

fn mcp_auth_from_row(value: &str) -> Result<McpAuth, anyhow::Error> {
    match value {
        "none" => Ok(McpAuth::None),
        "bearer" => Ok(McpAuth::Bearer),
        "oauth" => Ok(McpAuth::OAuth),
        other => anyhow::bail!("unknown MCP auth kind {other}"),
    }
}

/// Builds the public row. The query must select the secret columns only as
/// `oauth_access_token` (used to derive `oauth_authorized`); no other secret
/// column is read.
fn mcp_server_from_row(row: &rusqlite::Row) -> Result<McpServer, anyhow::Error> {
    let auth: String = row.get("auth")?;
    let oauth_access_token: Option<String> = row.get("oauth_access_token")?;
    Ok(McpServer {
        name: row.get("name")?,
        url: row.get("url")?,
        enabled: row.get("enabled")?,
        auth: mcp_auth_from_row(&auth)?,
        oauth_authorized: oauth_access_token.is_some(),
        oauth_expires_at_secs: row.get("oauth_expires_at_secs")?,
        // Only the connection manager knows a pending step-up URL, so a row
        // read straight from the store never carries one.
        reauthorize_url: None,
        added_at_secs: row.get("added_at_secs")?,
        updated_at_secs: row.get("updated_at_secs")?,
        last_error: row.get("last_error")?,
    })
}

fn mcp_server_secret_from_row(row: &rusqlite::Row) -> Result<McpServerSecret, anyhow::Error> {
    let auth: String = row.get("auth")?;
    Ok(McpServerSecret {
        name: row.get("name")?,
        url: row.get("url")?,
        enabled: row.get("enabled")?,
        auth: mcp_auth_from_row(&auth)?,
        bearer_token: row.get("bearer_token")?,
        oauth_client_id: row.get("oauth_client_id")?,
        oauth_client_secret: row.get("oauth_client_secret")?,
        oauth_access_token: row.get("oauth_access_token")?,
        oauth_refresh_token: row.get("oauth_refresh_token")?,
        oauth_expires_at_secs: row.get("oauth_expires_at_secs")?,
        oauth_scope: row.get("oauth_scope")?,
        added_at_secs: row.get("added_at_secs")?,
        updated_at_secs: row.get("updated_at_secs")?,
        last_error: row.get("last_error")?,
    })
}

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

    use bosun_common::ask::Question;
    use bosun_common::session::ActivityPhase;
    use serde_json::json;
    use tempfile::tempdir;

    use super::*;

    fn session(id: &str) -> Session {
        Session {
            id: id.to_string(),
            node: "node-1".to_string(),
            repo_url: Some("https://github.com/example/repo".to_string()),
            git_ref: Some("main".to_string()),
            dir: "/work/repo".to_string(),
            model: "claude".to_string(),
            persona: Some("coder".to_string()),
            parent_id: None,
            owner_id: id.to_string(),
            permission: Permission::ReadWrite,
            allowed_tools: "shell, file_read".to_string(),
            mcp_servers: "srv-a,srv-b".to_string(),
            state: SessionState::Running,
            interrupt_cause: None,
            created_at_secs: 1_700_000_000,
            prompt: Some("finish the feature".to_string()),
            summary: None,
        }
    }

    /// A child of `session(owner)`: born on the parent's node and directory.
    fn child_session(id: &str, owner: &str) -> Session {
        let parent = session(owner);
        Session {
            id: id.to_string(),
            repo_url: None,
            git_ref: None,
            dir: parent.dir.clone(),
            persona: Some("reviewer".to_string()),
            parent_id: Some(parent.id),
            owner_id: owner.to_string(),
            permission: Permission::ReadOnly,
            allowed_tools: "file_read, grep".to_string(),
            mcp_servers: "".to_string(),
            state: SessionState::Creating,
            prompt: Some("review the change".to_string()),
            ..session(id)
        }
    }

    fn assert_session_eq(actual: &Session, expected: &Session) {
        assert_eq!(actual.id, expected.id);
        assert_eq!(actual.node, expected.node);
        assert_eq!(actual.repo_url, expected.repo_url);
        assert_eq!(actual.git_ref, expected.git_ref);
        assert_eq!(actual.dir, expected.dir);
        assert_eq!(actual.model, expected.model);
        assert_eq!(actual.persona, expected.persona);
        assert_eq!(actual.parent_id, expected.parent_id);
        assert_eq!(actual.owner_id, expected.owner_id);
        assert_eq!(actual.permission, expected.permission);
        assert_eq!(actual.allowed_tools, expected.allowed_tools);
        assert_eq!(actual.mcp_servers, expected.mcp_servers);
        assert_eq!(actual.state, expected.state);
        assert_eq!(actual.interrupt_cause, expected.interrupt_cause);
        assert_eq!(actual.created_at_secs, expected.created_at_secs);
        assert_eq!(actual.prompt, expected.prompt);
        assert_eq!(actual.summary, expected.summary);
    }

    #[tokio::test]
    async fn a_summary_written_at_creation_reads_back() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        let created = Session {
            summary: Some("port the harness contract".to_string()),
            ..session("a")
        };
        let child = Session {
            parent_id: Some("a".to_string()),
            summary: Some("review the change".to_string()),
            ..session("b")
        };

        store.create_session(&created).await.unwrap();
        store.create_session(&child).await.unwrap();

        assert_session_eq(&store.get_session("a").await.unwrap().unwrap(), &created);
        // The list, and the child query the loop reads for its manifest, both
        // carry the summary too.
        assert_session_eq(&store.list_sessions().await.unwrap()[0], &created);
        assert_session_eq(&store.child_sessions("a").await.unwrap()[0], &child);
    }

    #[tokio::test]
    async fn open_creates_file_enables_wal_and_creates_tables() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        let store = Store::open(&path).unwrap();

        assert!(path.exists());

        let conn = rusqlite::Connection::open(&path).unwrap();
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "wal");

        let mut stmt = conn
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
            )
            .unwrap();
        let mut tables: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        tables.sort();
        assert_eq!(
            tables,
            [
                "decisions",
                "events",
                "mcp_servers",
                "messages",
                "model_calls",
                "pending_asks",
                "push_key",
                "push_subscriptions",
                "reader",
                "secrets",
                "sessions",
                "skill_packages",
                "skill_references",
                "skill_repos",
                "tool_calls",
                "tree_files"
            ]
        );

        drop(store);
    }

    #[tokio::test]
    async fn the_first_push_key_stored_is_the_one_kept() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        assert_eq!(store.keep_push_key(vec![1, 2]).await.unwrap(), vec![1, 2]);
        assert_eq!(
            store.keep_push_key(vec![3, 4]).await.unwrap(),
            vec![1, 2],
            "a second candidate must not replace the key browsers subscribed with"
        );
    }

    #[tokio::test]
    async fn a_push_subscription_is_kept_once_per_endpoint_until_removed() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        let subscription = |endpoint: &str, auth: &str| PushSubscription {
            endpoint: endpoint.into(),
            p256dh: "key".into(),
            auth: auth.into(),
            origin: "https://pane.example".into(),
        };
        store
            .add_push_subscription(&subscription("https://push.example/a", "old"))
            .await
            .unwrap();
        store
            .add_push_subscription(&subscription("https://push.example/a", "new"))
            .await
            .unwrap();
        store
            .add_push_subscription(&subscription("https://push.example/b", "b"))
            .await
            .unwrap();
        let mut stored = store.push_subscriptions().await.unwrap();
        stored.sort_by(|a, b| a.endpoint.cmp(&b.endpoint));
        assert_eq!(
            stored,
            vec![
                subscription("https://push.example/a", "new"),
                subscription("https://push.example/b", "b"),
            ]
        );

        assert!(
            store
                .remove_push_subscription("https://push.example/a")
                .await
                .unwrap()
        );
        assert!(
            !store
                .remove_push_subscription("https://push.example/a")
                .await
                .unwrap()
        );
        assert_eq!(store.push_subscriptions().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn open_drops_the_unused_tables_of_an_older_database() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE merged_lanes (project TEXT NOT NULL, branch TEXT NOT NULL);
                 CREATE TABLE persona_avatars (persona TEXT PRIMARY KEY, seed TEXT NOT NULL);",
            )
            .unwrap();

        let store = Store::open(&path).unwrap();

        let conn = rusqlite::Connection::open(&path).unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'
                 AND name IN ('merged_lanes', 'persona_avatars')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
        drop(store);
    }

    #[tokio::test]
    async fn sessions_round_trip_and_list_is_sorted_by_id() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();

        store.create_session(&session("b")).await.unwrap();
        store.create_session(&session("a")).await.unwrap();
        store.create_session(&session("c")).await.unwrap();

        assert_session_eq(
            &store.get_session("a").await.unwrap().unwrap(),
            &session("a"),
        );
        assert!(store.get_session("missing").await.unwrap().is_none());

        let listed = store.list_sessions().await.unwrap();
        let ids: Vec<&str> = listed.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "c"]);
        for s in &listed {
            assert_session_eq(s, &session(&s.id));
        }
    }

    #[tokio::test]
    async fn set_state_and_set_permission_persist() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();

        store.create_session(&session("a")).await.unwrap();

        store
            .set_state("a", SessionState::WaitingForInput)
            .await
            .unwrap();
        store
            .set_permission("a", Permission::ReadOnly)
            .await
            .unwrap();

        let s = store.get_session("a").await.unwrap().unwrap();
        assert_eq!(s.state, SessionState::WaitingForInput);
        assert_eq!(s.permission, Permission::ReadOnly);

        let events = store.events_after("a", 0).await.unwrap();
        assert_eq!(events.len(), 2);
        assert!(
            matches!(&events[0].1, Event::State { state, .. } if *state == SessionState::WaitingForInput)
        );
        assert!(
            matches!(&events[1].1, Event::Permission { permission, .. } if *permission == Permission::ReadOnly)
        );
        for (_, event) in &events {
            assert!(event.at_ms().is_some(), "{event:?} is unstamped");
        }
    }

    #[tokio::test]
    async fn set_summary_persists_without_touching_the_transcript() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("a")).await.unwrap();

        store
            .set_summary("a", "port the loop to the control plane")
            .await
            .unwrap();

        let stored = store.get_session("a").await.unwrap().unwrap();
        assert_eq!(
            stored.summary.as_deref(),
            Some("port the loop to the control plane")
        );
        assert!(
            store.messages("a", true).await.unwrap().is_empty(),
            "the summary is a session field, never a transcript message"
        );
        assert!(
            store.events_after("a", 0).await.unwrap().is_empty(),
            "a client reads the summary from the session list, so no event is written"
        );
    }

    #[tokio::test]
    async fn switch_persona_replaces_the_persona_fields_in_one_row() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("a")).await.unwrap();

        store
            .switch_persona(
                "a",
                "reviewer",
                "cheap",
                Permission::ReadOnly,
                "file_read, grep",
            )
            .await
            .unwrap();

        let stored = store.get_session("a").await.unwrap().unwrap();
        assert_eq!(stored.persona.as_deref(), Some("reviewer"));
        assert_eq!(stored.model, "cheap");
        assert_eq!(stored.permission, Permission::ReadOnly);
        assert_eq!(stored.allowed_tools, "file_read, grep");
        assert_eq!(
            stored.state,
            session("a").state,
            "a switch touches only the persona fields"
        );
    }

    #[tokio::test]
    async fn switch_persona_emits_a_persona_event_and_a_permission_event_on_change() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("a")).await.unwrap();

        store
            .switch_persona("a", "reviewer", "cheap", Permission::ReadOnly, "file_read")
            .await
            .unwrap();

        let events = store.events_after("a", 0).await.unwrap();
        assert_eq!(events.len(), 2);
        assert!(matches!(
            &events[0].1,
            Event::Persona { persona, .. } if persona == "reviewer"
        ));
        assert!(matches!(
            &events[1].1,
            Event::Permission { permission, .. } if *permission == Permission::ReadOnly
        ));
    }

    #[tokio::test]
    async fn switch_persona_with_the_same_permission_emits_no_permission_event() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("a")).await.unwrap();

        store
            .switch_persona("a", "architect", "claude", Permission::ReadWrite, "*")
            .await
            .unwrap();

        let stored = store.get_session("a").await.unwrap().unwrap();
        assert_eq!(stored.persona.as_deref(), Some("architect"));
        assert_eq!(stored.permission, Permission::ReadWrite);

        let events = store.events_after("a", 0).await.unwrap();
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0].1,
            Event::Persona { persona, .. } if persona == "architect"
        ));
    }

    #[tokio::test]
    async fn switch_persona_on_a_missing_session_is_session_not_found() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();

        let error = store
            .switch_persona("ghost", "reviewer", "cheap", Permission::ReadOnly, "*")
            .await
            .unwrap_err();
        assert!(matches!(error, StoreError::SessionNotFound { id } if id == "ghost"));
    }

    #[tokio::test]
    async fn append_message_inserts_message_and_event() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("a")).await.unwrap();

        let first = store
            .append_message(
                "a",
                Role::User,
                &Block::Text {
                    text: "hello".into(),
                },
            )
            .await
            .unwrap();
        let second = store
            .append_message(
                "a",
                Role::Assistant,
                &Block::ToolCall {
                    id: "call-1".into(),
                    name: "shell".into(),
                    args: json!({"command": "ls"}),
                    continues_completion: false,
                },
            )
            .await
            .unwrap();
        assert!(second > first);

        let events = store.events_after("a", 0).await.unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!((events[0].0, events[1].0), (1, 2));
        assert!(
            matches!(&events[0].1, Event::Message { message, .. } if message.role == Role::User)
        );
        assert!(
            matches!(&events[1].1, Event::Message { message, .. } if message.role == Role::Assistant)
        );

        let messages = store.messages("a", true).await.unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!((messages[0].0, messages[1].0), (first, second));
        assert_eq!(messages[0].1.role, Role::User);
        assert!(matches!(&messages[0].1.block, Block::Text { text } if text == "hello"));
        assert_eq!(messages[1].1.role, Role::Assistant);
    }

    #[tokio::test]
    async fn events_after_replays_only_newer_events() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("a")).await.unwrap();

        for text in ["one", "two", "three"] {
            store
                .append_message("a", Role::User, &Block::Text { text: text.into() })
                .await
                .unwrap();
        }

        let events = store.events_after("a", 1).await.unwrap();
        let seqs: Vec<i64> = events.iter().map(|(seq, _)| *seq).collect();
        assert_eq!(seqs, [2, 3]);
        assert!(store.events_after("a", 3).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn events_page_counts_messages_and_keeps_the_events_between_them() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("a")).await.unwrap();

        // seq 1..=6: message, state, message, state, message, state.
        for text in ["one", "two", "three"] {
            store
                .append_message("a", Role::User, &Block::Text { text: text.into() })
                .await
                .unwrap();
            store
                .set_state("a", SessionState::WaitingForInput)
                .await
                .unwrap();
        }

        let tail = store.events_page("a", None, 2).await.unwrap();
        let seqs: Vec<i64> = tail.events.iter().map(|(seq, _)| *seq).collect();
        assert_eq!(seqs, [3, 4, 5, 6], "the page starts at its oldest message");
        assert!(tail.more);

        let older = store.events_page("a", Some(3), 2).await.unwrap();
        let seqs: Vec<i64> = older.events.iter().map(|(seq, _)| *seq).collect();
        assert_eq!(
            seqs,
            [1, 2],
            "fewer messages than the page: from the first event"
        );
        assert!(!older.more);

        let whole = store.events_page("a", None, 10).await.unwrap();
        assert_eq!(whole.events.len(), 6);
        assert!(!whole.more);

        // A page of no messages is read as a page of one, so `more` always
        // comes with a page that moves back.
        let zero = store.events_page("a", None, 0).await.unwrap();
        let seqs: Vec<i64> = zero.events.iter().map(|(seq, _)| *seq).collect();
        assert_eq!(seqs, [5, 6]);
        assert!(zero.more);

        // A cut before a state event still starts at a message.
        let from_state = store.events_page("a", Some(4), 1).await.unwrap();
        let seqs: Vec<i64> = from_state.events.iter().map(|(seq, _)| *seq).collect();
        assert_eq!(seqs, [3]);
    }

    #[tokio::test]
    async fn events_page_of_a_session_with_no_messages_holds_its_other_events() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("a")).await.unwrap();
        assert!(
            store
                .events_page("a", None, 5)
                .await
                .unwrap()
                .events
                .is_empty()
        );

        store
            .set_state("a", SessionState::WaitingForInput)
            .await
            .unwrap();
        let page = store.events_page("a", None, 5).await.unwrap();
        assert_eq!(page.events.len(), 1);
        assert!(!page.more);
    }

    #[tokio::test]
    async fn a_tree_scope_reads_every_members_events_and_no_other_trees() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("root")).await.unwrap();
        store
            .create_session(&child_session("kid", "root"))
            .await
            .unwrap();
        store.create_session(&session("other")).await.unwrap();
        for (id, text) in [("root", "go"), ("other", "elsewhere"), ("kid", "done")] {
            store
                .append_message(id, Role::User, &Block::Text { text: text.into() })
                .await
                .unwrap();
        }

        let events = store
            .scoped_events_after(EventScope::Tree("root".into()), 0)
            .await
            .unwrap()
            .events;
        let read: Vec<(i64, &str)> = events
            .iter()
            .map(|event| (event.seq, event.session_id.as_str()))
            .collect();
        assert_eq!(read, [(1, "root"), (3, "kid")]);

        let after = store
            .scoped_events_after(EventScope::Tree("root".into()), 1)
            .await
            .unwrap()
            .events;
        assert_eq!(after.len(), 1, "the cursor is the global seq");
        assert_eq!(after[0].session_id, "kid");
    }

    #[tokio::test]
    async fn an_event_that_does_not_parse_is_skipped_and_the_rest_are_read() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("root")).await.unwrap();
        store
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO events (session_id, payload) VALUES ('root', '{\"kind\":\"nope\"}')",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        store
            .append_message("root", Role::User, &Block::Text { text: "go".into() })
            .await
            .unwrap();

        let scope = EventScope::Tree("root".into());
        let after = store.scoped_events_after(scope.clone(), 0).await.unwrap();
        let seqs: Vec<i64> = after.events.iter().map(|event| event.seq).collect();
        assert_eq!(seqs, [2]);
        let page = store.scoped_events_page(scope, None, 5).await.unwrap();
        let seqs: Vec<i64> = page.events.iter().map(|event| event.seq).collect();
        assert_eq!(seqs, [2]);
    }

    /// Writes a payload that is not an event.
    async fn write_bad_event(store: &Store, session_id: &str) {
        let session_id = session_id.to_string();
        store
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO events (session_id, payload) VALUES (?1, '{\"kind\":\"nope\"}')",
                    [session_id],
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }

    /// A writer the log subscriber shares with the test that reads it.
    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_bad_newest_event_moves_the_cursor_past_it_and_is_logged_once() {
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("root")).await.unwrap();
        store
            .append_message("root", Role::User, &Block::Text { text: "go".into() })
            .await
            .unwrap();
        write_bad_event(&store, "root").await;
        let scope = EventScope::Tree("root".into());

        let page = store
            .scoped_events_page(scope.clone(), None, 5)
            .await
            .unwrap();
        assert_eq!((page.events.len(), page.last_seq), (1, Some(2)));
        let read = store.scoped_events_after(scope.clone(), 1).await.unwrap();
        assert_eq!((read.events.len(), read.last_seq), (0, Some(2)));
        let read = store.scoped_events_after(scope.clone(), 2).await.unwrap();
        assert_eq!((read.events.len(), read.last_seq), (0, None));
        store
            .append_message(
                "root",
                Role::User,
                &Block::Text {
                    text: "more".into(),
                },
            )
            .await
            .unwrap();
        let read = store.scoped_events_after(scope, 2).await.unwrap();
        let seqs: Vec<i64> = read.events.iter().map(|event| event.seq).collect();
        assert_eq!((seqs, read.last_seq), (vec![3], Some(3)));

        let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        let warnings: Vec<&str> = log.lines().filter(|line| line.contains(" WARN ")).collect();
        assert_eq!(
            warnings.len(),
            2,
            "one for the page, one for the poll: {log}"
        );
        assert!(
            warnings[0].contains("seq=2") && warnings[0].contains("session_id=root"),
            "{log}"
        );
    }

    #[tokio::test]
    async fn a_tree_lists_its_own_sessions_only() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("root")).await.unwrap();
        store
            .create_session(&child_session("kid", "root"))
            .await
            .unwrap();
        store.create_session(&session("other")).await.unwrap();
        let ids: Vec<String> = store
            .tree_sessions("root")
            .await
            .unwrap()
            .into_iter()
            .map(|session| session.id)
            .collect();
        assert_eq!(ids, ["kid", "root"]);
    }

    #[tokio::test]
    async fn the_newest_message_event_is_read_with_its_seq() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("root")).await.unwrap();
        assert!(store.newest_message_event("root").await.unwrap().is_none());
        for text in ["one", "two"] {
            store
                .append_message("root", Role::User, &Block::Text { text: text.into() })
                .await
                .unwrap();
        }
        store
            .set_todos("root", &[json!({ "content": "a", "status": "todo" })])
            .await
            .unwrap();
        let newest = store.newest_message_event("root").await.unwrap().unwrap();
        assert_eq!(newest.seq, 2);
        assert!(matches!(
            newest.event,
            Event::Message { message: Message { block: Block::Text { text }, .. }, .. } if text == "two"
        ));
    }

    #[tokio::test]
    async fn an_overview_skips_an_activity_that_does_not_parse() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("root")).await.unwrap();
        store
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO events (session_id, payload) VALUES ('root', '{\"kind\":\"activity\",\"at_ms\":\"x\"}')",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        let overview = store.session_overview("root").await.unwrap();
        assert_eq!(overview.activity, None);
    }

    #[tokio::test]
    async fn a_tree_page_counts_every_members_messages() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("root")).await.unwrap();
        store
            .create_session(&child_session("kid", "root"))
            .await
            .unwrap();
        for id in ["root", "kid", "root", "kid"] {
            store
                .append_message(id, Role::User, &Block::Text { text: id.into() })
                .await
                .unwrap();
        }

        let page = store
            .scoped_events_page(EventScope::Tree("root".into()), None, 3)
            .await
            .unwrap();
        let read: Vec<(i64, &str)> = page
            .events
            .iter()
            .map(|event| (event.seq, event.session_id.as_str()))
            .collect();
        assert_eq!(read, [(2, "kid"), (3, "root"), (4, "kid")]);
        assert!(page.more, "the root's first message is older than the page");
    }

    #[tokio::test]
    async fn a_task_list_is_kept_on_the_row_and_announced_on_the_stream() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("s1")).await.unwrap();
        assert!(store.todos("s1").await.unwrap().is_empty());

        let items =
            [json!({ "id": "1", "content": "write it", "status": "todo", "kind": "build" })];
        store.set_todos("s1", &items).await.unwrap();

        assert_eq!(store.todos("s1").await.unwrap(), items);
        let events = store.events_after("s1", 0).await.unwrap();
        assert!(matches!(
            &events[0].1,
            Event::Todos { at_ms: Some(_), items: written } if written.as_slice() == items
        ));
    }

    #[tokio::test]
    async fn an_overviews_active_time_skips_a_dropped_wake() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("s1")).await.unwrap();
        for (at_ms, phase) in [
            (1_000, ActivityPhase::WakeStarted),
            (
                2_000,
                ActivityPhase::WakeDropped {
                    reason: "blocked".into(),
                },
            ),
        ] {
            store
                .append_event("s1", &Event::Activity { at_ms, phase })
                .await
                .unwrap();
        }
        let overview = store.session_overview("s1").await.unwrap();
        assert_eq!(overview.active_at_ms, Some(1_000));
        assert_eq!(
            overview.activity.map(|activity| activity.at_ms),
            Some(2_000)
        );
    }

    #[tokio::test]
    async fn an_overview_says_what_a_session_is_doing() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("s1")).await.unwrap();
        assert_eq!(
            store.session_overview("s1").await.unwrap(),
            SessionOverview::default(),
            "a new session has done nothing"
        );

        for cost in [0.25, 0.5] {
            store
                .append_model_call(
                    "s1",
                    "m",
                    "p",
                    "completion",
                    Some(1),
                    None,
                    Some(1),
                    Some(cost),
                )
                .await
                .unwrap();
        }
        let started = ActivityPhase::ToolStarted {
            name: "edit".into(),
            target: Some("src/winsw.ts".into()),
        };
        store
            .append_event(
                "s1",
                &Event::Activity {
                    at_ms: 42,
                    phase: started.clone(),
                },
            )
            .await
            .unwrap();
        store
            .set_todos(
                "s1",
                &[
                    json!({ "id": "1", "content": "a", "status": "done" }),
                    json!({ "id": "2", "content": "b", "status": "in_progress" }),
                    json!({ "id": "3", "content": "c", "status": "todo" }),
                ],
            )
            .await
            .unwrap();
        store
            .append_message(
                "s1",
                Role::Assistant,
                &Block::Ask(Ask {
                    child_id: None,
                    answer: None,
                    origin: None,
                    ..Ask::new(vec![Question::plain("which?", vec![])])
                }),
            )
            .await
            .unwrap();

        let overview = store.session_overview("s1").await.unwrap();
        assert_eq!(overview.cost, 0.75);
        assert_eq!(
            overview.activity,
            Some(ActivityAt {
                at_ms: 42,
                phase: started
            })
        );
        assert!(
            overview.asking,
            "the newest message is an unanswered question"
        );
        assert_eq!(
            overview.tasks,
            TaskCounts {
                total: 3,
                done: 1,
                in_progress: 1
            }
        );
    }

    #[tokio::test]
    async fn events_page_keeps_to_its_own_session() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("a")).await.unwrap();
        store.create_session(&session("b")).await.unwrap();
        store
            .append_message("b", Role::User, &Block::Text { text: "b".into() })
            .await
            .unwrap();
        store
            .append_message("a", Role::User, &Block::Text { text: "a".into() })
            .await
            .unwrap();

        let page = store.events_page("a", None, 5).await.unwrap();
        let seqs: Vec<i64> = page.events.iter().map(|(seq, _)| *seq).collect();
        assert_eq!(seqs, [2]);
        assert!(
            !page.more,
            "another session's older events are not this one's"
        );
    }

    #[tokio::test]
    async fn appended_events_replay_with_a_stamp_near_now() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("a")).await.unwrap();

        let before = bosun_common::time::unix_ms(SystemTime::now());
        store
            .set_state("a", SessionState::WaitingForInput)
            .await
            .unwrap();
        store
            .append_message(
                "a",
                Role::User,
                &Block::Text {
                    text: "hello".into(),
                },
            )
            .await
            .unwrap();
        store
            .append_model_call(
                "a",
                "claude",
                "anthropic",
                "completion",
                Some(100),
                None,
                Some(50),
                None,
            )
            .await
            .unwrap();
        let after = bosun_common::time::unix_ms(SystemTime::now());

        let events = store.events_after("a", 0).await.unwrap();
        assert_eq!(events.len(), 3);
        for (_, event) in &events {
            let at_ms = event
                .at_ms()
                .expect("the store stamps the events it appends");
            assert!(
                (before..=after).contains(&at_ms),
                "{event:?} carries {at_ms}, which is outside the append window {before}..={after}"
            );
        }
    }

    #[tokio::test]
    async fn a_row_stored_without_a_stamp_replays_unstamped() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        let store = Store::open(&path).unwrap();
        store.create_session(&session("a")).await.unwrap();

        // A payload the store wrote before it stamped events: the current
        // build must still replay it, with no time to show.
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "INSERT INTO events (session_id, payload) VALUES (?1, ?2)",
            params!["a", r#"{"kind":"state","state":"running"}"#],
        )
        .unwrap();
        drop(conn);

        let events = store.events_after("a", 0).await.unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].1.at_ms(), None);
    }

    #[tokio::test]
    async fn one_write_stamps_its_events_close_together() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("a")).await.unwrap();

        let before = bosun_common::time::unix_ms(SystemTime::now());
        store
            .switch_persona("a", "reviewer", "cheap", Permission::ReadOnly, "file_read")
            .await
            .unwrap();
        let after = bosun_common::time::unix_ms(SystemTime::now());

        // One write appends the persona event and the permission event in one
        // transaction, stamping each as it is appended, so the two stamps sit
        // in the write's own window, in the order they were appended.
        let events = store.events_after("a", 0).await.unwrap();
        assert_eq!(events.len(), 2);
        let persona = events[0].1.at_ms().unwrap();
        let permission = events[1].1.at_ms().unwrap();
        for stamp in [persona, permission] {
            assert!(
                (before..=after).contains(&stamp),
                "one write stamped an event {stamp}, which is outside {before}..={after}"
            );
        }
        assert!(
            persona <= permission,
            "one write stamped its events {persona} and {permission} out of order"
        );
    }

    #[tokio::test]
    async fn fork_session_copies_the_thread_and_leaves_the_original_alone() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("original")).await.unwrap();

        // A thread with a tool call and its result, then a fork point, then rows
        // the fork must not carry.
        store
            .append_message(
                "original",
                Role::User,
                &Block::Text {
                    text: "first".into(),
                },
            )
            .await
            .unwrap();
        store
            .append_message(
                "original",
                Role::Assistant,
                &Block::Text {
                    text: "second".into(),
                },
            )
            .await
            .unwrap();
        store
            .append_message(
                "original",
                Role::Assistant,
                &Block::ToolCall {
                    id: "call-1".into(),
                    name: "shell".into(),
                    args: json!({ "command": "make" }),
                    continues_completion: false,
                },
            )
            .await
            .unwrap();
        store
            .append_message(
                "original",
                Role::User,
                &Block::ToolResult {
                    id: "call-1".into(),
                    name: "shell".into(),
                    is_error: false,
                    content: json!("built"),
                },
            )
            .await
            .unwrap();
        store
            .append_tool_call("original", "call-1", "shell", &json!({ "command": "make" }))
            .await
            .unwrap();
        store
            .complete_tool_call("original", "call-1", &json!("built"), false)
            .await
            .unwrap();
        // The source waits for input, which is when a fork is allowed.
        store
            .set_state("original", SessionState::WaitingForInput)
            .await
            .unwrap();
        let source = store.fork_source("original").await.unwrap().unwrap();
        assert_eq!(
            source.window.len(),
            4,
            "the source read carries the window the state check saw"
        );
        // A turn the original takes after the source read is not the fork's: the
        // copy is the rows that read named.
        store
            .append_message(
                "original",
                Role::User,
                &Block::Text {
                    text: "a newer turn".into(),
                },
            )
            .await
            .unwrap();
        let original_events = store.events_after("original", 0).await.unwrap().len();
        let mut fork = session("fork");
        fork.repo_url = Some("https://example.com/repo".into());
        let copied = store
            .fork_session(&fork, "original", &source.window)
            .await
            .unwrap();

        assert_eq!(copied, 4, "the fork copies the thread up to the fork point");
        let label = |(_, message): (i64, Message)| serde_json::to_string(&message.block).unwrap();
        let original_thread: Vec<String> = store
            .messages("original", true)
            .await
            .unwrap()
            .into_iter()
            .map(label)
            .collect();
        assert_eq!(
            original_thread.len(),
            5,
            "the original ran on after the read"
        );
        let fork_thread: Vec<String> = store
            .messages("fork", true)
            .await
            .unwrap()
            .into_iter()
            .map(label)
            .collect();
        assert_eq!(
            fork_thread,
            original_thread[..4].to_vec(),
            "the fork's thread is the original's prefix"
        );
        assert_eq!(
            store.tool_calls("fork").await.unwrap().len(),
            1,
            "and the call rows it names came with it"
        );
        let forked = store.get_session("fork").await.unwrap().unwrap();
        assert_eq!(
            forked.repo_url.as_deref(),
            Some("https://example.com/repo"),
            "the fork's own row is written in the same transaction"
        );
        assert_eq!(forked.parent_id, None, "and it is a root of its own");

        // The original is untouched: its rows, its events, and no note of the
        // fork anywhere in it.
        assert_eq!(store.messages("original", true).await.unwrap().len(), 5);
        assert_eq!(
            store.events_after("original", 0).await.unwrap().len(),
            original_events,
            "the original's stream gains nothing"
        );
        assert_eq!(
            store.events_after("fork", 0).await.unwrap().len(),
            4,
            "and the fork's own stream carries the thread it started from"
        );
    }

    #[tokio::test]
    async fn fork_session_copies_the_active_thread_of_a_compacted_source() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("original")).await.unwrap();
        let old = store
            .append_message(
                "original",
                Role::User,
                &Block::Text {
                    text: "before the compaction".into(),
                },
            )
            .await
            .unwrap();
        // A compaction retired that row and closed the window with its summary.
        store.mark_archived("original", old).await.unwrap();
        store
            .append_message(
                "original",
                Role::Assistant,
                &Block::Summary {
                    text: "the thread so far".into(),
                },
            )
            .await
            .unwrap();
        store
            .append_message(
                "original",
                Role::User,
                &Block::Text {
                    text: "after the compaction".into(),
                },
            )
            .await
            .unwrap();

        store
            .set_state("original", SessionState::WaitingForInput)
            .await
            .unwrap();
        let source = store.fork_source("original").await.unwrap().unwrap();
        let fork = session("fork");
        let copied = store
            .fork_session(&fork, "original", &source.window)
            .await
            .unwrap();

        assert_eq!(copied, 2, "the retired row is not copied");
        let fork_thread: Vec<String> = store
            .messages("fork", true)
            .await
            .unwrap()
            .into_iter()
            .map(|(_, message)| match &message.block {
                Block::Summary { text } => text.clone(),
                Block::Text { text } => text.clone(),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(
            fork_thread,
            ["the thread so far", "after the compaction"],
            "the fork's window is the original's: the summary and what followed it"
        );
    }

    #[tokio::test]
    async fn fork_session_refuses_a_source_that_is_no_longer_forkable() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("original")).await.unwrap();
        store
            .append_message(
                "original",
                Role::User,
                &Block::Text {
                    text: "the task".into(),
                },
            )
            .await
            .unwrap();
        let source = store.fork_source("original").await.unwrap().unwrap();

        // The original took a turn between the read and the copy.
        store
            .set_state("original", SessionState::Running)
            .await
            .unwrap();
        let error = store
            .fork_session(&session("fork"), "original", &source.window)
            .await
            .expect_err("a source that moved on is refused");
        assert!(
            matches!(&error, StoreError::ForkSourceChanged { id, state } if id == "original" && state == "running"),
            "{error:?}"
        );
        assert!(
            store.get_session("fork").await.unwrap().is_none(),
            "and no fork row is written"
        );
    }

    #[tokio::test]
    async fn fork_session_refuses_a_source_that_vanished() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("original")).await.unwrap();
        store
            .append_message(
                "original",
                Role::User,
                &Block::Text {
                    text: "the task".into(),
                },
            )
            .await
            .unwrap();
        store
            .set_state("original", SessionState::WaitingForInput)
            .await
            .unwrap();
        let source = store.fork_source("original").await.unwrap().unwrap();

        // The session was removed while the fork's clone ran.
        store.remove_session("original").await.unwrap();
        let error = store
            .fork_session(&session("fork"), "original", &source.window)
            .await
            .expect_err("a source that is gone is refused");
        assert!(
            matches!(&error, StoreError::SessionNotFound { id } if id == "original"),
            "a vanished source is missing, not unforkable: {error:?}"
        );
        assert!(
            store.get_session("fork").await.unwrap().is_none(),
            "and no fork row is written"
        );
    }

    #[tokio::test]
    async fn fork_session_copies_a_held_row_that_was_archived_after_the_read() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("original")).await.unwrap();
        let first = store
            .append_message(
                "original",
                Role::User,
                &Block::Text {
                    text: "first".into(),
                },
            )
            .await
            .unwrap();
        store
            .append_message(
                "original",
                Role::Assistant,
                &Block::Text {
                    text: "second".into(),
                },
            )
            .await
            .unwrap();
        store
            .set_state("original", SessionState::WaitingForInput)
            .await
            .unwrap();
        let source = store.fork_source("original").await.unwrap().unwrap();

        // A compaction retires the first row after the read: the snapshot is
        // still what the fork copies, archived or not.
        store.mark_archived("original", first).await.unwrap();
        let copied = store
            .fork_session(&session("fork"), "original", &source.window)
            .await
            .unwrap();

        assert_eq!(copied, 2, "the held rows are copied");
        let fork_thread: Vec<String> = store
            .messages("fork", true)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|(_, message)| match &message.block {
                Block::Text { text } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            fork_thread,
            ["first", "second"],
            "including the row the original has since retired"
        );
    }

    #[tokio::test]
    async fn fork_session_copies_the_ask_an_answer_rewrote_after_the_read() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("original")).await.unwrap();
        store.create_session(&session("child-1")).await.unwrap();
        // A question the session raised, with no answer yet.
        let ask = store
            .append_message(
                "original",
                Role::Assistant,
                &Block::Ask(Ask {
                    child_id: None,
                    answer: None,
                    origin: None,
                    ..Ask::new(vec![Question::plain(
                        "which branch?",
                        vec!["main".into(), "pane".into()],
                    )])
                }),
            )
            .await
            .unwrap();
        store
            .set_pending_ask("original", "child-1", "original", "which branch?", ask)
            .await
            .unwrap();
        store
            .set_state("original", SessionState::WaitingForInput)
            .await
            .unwrap();
        let source = store.fork_source("original").await.unwrap().unwrap();

        // The answer lands while the fork's clone runs, and the store rewrites
        // the block in place: the fork must carry the block the read saw, not
        // the row as it stands at copy time.
        store.route_answer("original", "main", &[]).await.unwrap();

        let copied = store
            .fork_session(&session("fork"), "original", &source.window)
            .await
            .unwrap();
        assert_eq!(copied, 1);
        let answer_in = |session: &str| {
            let store = store.clone();
            let session = session.to_string();
            async move {
                store
                    .messages(&session, true)
                    .await
                    .unwrap()
                    .into_iter()
                    .find_map(|(_, message)| match message.block {
                        Block::Ask(Ask { answer, .. }) => Some(answer),
                        _ => None,
                    })
                    .expect("the session holds the question")
            }
        };
        assert_eq!(
            answer_in("fork").await,
            None,
            "the fork's question carries no answer: its copy is the read's snapshot"
        );
        assert_eq!(
            answer_in("original").await.as_deref(),
            Some("main"),
            "and the original carries the answer that landed after the read"
        );
    }

    #[tokio::test]
    async fn mark_archived_hides_archived_messages() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("a")).await.unwrap();

        let old = store
            .append_message("a", Role::User, &Block::Text { text: "old".into() })
            .await
            .unwrap();
        store
            .append_message("a", Role::Assistant, &Block::Text { text: "new".into() })
            .await
            .unwrap();

        store.mark_archived("a", old).await.unwrap();

        let active = store.messages("a", false).await.unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].0, old + 1);
        assert!(matches!(&active[0].1.block, Block::Text { text } if text == "new"));

        let all = store.messages("a", true).await.unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!((all[0].0, all[1].0), (old, old + 1));
    }

    #[tokio::test]
    async fn clear_context_cuts_the_window_and_keeps_rows_the_turn_never_read() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("a")).await.unwrap();

        let first = store
            .append_message("a", Role::User, &Block::Text { text: "old".into() })
            .await
            .unwrap();
        let second = store
            .append_message(
                "a",
                Role::Assistant,
                &Block::Text {
                    text: "older".into(),
                },
            )
            .await
            .unwrap();
        // A row another writer lands after the turn read its window.
        let unread = store
            .append_message(
                "a",
                Role::User,
                &Block::Text {
                    text: "wait".into(),
                },
            )
            .await
            .unwrap();

        let (marker, instructions) = store
            .clear_context("a", &[first, second], "a fresh start", "carry on")
            .await
            .unwrap();

        let active = store.messages("a", false).await.unwrap();
        assert_eq!(
            active.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            [unread, instructions],
            "the unread row and the fresh prompt are the window: nothing the boundary retired is"
        );
        assert!(
            matches!(&active[0].1.block, Block::Text { text } if text == "wait"),
            "a row the session has not read stays in the window"
        );
        assert!(
            instructions > marker,
            "the fresh prompt comes after the marker"
        );

        let all = store.messages("a", true).await.unwrap();
        assert!(
            all.iter().any(|(id, message)| *id == marker
                && matches!(&message.block, Block::ContextCleared { reason, instructions }
                    if reason == "a fresh start" && instructions == "carry on")),
            "the marker is stored with the reason and the prompt it continued from"
        );
        assert!(
            !active.iter().any(|(id, _)| [first, second].contains(id)),
            "the rows the turn itself wrote are retired with the history, the marker above them"
        );
    }

    #[tokio::test]
    async fn clear_context_never_resurrects_rows_archived_before_it() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("a")).await.unwrap();

        let retired = store
            .append_message("a", Role::User, &Block::Text { text: "old".into() })
            .await
            .unwrap();
        let read = store
            .append_message(
                "a",
                Role::User,
                &Block::Text {
                    text: "read".into(),
                },
            )
            .await
            .unwrap();
        // A compaction retired the first row before the clear ran.
        store.mark_archived("a", retired).await.unwrap();

        let (_, instructions) = store
            .clear_context("a", &[read], "a fresh start", "carry on")
            .await
            .unwrap();

        let active = store.messages("a", false).await.unwrap();
        assert_eq!(
            active.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            [instructions],
            "only the fresh prompt is left: the retired row stays retired"
        );
    }

    #[tokio::test]
    async fn clear_context_by_reader_retires_the_window_and_writes_no_prompt() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("a")).await.unwrap();

        let first = store
            .append_message("a", Role::User, &Block::Text { text: "old".into() })
            .await
            .unwrap();
        let second = store
            .append_message(
                "a",
                Role::Assistant,
                &Block::Text {
                    text: "older".into(),
                },
            )
            .await
            .unwrap();

        let marker = store
            .clear_context_by_reader("a", "the reader started fresh")
            .await
            .unwrap();

        assert!(
            store.messages("a", false).await.unwrap().is_empty(),
            "the reader's clear retires every active row and starts from nothing"
        );
        let all = store.messages("a", true).await.unwrap();
        assert_eq!(
            all.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            [first, second, marker],
            "the marker is the newest row: no instructions row follows it"
        );
        assert!(
            matches!(&all[2].1.block, Block::ContextCleared { reason, instructions }
                if reason == "the reader started fresh" && instructions.is_empty()),
            "the marker carries the reason and no instructions"
        );
    }

    #[tokio::test]
    async fn clear_context_by_reader_appends_the_marker_as_the_newest_event() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("a")).await.unwrap();
        store
            .append_message("a", Role::User, &Block::Text { text: "old".into() })
            .await
            .unwrap();

        store
            .clear_context_by_reader("a", "the reader started fresh")
            .await
            .unwrap();

        let events = store.events_after("a", 0).await.unwrap();
        assert_eq!(events.len(), 2, "the message and the marker's own event");
        assert!(
            matches!(&events[1].1, Event::Message { message, .. }
                if matches!(&message.block, Block::ContextCleared { reason, .. }
                    if reason == "the reader started fresh")),
            "the divider both clients draw arrives as the marker's message event"
        );
    }

    #[tokio::test]
    async fn a_row_appended_after_the_readers_clear_stays_active() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("a")).await.unwrap();
        store
            .append_message("a", Role::User, &Block::Text { text: "old".into() })
            .await
            .unwrap();
        let marker = store
            .clear_context_by_reader("a", "the reader started fresh")
            .await
            .unwrap();

        let next = store
            .append_message(
                "a",
                Role::User,
                &Block::Text {
                    text: "carry on".into(),
                },
            )
            .await
            .unwrap();

        let active = store.messages("a", false).await.unwrap();
        assert_eq!(
            active.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            [next],
            "the row the reader sent after the clear is above the boundary"
        );
        assert!(next > marker, "it was written after the marker");
    }

    #[tokio::test]
    async fn clearing_an_empty_thread_writes_only_the_marker() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("a")).await.unwrap();

        let marker = store
            .clear_context_by_reader("a", "the reader started fresh")
            .await
            .unwrap();

        let all = store.messages("a", true).await.unwrap();
        assert_eq!(
            all.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            [marker],
            "there was nothing to retire, so the marker is the whole thread"
        );
        assert!(
            matches!(&all[0].1.block, Block::ContextCleared { reason, instructions }
                if reason == "the reader started fresh" && instructions.is_empty()),
            "and it records the same reason and no instructions"
        );
    }

    #[tokio::test]
    async fn tool_calls_append_and_complete_round_trip() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        let store = Store::open(&path).unwrap();
        store.create_session(&session("a")).await.unwrap();

        let id = store
            .append_tool_call("a", "call-1", "shell", &json!({"command": "ls"}))
            .await
            .unwrap();
        store
            .complete_tool_call("a", "call-1", &json!({"exit": 0}), false)
            .await
            .unwrap();

        let calls = store.tool_calls("a").await.unwrap();
        assert_eq!(calls.len(), 1);
        let call = &calls[0];
        assert_eq!(call.id, id);
        assert_eq!(call.session_id, "a");
        assert_eq!(call.call_id, "call-1");
        assert_eq!(call.name, "shell");
        assert_eq!(call.args, json!({"command": "ls"}));
        assert_eq!(call.result, Some(json!({"exit": 0})));
        assert!(!call.is_error);

        // Tool calls stay row-only: no transcript events are written.
        assert!(store.events_after("a", 0).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn model_calls_append_and_list_round_trip() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("a")).await.unwrap();

        let before = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let id = store
            .append_model_call(
                "a",
                "claude",
                "anthropic",
                "completion",
                Some(100),
                Some(80),
                Some(50),
                Some(0.001),
            )
            .await
            .unwrap();

        let calls = store.model_calls("a").await.unwrap();
        assert_eq!(calls.len(), 1);
        let call = &calls[0];
        assert_eq!(call.id, id);
        assert_eq!(call.session_id, "a");
        assert_eq!(call.model, "claude");
        assert_eq!(call.provider, "anthropic");
        assert_eq!(call.kind, "completion");
        assert_eq!(call.input_tokens, Some(100));
        assert_eq!(call.cached_input_tokens, Some(80));
        assert_eq!(call.output_tokens, Some(50));
        assert_eq!(call.cost, Some(0.001));
        assert!(call.started_at_secs >= before);

        let events = store.events_after("a", 0).await.unwrap();
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0].1,
            Event::ModelCall {
                model,
                provider,
                kind,
                input_tokens,
                cached_input_tokens,
                output_tokens,
                cost,
                ..
            } if model == "claude"
                && provider == "anthropic"
                && kind == "completion"
                && *input_tokens == Some(100)
                && *cached_input_tokens == Some(80)
                && *output_tokens == Some(50)
                && *cost == Some(0.001)
        ));
    }

    #[tokio::test]
    async fn remove_session_deletes_session_and_dependent_rows() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        let store = Store::open(&path).unwrap();
        store.create_session(&session("a")).await.unwrap();
        store.create_session(&session("b")).await.unwrap();

        store
            .append_message(
                "a",
                Role::User,
                &Block::Text {
                    text: "hello".into(),
                },
            )
            .await
            .unwrap();
        store.set_state("a", SessionState::Running).await.unwrap();
        store
            .append_tool_call("a", "call-1", "shell", &json!({"command": "ls"}))
            .await
            .unwrap();
        store
            .append_model_call(
                "a",
                "claude",
                "anthropic",
                "completion",
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        store.remove_session("a").await.unwrap();

        assert!(store.get_session("a").await.unwrap().is_none());
        assert!(store.messages("a", true).await.unwrap().is_empty());
        assert!(store.events_after("a", 0).await.unwrap().is_empty());
        assert!(store.model_calls("a").await.unwrap().is_empty());
        assert!(store.get_session("b").await.unwrap().is_some());

        let conn = rusqlite::Connection::open(&path).unwrap();
        let tool_calls: i64 = conn
            .query_row("SELECT COUNT(*) FROM tool_calls", [], |row| row.get(0))
            .unwrap();
        assert_eq!(tool_calls, 0);
    }

    #[tokio::test]
    async fn data_survives_reopen() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sessions.db");

        {
            let store = Store::open(&path).unwrap();
            store.create_session(&session("a")).await.unwrap();
            store
                .append_message(
                    "a",
                    Role::User,
                    &Block::Text {
                        text: "hello".into(),
                    },
                )
                .await
                .unwrap();
            store
                .append_model_call(
                    "a",
                    "claude",
                    "anthropic",
                    "completion",
                    Some(1),
                    None,
                    Some(2),
                    None,
                )
                .await
                .unwrap();
        }

        let store = Store::open(&path).unwrap();
        assert_session_eq(
            &store.get_session("a").await.unwrap().unwrap(),
            &session("a"),
        );
        assert_eq!(store.messages("a", true).await.unwrap().len(), 1);
        assert_eq!(store.events_after("a", 0).await.unwrap().len(), 2);
        assert_eq!(store.model_calls("a").await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn writes_to_missing_session_return_session_not_found() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();

        let err = store
            .append_message("missing", Role::User, &Block::Text { text: "hi".into() })
            .await
            .unwrap_err();
        assert!(
            matches!(&err, StoreError::SessionNotFound { id } if id == "missing"),
            "unexpected error: {err}"
        );

        let err = store
            .set_state("missing", SessionState::Running)
            .await
            .unwrap_err();
        assert!(matches!(err, StoreError::SessionNotFound { ref id } if id == "missing"));

        let err = store
            .set_permission("missing", Permission::ReadOnly)
            .await
            .unwrap_err();
        assert!(matches!(err, StoreError::SessionNotFound { ref id } if id == "missing"));

        let err = store
            .append_event(
                "missing",
                &Event::State {
                    at_ms: None,
                    state: SessionState::Running,
                    interrupt_cause: None,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, StoreError::SessionNotFound { ref id } if id == "missing"));

        let err = store
            .append_tool_call("missing", "call-1", "shell", &json!({"command": "ls"}))
            .await
            .unwrap_err();
        assert!(matches!(err, StoreError::SessionNotFound { ref id } if id == "missing"));

        let err = store
            .complete_tool_call("missing", "call-1", &json!({"exit": 0}), false)
            .await
            .unwrap_err();
        assert!(matches!(err, StoreError::SessionNotFound { ref id } if id == "missing"));

        let err = store
            .append_model_call(
                "missing",
                "claude",
                "anthropic",
                "completion",
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, StoreError::SessionNotFound { ref id } if id == "missing"));

        let err = store.mark_archived("missing", 1).await.unwrap_err();
        assert!(matches!(err, StoreError::SessionNotFound { ref id } if id == "missing"));

        // A failed write must not leave any rows behind.
        assert!(store.messages("missing", true).await.unwrap().is_empty());
        assert!(store.events_after("missing", 0).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_child_session_round_trips_with_its_tree_fields() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();

        store.create_session(&session("root-1")).await.unwrap();
        store
            .create_session(&child_session("child-1", "root-1"))
            .await
            .unwrap();

        let root = store.get_session("root-1").await.unwrap().unwrap();
        assert_eq!(root.parent_id, None);
        assert_eq!(root.owner_id, "root-1", "a root session owns itself");

        let child = store.get_session("child-1").await.unwrap().unwrap();
        assert_eq!(child.parent_id.as_deref(), Some("root-1"));
        assert_eq!(child.owner_id, "root-1");
        assert_eq!(
            child.node, root.node,
            "a child is born on its parent's node"
        );
        assert_eq!(
            child.dir, root.dir,
            "a child is born on its parent's directory"
        );
        assert_eq!(child.state, SessionState::Creating);

        let listed = store.list_sessions().await.unwrap();
        let fields: Vec<(&str, Option<&str>, &str)> = listed
            .iter()
            .map(|s| (s.id.as_str(), s.parent_id.as_deref(), s.owner_id.as_str()))
            .collect();
        assert_eq!(
            fields,
            [
                ("child-1", Some("root-1"), "root-1"),
                ("root-1", None, "root-1")
            ]
        );
    }

    #[tokio::test]
    async fn mark_interrupted_records_the_cause_and_emits_one_state_event() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("a")).await.unwrap();

        store
            .mark_interrupted("a", InterruptCause::User)
            .await
            .unwrap();

        let stored = store.get_session("a").await.unwrap().unwrap();
        assert_eq!(stored.state, SessionState::Interrupted);
        assert_eq!(stored.interrupt_cause, Some(InterruptCause::User));

        let events = store.events_after("a", 0).await.unwrap();
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0].1,
            Event::State {
                state: SessionState::Interrupted,
                interrupt_cause: Some(InterruptCause::User),
                ..
            }
        ));
        assert!(
            events[0].1.at_ms().is_some(),
            "the interrupt's state event is unstamped"
        );

        // A later interruption replaces the cause; leaving the state keeps it.
        store
            .mark_interrupted("a", InterruptCause::Crash)
            .await
            .unwrap();
        let stored = store.get_session("a").await.unwrap().unwrap();
        assert_eq!(stored.interrupt_cause, Some(InterruptCause::Crash));

        store
            .set_state("a", SessionState::WaitingForInput)
            .await
            .unwrap();
        let stored = store.get_session("a").await.unwrap().unwrap();
        assert_eq!(stored.state, SessionState::WaitingForInput);
        assert_eq!(
            stored.interrupt_cause,
            Some(InterruptCause::Crash),
            "the recorded cause survives until the next interruption"
        );
    }

    #[tokio::test]
    async fn mark_interrupted_on_a_missing_session_is_session_not_found() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();

        let error = store
            .mark_interrupted("ghost", InterruptCause::User)
            .await
            .unwrap_err();
        assert!(matches!(error, StoreError::SessionNotFound { id } if id == "ghost"));
    }

    #[tokio::test]
    async fn a_database_without_the_allowed_tools_column_is_migrated() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE sessions (
                   id TEXT PRIMARY KEY,
                   node TEXT NOT NULL,
                   repo_url TEXT,
                   git_ref TEXT,
                   dir TEXT NOT NULL,
                   model TEXT NOT NULL,
                   permission TEXT NOT NULL,
                   state TEXT NOT NULL,
                   created_at_secs INTEGER NOT NULL,
                   prompt TEXT
                 );
                 INSERT INTO sessions (id, node, dir, model, permission, state, created_at_secs, prompt)
                 VALUES ('old', 'node-1', '/work', 'claude', '\"read_write\"', '\"waiting_for_input\"', 1700000000, NULL);",
            )
            .unwrap();
        }

        let store = Store::open(&path).unwrap();
        let session = store.get_session("old").await.unwrap().unwrap();
        assert_eq!(
            session.allowed_tools, "*",
            "a pre-persona row means every tool is allowed"
        );
        assert_eq!(
            session.persona, None,
            "a pre-persona row has no persona, so the session runs on the harness contract alone"
        );
    }

    #[tokio::test]
    async fn a_database_without_the_mcp_servers_column_is_migrated() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            // The pre-S6 shape: allowed_tools, persona and the session tree
            // exist, but the MCP selection column does not yet.
            conn.execute_batch(
                "CREATE TABLE sessions (
                   id TEXT PRIMARY KEY,
                   node TEXT NOT NULL,
                   repo_url TEXT,
                   git_ref TEXT,
                   dir TEXT NOT NULL,
                   model TEXT NOT NULL,
                   persona TEXT,
                   permission TEXT NOT NULL,
                   allowed_tools TEXT NOT NULL DEFAULT '*',
                   state TEXT NOT NULL,
                   created_at_secs INTEGER NOT NULL,
                   prompt TEXT,
                   parent_id TEXT,
                   owner_id TEXT,
                   interrupt_cause TEXT
                 );
                 INSERT INTO sessions (id, node, dir, model, permission, state, created_at_secs, owner_id)
                 VALUES ('old', 'node-1', '/work', 'claude', '\"read_write\"', '\"waiting_for_input\"', 1700000000, 'old');",
            )
            .unwrap();
        }

        let store = Store::open(&path).unwrap();
        let session = store.get_session("old").await.unwrap().unwrap();
        assert_eq!(
            session.mcp_servers, "",
            "a pre-S6 row selects no MCP servers"
        );
    }

    #[tokio::test]
    async fn a_model_call_recorded_before_cache_counts_is_migrated() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE model_calls (
                   id INTEGER PRIMARY KEY AUTOINCREMENT,
                   session_id TEXT NOT NULL,
                   model TEXT NOT NULL,
                   provider TEXT NOT NULL,
                   kind TEXT NOT NULL,
                   input_tokens INTEGER,
                   output_tokens INTEGER,
                   cost REAL,
                   started_at_secs INTEGER NOT NULL
                 );
                 INSERT INTO model_calls (session_id, model, provider, kind, input_tokens, output_tokens, cost, started_at_secs)
                 VALUES ('a', 'claude', 'anthropic', 'completion', 100, 50, 0.0, 1700000000);",
            )
            .unwrap();
        }

        let store = Store::open(&path).unwrap();
        store.create_session(&session("a")).await.unwrap();
        store
            .append_model_call(
                "a",
                "claude",
                "anthropic",
                "completion",
                Some(200),
                Some(150),
                Some(10),
                None,
            )
            .await
            .unwrap();
        let calls = store.model_calls("a").await.unwrap();
        assert_eq!(
            calls[0].cached_input_tokens, None,
            "a call recorded before the column has no cache count"
        );
        assert_eq!(
            calls[1].cached_input_tokens,
            Some(150),
            "the migrated column takes a write"
        );
    }

    #[tokio::test]
    async fn a_decision_recorded_before_its_chat_columns_is_migrated() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE decisions (
                   id INTEGER PRIMARY KEY AUTOINCREMENT,
                   root_id TEXT NOT NULL,
                   session_id TEXT NOT NULL,
                   title TEXT NOT NULL,
                   why TEXT NOT NULL,
                   options_considered TEXT NOT NULL,
                   files TEXT NOT NULL,
                   made TEXT NOT NULL,
                   state TEXT NOT NULL,
                   created_at_ms INTEGER NOT NULL
                 );
                 INSERT INTO decisions (root_id, session_id, title, why, options_considered, files, made, state, created_at_ms)
                 VALUES ('root-1', 'root-1', 'old', 'w', '[]', '[]', 'alone', 'open', 1);",
            )
            .unwrap();
        }

        let store = Store::open(&path).unwrap();
        store.create_session(&session("root-1")).await.unwrap();
        let old = store.get_decision(1).await.unwrap().unwrap();
        assert_eq!(old.chat_session_id, None);
        let source = store.decision_chat_source(1).await.unwrap().unwrap();
        assert!(source.window.is_empty(), "an old decision has no cut");
        let opened = store
            .open_decision_chat(1, &chat_session("chat-1"), &[], "why?")
            .await
            .unwrap();
        assert!(
            matches!(&opened, DecisionChatOpen::Opened(d) if d.chat_session_id.as_deref() == Some("chat-1")),
            "the migrated columns take a write: {opened:?}"
        );
    }

    #[tokio::test]
    async fn a_database_without_the_summary_column_is_migrated() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            // The pre-summary shape: every other session column exists, the
            // summary does not yet.
            conn.execute_batch(
                "CREATE TABLE sessions (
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
                   interrupt_cause TEXT
                 );
                 INSERT INTO sessions (id, node, dir, model, permission, state, created_at_secs, owner_id)
                 VALUES ('old', 'node-1', '/work', 'claude', '\"read_write\"', '\"waiting_for_input\"', 1700000000, 'old');",
            )
            .unwrap();
        }

        let store = Store::open(&path).unwrap();
        let session = store.get_session("old").await.unwrap().unwrap();
        assert_eq!(
            session.summary, None,
            "a row written before summaries has none"
        );
        store.set_summary("old", "review the change").await.unwrap();
        assert_eq!(
            store.get_session("old").await.unwrap().unwrap().summary,
            Some("review the change".to_string()),
            "the migrated column takes a write"
        );
    }

    #[tokio::test]
    async fn a_database_without_the_persona_column_is_migrated() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            // The mid-S1 shape: the allowed_tools column exists, persona does
            // not yet.
            conn.execute_batch(
                "CREATE TABLE sessions (
                   id TEXT PRIMARY KEY,
                   node TEXT NOT NULL,
                   repo_url TEXT,
                   git_ref TEXT,
                   dir TEXT NOT NULL,
                   model TEXT NOT NULL,
                   permission TEXT NOT NULL,
                   allowed_tools TEXT NOT NULL DEFAULT '*',
                   state TEXT NOT NULL,
                   created_at_secs INTEGER NOT NULL,
                   prompt TEXT
                 );
                 INSERT INTO sessions (id, node, dir, model, permission, state, created_at_secs, prompt)
                 VALUES ('old', 'node-1', '/work', 'claude', '\"read_write\"', '\"waiting_for_input\"', 1700000000, NULL);",
            )
            .unwrap();
        }

        let store = Store::open(&path).unwrap();
        let session = store.get_session("old").await.unwrap().unwrap();
        assert_eq!(session.allowed_tools, "*");
        assert_eq!(session.persona, None);
    }

    #[tokio::test]
    async fn a_database_without_the_tree_columns_is_migrated() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            // The post-S1 shape: allowed_tools and persona exist, the session
            // tree columns do not yet.
            conn.execute_batch(
                "CREATE TABLE sessions (
                   id TEXT PRIMARY KEY,
                   node TEXT NOT NULL,
                   repo_url TEXT,
                   git_ref TEXT,
                   dir TEXT NOT NULL,
                   model TEXT NOT NULL,
                   persona TEXT,
                   permission TEXT NOT NULL,
                   allowed_tools TEXT NOT NULL DEFAULT '*',
                   state TEXT NOT NULL,
                   created_at_secs INTEGER NOT NULL,
                   prompt TEXT
                 );
                 INSERT INTO sessions (id, node, dir, model, persona, permission, state, created_at_secs, prompt)
                 VALUES ('old', 'node-1', '/work', 'claude', 'coder', '\"read_write\"', '\"waiting_for_input\"', 1700000000, NULL);",
            )
            .unwrap();
        }

        let store = Store::open(&path).unwrap();
        let session = store.get_session("old").await.unwrap().unwrap();
        assert_eq!(session.persona.as_deref(), Some("coder"));
        assert_eq!(
            session.owner_id, "old",
            "a pre-tree row is a root and is backfilled as its own owner"
        );
        assert_eq!(session.parent_id, None);
        assert_eq!(session.interrupt_cause, None);
    }

    #[tokio::test]
    async fn a_pending_ask_without_the_origin_leaf_column_is_migrated() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            // The pre-split shape: pending_asks exists without origin_leaf,
            // and its child_id holds the origin leaf the answer routes to.
            conn.execute_batch(
                "CREATE TABLE sessions (
                   id TEXT PRIMARY KEY,
                   node TEXT NOT NULL,
                   repo_url TEXT,
                   git_ref TEXT,
                   dir TEXT NOT NULL,
                   model TEXT NOT NULL,
                   persona TEXT,
                   permission TEXT NOT NULL,
                   allowed_tools TEXT NOT NULL DEFAULT '*',
                   state TEXT NOT NULL,
                   created_at_secs INTEGER NOT NULL,
                   prompt TEXT,
                   parent_id TEXT,
                   owner_id TEXT,
                   interrupt_cause TEXT
                 );
                 INSERT INTO sessions (id, node, dir, model, permission, state, created_at_secs, owner_id)
                 VALUES ('root-1', 'node-1', '/work', 'claude', '\"read_write\"', '\"waiting_for_input\"', 1700000000, 'root-1');
                 CREATE TABLE pending_asks (
                   session_id TEXT PRIMARY KEY,
                   child_id TEXT NOT NULL,
                   question TEXT NOT NULL,
                   ask_message_id INTEGER NOT NULL
                 );
                 INSERT INTO pending_asks (session_id, child_id, question, ask_message_id)
                 VALUES ('root-1', 'the-leaf', 'may I push?', 1);",
            )
            .unwrap();
        }

        let store = Store::open(&path).unwrap();
        let pending = store.get_pending_ask("root-1").await.unwrap().unwrap();
        assert_eq!(
            pending.origin_leaf, "the-leaf",
            "a pre-split row's child_id was its origin leaf, so the migration copies it over"
        );
    }

    #[tokio::test]
    async fn reopening_an_up_to_date_database_is_a_no_op() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        {
            let store = Store::open(&path).unwrap();
            store.create_session(&session("s1")).await.unwrap();
        }
        // A second open must not fail trying to re-add existing columns.
        let store = Store::open(&path).unwrap();
        let session = store.get_session("s1").await.unwrap().unwrap();
        assert_eq!(session.persona.as_deref(), Some("coder"));
        assert_eq!(
            session.owner_id, "s1",
            "a row written by the current schema owns itself"
        );
    }

    #[tokio::test]
    async fn events_after_returns_only_the_sessions_own_events() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("a")).await.unwrap();
        store.create_session(&session("b")).await.unwrap();

        store
            .append_message("a", Role::User, &Block::Text { text: "a1".into() })
            .await
            .unwrap();
        store
            .append_message("b", Role::User, &Block::Text { text: "b1".into() })
            .await
            .unwrap();
        store
            .append_message("a", Role::User, &Block::Text { text: "a2".into() })
            .await
            .unwrap();
        store
            .append_message("b", Role::User, &Block::Text { text: "b2".into() })
            .await
            .unwrap();

        // Global seq values are interleaved, but each session sees only its
        // own events, in seq order.
        let events = store.events_after("a", 0).await.unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!((events[0].0, events[1].0), (1, 3));
        assert!(
            matches!(&events[0].1, Event::Message { message, .. } if matches!(&message.block, Block::Text { text } if text == "a1"))
        );
        assert!(
            matches!(&events[1].1, Event::Message { message, .. } if matches!(&message.block, Block::Text { text } if text == "a2"))
        );

        let events = store.events_after("b", 0).await.unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!((events[0].0, events[1].0), (2, 4));

        // A session's cursor never sees another session's events, even at the
        // boundary between them.
        assert!(store.events_after("a", 3).await.unwrap().is_empty());
    }

    /// The surfaced Ask block a root records when it passes a child's
    /// question to the user.
    fn surfaced_ask(child_id: &str, question: &str) -> Block {
        Block::Ask(Ask {
            child_id: Some(child_id.into()),
            answer: None,
            origin: None,
            ..Ask::new(vec![Question::plain(
                question,
                vec!["yes".into(), "no".into()],
            )])
        })
    }

    #[tokio::test]
    async fn pending_ask_round_trips_and_setting_replaces() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("root-1")).await.unwrap();
        store
            .create_session(&child_session("mid-1", "root-1"))
            .await
            .unwrap();
        let mut leaf = child_session("leaf-1", "mid-1");
        leaf.owner_id = "root-1".into();
        store.create_session(&leaf).await.unwrap();
        let first = store
            .append_message(
                "root-1",
                Role::Assistant,
                &surfaced_ask("mid-1", "may I push?"),
            )
            .await
            .unwrap();
        let second = store
            .append_message(
                "root-1",
                Role::Assistant,
                &surfaced_ask("mid-1", "may I merge?"),
            )
            .await
            .unwrap();

        assert!(store.get_pending_ask("root-1").await.unwrap().is_none());

        store
            .set_pending_ask("root-1", "mid-1", "leaf-1", "may I push?", first)
            .await
            .unwrap();
        let pending = store.get_pending_ask("root-1").await.unwrap().unwrap();
        assert_eq!(pending.session_id, "root-1");
        assert_eq!(
            pending.child_id, "mid-1",
            "the row names the direct child the raiser can message"
        );
        assert_eq!(
            pending.origin_leaf, "leaf-1",
            "the row names the origin leaf the answer routes to"
        );
        assert_eq!(pending.question, "may I push?");
        assert_eq!(pending.ask_message_id, first);

        // A root surfaces one question at a time: a second surface replaces
        // the first binding.
        store
            .set_pending_ask("root-1", "mid-1", "leaf-1", "may I merge?", second)
            .await
            .unwrap();
        let pending = store.get_pending_ask("root-1").await.unwrap().unwrap();
        assert_eq!(pending.question, "may I merge?");
        assert_eq!(pending.ask_message_id, second);

        store.clear_pending_ask("root-1").await.unwrap();
        assert!(store.get_pending_ask("root-1").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn route_answer_appends_the_answer_to_the_origin_leaf_records_it_on_the_ask_and_clears_the_binding()
     {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("root-1")).await.unwrap();
        store
            .create_session(&child_session("mid-1", "root-1"))
            .await
            .unwrap();
        let mut leaf = child_session("leaf-1", "mid-1");
        leaf.owner_id = "root-1".into();
        store.create_session(&leaf).await.unwrap();
        store
            .append_message(
                "leaf-1",
                Role::User,
                &Block::Text {
                    text: "implement the change".into(),
                },
            )
            .await
            .unwrap();
        // The root surfaced the question of its direct child mid-1, which had
        // re-raised the leaf's own question, so the row names mid-1 as the
        // child the root can message and leaf-1 as the origin the answer
        // routes to.
        let ask_id = store
            .append_message(
                "root-1",
                Role::Assistant,
                &Block::Ask(Ask {
                    child_id: Some("mid-1".into()),
                    answer: None,
                    origin: Some("leaf-1".into()),
                    ..Ask::new(vec![Question::plain(
                        "may I push?",
                        vec!["yes".into(), "no".into()],
                    )])
                }),
            )
            .await
            .unwrap();
        store
            .set_pending_ask("root-1", "mid-1", "leaf-1", "may I push?", ask_id)
            .await
            .unwrap();

        let routed = store
            .route_answer("root-1", "yes, push to main", &[])
            .await
            .unwrap();
        assert_eq!(
            routed,
            RouteAnswer::Routed {
                leaf_id: "leaf-1".into()
            }
        );

        // The answer lands verbatim in the origin leaf's thread as its next
        // user message, exactly as a `message_child` message would; the
        // mid-level session's thread is untouched.
        let leaf_messages = store.messages("leaf-1", false).await.unwrap();
        let (_, last) = leaf_messages.last().unwrap();
        assert_eq!(last.role, Role::User);
        assert!(
            matches!(&last.block, Block::Text { text } if text == "yes, push to main"),
            "the answer is the leaf's next message: {leaf_messages:?}"
        );
        assert!(
            !store
                .messages("mid-1", false)
                .await
                .unwrap()
                .iter()
                .any(|(_, message)| matches!(&message.block, Block::Text { text } if text == "yes, push to main")),
            "the answer bypasses the mid-level session that re-raised it"
        );

        // The answer is recorded on the surfaced Ask block and the binding is
        // gone, so a retry cannot route the answer twice.
        let root_messages = store.messages("root-1", false).await.unwrap();
        let ask = root_messages
            .iter()
            .find_map(|(_, message)| match &message.block {
                Block::Ask(Ask {
                    child_id: Some(child_id),
                    answer,
                    origin,
                    ..
                }) if child_id == "mid-1" => Some((answer, origin)),
                _ => None,
            })
            .expect("the surfaced ask block exists");
        assert_eq!(
            (ask.0.as_deref(), ask.1.as_deref()),
            (Some("yes, push to main"), Some("leaf-1")),
            "the answered ask keeps its origin"
        );
        assert!(store.get_pending_ask("root-1").await.unwrap().is_none());
        assert_eq!(
            store.route_answer("root-1", "again", &[]).await.unwrap(),
            RouteAnswer::NoBinding,
            "a second answer routes nowhere"
        );

        // The resolution reaches the raising session's stream durably: a
        // client that replays from the start sees the surfaced ask followed by
        // its answered form, so it never re-offers the resolved question.
        let events = store.events_after("root-1", 0).await.unwrap();
        let ask_events: Vec<&Block> = events
            .iter()
            .filter_map(|(_, event)| match event {
                Event::Message { message, .. } => match &message.block {
                    block @ Block::Ask { .. } => Some(block),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        assert_eq!(
            ask_events.len(),
            2,
            "the raised ask replays as its surface and its answered form"
        );
        let Block::Ask(Ask {
            answer: second,
            origin,
            ..
        }) = ask_events[1]
        else {
            unreachable!("a filtered ask block");
        };
        assert_eq!(second.as_deref(), Some("yes, push to main"));
        assert_eq!(origin.as_deref(), Some("leaf-1"));
        let answered = events
            .iter()
            .filter(|(_, event)| matches!(event, Event::Message { .. }))
            .map(|(_, event)| event.at_ms())
            .collect::<Vec<_>>();
        assert!(
            answered.iter().all(Option::is_some),
            "the routed answer's message events replay unstamped: {answered:?}"
        );
    }

    #[tokio::test]
    async fn route_answer_without_a_binding_appends_nothing() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("root-1")).await.unwrap();

        assert_eq!(
            store.route_answer("root-1", "hello", &[]).await.unwrap(),
            RouteAnswer::NoBinding
        );
        assert!(store.messages("root-1", false).await.unwrap().is_empty());
    }

    fn two_questions() -> Vec<Question> {
        vec![
            Question::plain("Which database?", vec!["Postgres".into(), "SQLite".into()]),
            Question::plain("Ship today?", vec!["Yes".into(), "No".into()]),
        ]
    }

    #[tokio::test]
    async fn answering_an_open_ask_appends_its_text_and_records_each_answer() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("root-1")).await.unwrap();
        assert!(
            !store.answer_open_ask("root-1", "x", &[]).await.unwrap(),
            "a thread with no ask has nothing to answer"
        );
        store
            .append_message(
                "root-1",
                Role::Assistant,
                &Block::Ask(Ask::new(two_questions())),
            )
            .await
            .unwrap();
        let open = store
            .open_ask("root-1")
            .await
            .unwrap()
            .expect("an open ask");
        assert_eq!(open.questions, two_questions());

        let answers = vec!["Postgres".to_string(), "No".to_string()];
        assert!(
            store
                .answer_open_ask("root-1", "both answers", &answers)
                .await
                .unwrap()
        );

        assert!(store.open_ask("root-1").await.unwrap().is_none());
        let messages = store.messages("root-1", false).await.unwrap();
        let Block::Ask(ask) = &messages[0].1.block else {
            panic!("the ask stays first");
        };
        assert_eq!(ask.answer.as_deref(), Some("both answers"));
        assert_eq!(ask.answers, answers);
        assert!(
            matches!(&messages[1].1.block, Block::Text { text } if text == "both answers"),
            "the session's model reads the answer as its next message"
        );
        let events = store.events_after("root-1", 0).await.unwrap();
        let answered = events.iter().rev().find_map(|(_, event)| match event {
            Event::Message { message, .. } => Some(&message.block),
            _ => None,
        });
        assert!(
            matches!(answered, Some(Block::Ask(ask)) if ask.answers == answers),
            "the answered ask replays after the answer's text: {events:?}"
        );
    }

    #[tokio::test]
    async fn a_routed_answer_records_each_answer_on_the_surfaced_ask() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("root-1")).await.unwrap();
        store
            .create_session(&child_session("leaf-1", "root-1"))
            .await
            .unwrap();
        let ask_id = store
            .append_message(
                "root-1",
                Role::Assistant,
                &Block::Ask(Ask {
                    child_id: Some("leaf-1".into()),
                    ..Ask::new(two_questions())
                }),
            )
            .await
            .unwrap();
        store
            .set_pending_ask("root-1", "leaf-1", "leaf-1", "Which database?", ask_id)
            .await
            .unwrap();
        let answers = vec!["SQLite".to_string(), "Yes".to_string()];
        store
            .route_answer("root-1", "both answers", &answers)
            .await
            .unwrap();
        let messages = store.messages("root-1", false).await.unwrap();
        assert!(
            matches!(&messages[0].1.block, Block::Ask(ask) if ask.answers == answers),
            "{messages:?}"
        );
    }

    fn alone(title: &str) -> NewDecision {
        NewDecision {
            title: title.into(),
            why: "because".into(),
            options_considered: vec!["the other way".into()],
            files: vec!["src/lib.rs".into()],
            made: DecisionMade::Alone,
        }
    }

    #[tokio::test]
    async fn a_decision_is_stored_in_its_tree_with_an_event_and_listed_newest_first() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("root-1")).await.unwrap();
        store
            .create_session(&child_session("leaf-1", "root-1"))
            .await
            .unwrap();
        let first = store
            .record_decision("leaf-1", &alone("first"), "call-decide")
            .await
            .unwrap();
        assert_eq!(first.root_id, "root-1");
        assert_eq!(first.session_id, "leaf-1");
        assert_eq!(first.state, DecisionState::Open);
        assert_eq!(first.files, ["src/lib.rs"]);
        store
            .record_decision("root-1", &alone("second"), "call-decide")
            .await
            .unwrap();

        let titles: Vec<String> = store
            .tree_decisions("root-1")
            .await
            .unwrap()
            .into_iter()
            .map(|decision| decision.title)
            .collect();
        assert_eq!(titles, ["second", "first"]);
        assert_eq!(
            store.get_decision(first.id).await.unwrap(),
            Some(first.clone())
        );
        let events = store.events_after("leaf-1", 0).await.unwrap();
        assert!(
            matches!(events.last(), Some((_, Event::Decision { decision, at_ms: Some(_) })) if *decision == first),
            "{events:?}"
        );
        assert!(store.tree_decisions("leaf-1").await.unwrap().is_empty());
        assert!(matches!(
            store
                .record_decision("gone", &alone("x"), "call-decide")
                .await,
            Err(StoreError::SessionNotFound { .. })
        ));
    }

    #[tokio::test]
    async fn a_decisions_state_moves_only_where_its_state_allows() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("root-1")).await.unwrap();
        let decision = store
            .record_decision("root-1", &alone("first"), "call-decide")
            .await
            .unwrap();
        let kept = store
            .set_decision_state(decision.id, DecisionState::Kept)
            .await
            .unwrap();
        assert!(
            matches!(&kept, DecisionStateChange::Changed(d) if d.state == DecisionState::Kept),
            "{kept:?}"
        );
        assert_eq!(
            store
                .set_decision_state(decision.id, DecisionState::Kept)
                .await
                .unwrap(),
            DecisionStateChange::Refused {
                from: DecisionState::Kept
            }
        );
        assert!(matches!(
            store
                .set_decision_state(decision.id, DecisionState::Changed)
                .await
                .unwrap(),
            DecisionStateChange::Changed(_)
        ));
        assert_eq!(
            store
                .get_decision(decision.id)
                .await
                .unwrap()
                .unwrap()
                .state,
            DecisionState::Changed
        );
        let events = store.events_after("root-1", 0).await.unwrap();
        assert!(
            matches!(events.last(), Some((_, Event::Decision { decision, .. })) if decision.state == DecisionState::Changed),
            "the change replays as an event: {events:?}"
        );
        assert_eq!(
            store
                .set_decision_state(9_999, DecisionState::Kept)
                .await
                .unwrap(),
            DecisionStateChange::NotFound
        );
    }

    #[tokio::test]
    async fn changing_a_decision_writes_its_state_and_the_roots_message_together() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("root-1")).await.unwrap();
        store
            .create_session(&child_session("leaf-1", "root-1"))
            .await
            .unwrap();
        let decision = store
            .record_decision("leaf-1", &alone("first"), "call-decide")
            .await
            .unwrap();

        let change = store
            .change_decision(decision.id, "do the other way")
            .await
            .unwrap();
        let DecisionStateChange::Changed(changed) = change else {
            panic!("{change:?}");
        };
        assert_eq!(changed.state, DecisionState::Changed);
        assert!(!changed.moves.can_change);
        let messages = store.messages("root-1", true).await.unwrap();
        assert!(
            matches!(&messages.last().unwrap().1.block, Block::Text { text } if *text == change_message(&changed, "do the other way", &[])),
            "{messages:?}"
        );
        assert!(store.messages("leaf-1", true).await.unwrap().is_empty());

        assert_eq!(
            store.change_decision(decision.id, "again").await.unwrap(),
            DecisionStateChange::Refused {
                from: DecisionState::Changed
            }
        );
        assert_eq!(
            store.messages("root-1", true).await.unwrap().len(),
            messages.len(),
            "a refused change sends nothing"
        );
        assert_eq!(
            store.change_decision(9_999, "x").await.unwrap(),
            DecisionStateChange::NotFound
        );
    }

    /// A store whose root `root-1` recorded a decision alone between `the
    /// task` and `after the decision`, as the loop writes a `decide` call.
    async fn store_with_a_decision(dir: &tempfile::TempDir) -> (Store, Decision) {
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("root-1")).await.unwrap();
        let text = |text: &str| Block::Text { text: text.into() };
        store
            .append_message("root-1", Role::User, &text("the task"))
            .await
            .unwrap();
        store
            .append_message(
                "root-1",
                Role::Assistant,
                &Block::ToolCall {
                    id: "c1".into(),
                    name: "decide".into(),
                    args: serde_json::json!({"title": "first", "why": "because"}),
                    continues_completion: false,
                },
            )
            .await
            .unwrap();
        // A message from elsewhere can land while the call runs; it came
        // after the decision.
        store
            .append_message("root-1", Role::User, &text("a message mid-call"))
            .await
            .unwrap();
        let decision = store
            .record_decision("root-1", &alone("first"), "c1")
            .await
            .unwrap();
        store
            .append_message(
                "root-1",
                Role::User,
                &Block::ToolResult {
                    id: "c1".into(),
                    name: "decide".into(),
                    is_error: false,
                    content: serde_json::json!({"decision_id": decision.id}),
                },
            )
            .await
            .unwrap();
        store
            .append_message("root-1", Role::Assistant, &text("after the decision"))
            .await
            .unwrap();
        (store, decision)
    }

    fn chat_session(id: &str) -> Session {
        Session {
            permission: Permission::ReadOnly,
            ..session(id)
        }
    }

    fn kinds(messages: &[(i64, Message)]) -> Vec<String> {
        messages
            .iter()
            .map(|(_, message)| match &message.block {
                Block::Text { text } => text.chars().take(24).collect(),
                Block::ToolCall { name, .. } => format!("call {name}"),
                Block::ToolResult { name, .. } => format!("result {name}"),
                other => format!("{other:?}"),
            })
            .collect()
    }

    #[tokio::test]
    async fn a_decision_chat_opens_once_with_the_makers_thread_cut_at_the_decision() {
        let dir = tempdir().unwrap();
        let (store, decision) = store_with_a_decision(&dir).await;

        let source = store
            .decision_chat_source(decision.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(source.maker.id, "root-1");
        assert_eq!(
            kinds(&source.window),
            ["the task", "call decide", "result decide"],
            "the chat knows the thread up to the decision and nothing after"
        );

        let opened = store
            .open_decision_chat(decision.id, &chat_session("chat-1"), &source.window, "why?")
            .await
            .unwrap();
        let DecisionChatOpen::Opened(opened) = opened else {
            panic!("{opened:?}");
        };
        assert_eq!(opened.chat_session_id.as_deref(), Some("chat-1"));
        assert_eq!(
            store.get_decision(decision.id).await.unwrap(),
            Some(opened.clone())
        );
        let root_events = store.events_after("root-1", 0).await.unwrap();
        assert!(
            matches!(root_events.last(), Some((_, Event::Decision { decision, .. })) if decision.chat_session_id.as_deref() == Some("chat-1")),
            "the decision's event names its chat: {root_events:?}"
        );

        let chat_thread = store.messages("chat-1", true).await.unwrap();
        let chat_kinds = kinds(&chat_thread);
        assert_eq!(
            chat_kinds[..3],
            ["the task", "call decide", "result decide"]
        );
        assert!(chat_kinds[3].starts_with("The reader opened a cha"));
        assert_eq!(chat_kinds[4], "why?");
        let chat_events = store.events_after("chat-1", 0).await.unwrap();
        let shown: Vec<&Message> = chat_events
            .iter()
            .filter_map(|(_, event)| match event {
                Event::Message { message, .. } => Some(message),
                _ => None,
            })
            .collect();
        assert_eq!(
            shown.len(),
            1,
            "the reader's view of the chat starts with the chat: {chat_events:?}"
        );
        assert_eq!(
            store.messages("root-1", true).await.unwrap().len(),
            5,
            "the maker is not written to"
        );

        assert_eq!(
            store
                .open_decision_chat(decision.id, &chat_session("chat-2"), &[], "again")
                .await
                .unwrap(),
            DecisionChatOpen::Exists {
                chat_id: "chat-1".into()
            }
        );
        assert!(store.get_session("chat-2").await.unwrap().is_none());

        let ids = |sessions: Vec<Session>| sessions.into_iter().map(|s| s.id).collect::<Vec<_>>();
        assert_eq!(ids(store.list_work_sessions().await.unwrap()), ["root-1"]);
        assert_eq!(
            ids(store.list_sessions().await.unwrap()),
            ["chat-1", "root-1"]
        );
        store.remove_session("chat-1").await.unwrap();
        assert_eq!(
            store
                .get_decision(decision.id)
                .await
                .unwrap()
                .unwrap()
                .chat_session_id,
            None,
            "a removed chat is forgotten"
        );
        assert_eq!(
            store
                .open_decision_chat(9_999, &chat_session("chat-3"), &[], "x")
                .await
                .unwrap(),
            DecisionChatOpen::NotFound
        );
    }

    #[tokio::test]
    async fn changing_a_decision_with_a_chat_sends_the_chat_and_stops_it() {
        let dir = tempdir().unwrap();
        let (store, decision) = store_with_a_decision(&dir).await;
        store
            .open_decision_chat(decision.id, &chat_session("chat-1"), &[], "why?")
            .await
            .unwrap();
        store
            .append_message(
                "chat-1",
                Role::Assistant,
                &Block::Text {
                    text: "because".into(),
                },
            )
            .await
            .unwrap();

        let change = store
            .change_decision(decision.id, "do the other way")
            .await
            .unwrap();
        let DecisionStateChange::Changed(changed) = change else {
            panic!("{change:?}");
        };
        let sent = store.messages("root-1", true).await.unwrap();
        let Block::Text { text } = &sent.last().unwrap().1.block else {
            panic!("{sent:?}");
        };
        assert!(text.contains("do the other way"));
        assert!(text.contains("Reader: why?") && text.contains("Agent: because"));
        assert!(
            !text.contains("The reader opened a chat"),
            "the chat's instructions are the chat model's, not the root's"
        );
        assert_eq!(changed.chat_session_id.as_deref(), Some("chat-1"));
        assert_eq!(
            store.get_session("chat-1").await.unwrap().unwrap().state,
            SessionState::Stopped,
            "the chat ends and stays readable"
        );
        assert_eq!(
            store
                .open_decision_chat(decision.id, &chat_session("chat-2"), &[], "more")
                .await
                .unwrap(),
            DecisionChatOpen::Changed
        );
        assert_eq!(
            store.remove_session("root-1").await.unwrap(),
            ["chat-1"],
            "removing the maker names the chat its decision held"
        );
    }

    #[tokio::test]
    async fn a_chat_about_an_answered_question_starts_at_the_question() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("root-1")).await.unwrap();
        store
            .append_message(
                "root-1",
                Role::Assistant,
                &Block::Ask(Ask::new(vec![Question::plain("Which store?", vec![])])),
            )
            .await
            .unwrap();
        store
            .answer_open_ask("root-1", "SQLite", &[])
            .await
            .unwrap();
        store
            .append_message(
                "root-1",
                Role::Assistant,
                &Block::Text {
                    text: "after the answer".into(),
                },
            )
            .await
            .unwrap();
        let decision = store.tree_decisions("root-1").await.unwrap().remove(0);
        let source = store
            .decision_chat_source(decision.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(source.window.len(), 1);
        assert!(
            matches!(&source.window[0].1.block, Block::Ask(ask) if ask.answer.as_deref() == Some("SQLite"))
        );
    }

    #[tokio::test]
    async fn a_long_question_is_cut_to_a_decisions_title() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("root-1")).await.unwrap();
        store
            .append_message(
                "root-1",
                Role::Assistant,
                &Block::Ask(Ask::new(vec![Question::plain(
                    "q".repeat(MAX_TITLE_CHARS + 50),
                    vec![],
                )])),
            )
            .await
            .unwrap();
        store.answer_open_ask("root-1", "yes", &[]).await.unwrap();
        let decisions = store.tree_decisions("root-1").await.unwrap();
        assert_eq!(decisions[0].title.chars().count(), MAX_TITLE_CHARS);
    }

    #[tokio::test]
    async fn every_decision_is_listed_and_those_made_alone_are_counted_since_a_time() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("root-1")).await.unwrap();
        store.create_session(&session("root-2")).await.unwrap();
        let before = bosun_common::time::unix_ms(SystemTime::now()) - 1;
        let kept = store
            .record_decision("root-1", &alone("a"), "call-decide")
            .await
            .unwrap();
        store
            .record_decision("root-1", &alone("b"), "call-decide")
            .await
            .unwrap();
        store
            .record_decision("root-2", &alone("c"), "call-decide")
            .await
            .unwrap();
        store
            .record_decision(
                "root-2",
                &NewDecision {
                    made: DecisionMade::WithReader,
                    ..alone("d")
                },
                "call-decide",
            )
            .await
            .unwrap();
        store
            .set_decision_state(kept.id, DecisionState::Kept)
            .await
            .unwrap();
        let all = store.all_decisions().await.unwrap();
        let titles: Vec<&str> = all.iter().map(|d| d.title.as_str()).collect();
        assert_eq!(titles, ["d", "c", "b", "a"]);
        assert!(
            !all[3].moves.needs_reader,
            "the kept decision reads back kept"
        );
        assert_eq!(store.decisions_alone_since_ms(before).await.unwrap(), 3);
        assert_eq!(
            store
                .decisions_alone_since_ms(kept.created_at_ms + 60_000)
                .await
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn an_answered_question_is_a_decision_made_with_the_reader() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("root-1")).await.unwrap();
        store
            .append_message(
                "root-1",
                Role::Assistant,
                &Block::Ask(Ask::new(two_questions())),
            )
            .await
            .unwrap();
        let answers = vec!["Postgres".to_string(), "No".to_string()];
        store
            .answer_open_ask("root-1", "both answers", &answers)
            .await
            .unwrap();
        let decisions = store.tree_decisions("root-1").await.unwrap();
        let made: Vec<(&str, &str, DecisionMade, DecisionState)> = decisions
            .iter()
            .map(|d| (d.title.as_str(), d.why.as_str(), d.made, d.state))
            .collect();
        assert_eq!(
            made,
            [
                (
                    "Ship today?",
                    "No",
                    DecisionMade::WithReader,
                    DecisionState::Kept
                ),
                (
                    "Which database?",
                    "Postgres",
                    DecisionMade::WithReader,
                    DecisionState::Kept
                ),
            ]
        );
        assert_eq!(decisions[1].options_considered, ["Postgres", "SQLite"]);
    }

    #[tokio::test]
    async fn a_routed_answer_in_words_is_one_decision_made_with_the_reader() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("root-1")).await.unwrap();
        store
            .create_session(&child_session("leaf-1", "root-1"))
            .await
            .unwrap();
        let ask_id = store
            .append_message(
                "root-1",
                Role::Assistant,
                &Block::Ask(Ask {
                    child_id: Some("leaf-1".into()),
                    ..Ask::new(two_questions())
                }),
            )
            .await
            .unwrap();
        store
            .set_pending_ask("root-1", "leaf-1", "leaf-1", "Which database?", ask_id)
            .await
            .unwrap();
        store
            .route_answer("root-1", "SQLite, and not today", &[])
            .await
            .unwrap();
        let decisions = store.tree_decisions("root-1").await.unwrap();
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].title, "Which database?\nShip today?");
        assert_eq!(decisions[0].why, "SQLite, and not today");
        assert_eq!(decisions[0].made, DecisionMade::WithReader);
    }

    #[tokio::test]
    async fn route_answer_to_a_gone_origin_leaf_clears_the_stale_binding() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("root-1")).await.unwrap();
        store
            .create_session(&child_session("mid-1", "root-1"))
            .await
            .unwrap();
        let ask_id = store
            .append_message(
                "root-1",
                Role::Assistant,
                &surfaced_ask("mid-1", "may I push?"),
            )
            .await
            .unwrap();
        // The origin leaf was stopped between the surface and the answer, so
        // the binding routes to a session that no longer exists while the
        // direct child it names is still there.
        store
            .set_pending_ask("root-1", "mid-1", "gone-leaf", "may I push?", ask_id)
            .await
            .unwrap();

        assert_eq!(
            store.route_answer("root-1", "yes", &[]).await.unwrap(),
            RouteAnswer::LeafGone {
                leaf_id: "gone-leaf".into()
            }
        );
        assert!(
            store.get_pending_ask("root-1").await.unwrap().is_none(),
            "a stale binding is cleared"
        );
        let root_messages = store.messages("root-1", false).await.unwrap();
        assert_eq!(
            root_messages.len(),
            1,
            "the answer is not appended to the root: {root_messages:?}"
        );
        assert!(
            matches!(
                &root_messages[0].1.block,
                Block::Ask(Ask { answer: None, .. })
            ),
            "the surfaced ask of a gone leaf keeps no answer"
        );
        assert!(
            !store.messages("mid-1", false).await.unwrap().iter().any(
                |(_, message)| matches!(&message.block, Block::Text { text } if text == "yes")
            ),
            "the answer is not routed to the direct child as a substitute"
        );
    }

    #[tokio::test]
    async fn rejecting_a_raised_ask_appends_the_marker_and_clears_the_binding() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("root-1")).await.unwrap();
        store
            .create_session(&child_session("mid-1", "root-1"))
            .await
            .unwrap();
        let ask_id = store
            .append_message(
                "root-1",
                Role::Assistant,
                &surfaced_ask("mid-1", "may I push?"),
            )
            .await
            .unwrap();
        store
            .set_pending_ask("root-1", "mid-1", "leaf-1", "may I push?", ask_id)
            .await
            .unwrap();

        assert!(
            store
                .reject_ask("root-1", "user rejected the question")
                .await
                .unwrap(),
            "a question on screen is rejected"
        );

        // The marker is the thread's last message, so a client replay never
        // re-offers the ask, and no later user message routes to the leaf as
        // an answer to it.
        let messages = store.messages("root-1", false).await.unwrap();
        assert_eq!(messages.len(), 2, "the ask plus the rejection marker");
        let (_, last) = messages.last().unwrap();
        assert_eq!(last.role, Role::User);
        assert!(
            matches!(&last.block, Block::Text { text } if text == "user rejected the question"),
            "the marker reads as a rejection: {messages:?}"
        );
        assert!(
            store.get_pending_ask("root-1").await.unwrap().is_none(),
            "the rejection clears the raise so the next message is not routed"
        );
        assert_eq!(
            store.route_answer("root-1", "yes", &[]).await.unwrap(),
            RouteAnswer::NoBinding,
            "after a rejection the next message is a new instruction, not an answer"
        );
    }

    #[tokio::test]
    async fn rejecting_an_own_ask_appends_the_marker_without_a_binding() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("root-1")).await.unwrap();
        store
            .append_message(
                "root-1",
                Role::Assistant,
                &Block::Ask(Ask {
                    child_id: None,
                    answer: None,
                    origin: None,
                    ..Ask::new(vec![Question::plain(
                        "which approach?",
                        vec!["a".into(), "b".into()],
                    )])
                }),
            )
            .await
            .unwrap();

        assert!(
            store
                .reject_ask("root-1", "user rejected the question")
                .await
                .unwrap()
        );
        let messages = store.messages("root-1", false).await.unwrap();
        let (_, last) = messages.last().unwrap();
        assert_eq!(last.role, Role::User);
        assert!(
            matches!(&last.block, Block::Text { text } if text == "user rejected the question")
        );
    }

    #[tokio::test]
    async fn rejecting_with_no_question_on_screen_appends_nothing() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("root-1")).await.unwrap();
        store
            .append_message(
                "root-1",
                Role::User,
                &Block::Text {
                    text: "hello".into(),
                },
            )
            .await
            .unwrap();

        assert!(
            !store
                .reject_ask("root-1", "user rejected the question")
                .await
                .unwrap(),
            "a session with no live question has nothing to reject"
        );
        assert_eq!(
            store.messages("root-1", false).await.unwrap().len(),
            1,
            "the rejection marker is not appended"
        );
        // A resolved (answered) ask is history, not a live question.
        store
            .append_message(
                "root-1",
                Role::Assistant,
                &Block::Ask(Ask {
                    child_id: None,
                    answer: Some("yes".into()),
                    origin: None,
                    ..Ask::new(vec![Question::plain("done?", vec![])])
                }),
            )
            .await
            .unwrap();
        assert!(
            !store
                .reject_ask("root-1", "user rejected the question")
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn last_activity_secs_reports_the_newest_stamped_event_or_none() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        let store = Store::open(&path).unwrap();
        store.create_session(&session("a")).await.unwrap();

        // A session that has recorded nothing has nothing to report.
        assert!(store.last_activity_secs("a").await.unwrap().is_none());

        let before = (bosun_common::time::unix_ms(SystemTime::now()) / 1000) as i64;
        store
            .append_message("a", Role::User, &Block::Text { text: "go".into() })
            .await
            .unwrap();
        let after = (bosun_common::time::unix_ms(SystemTime::now()) / 1000) as i64;
        let stamped = store.last_activity_secs("a").await.unwrap().unwrap();
        assert!(
            (before..=after).contains(&stamped),
            "the appended event's stamp {stamped} is outside {before}..={after}"
        );

        // The newest stamped event decides, and its milliseconds are dropped:
        // a raw row with a known stamp is read back as whole unix seconds.
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "INSERT INTO events (session_id, payload) VALUES (?1, ?2)",
            params![
                "a",
                r#"{"kind":"state","state":"waiting_for_input","at_ms":1700000000123}"#
            ],
        )
        .unwrap();
        drop(conn);
        assert_eq!(
            store.last_activity_secs("a").await.unwrap(),
            Some(1_700_000_000)
        );

        // A newer row carrying no stamp — an MCP warning, the one event the
        // store writes without one — does not hide the stamped row below it.
        store
            .append_event(
                "a",
                &Event::Warning {
                    text: "MCP server srv-a is unavailable".into(),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            store.last_activity_secs("a").await.unwrap(),
            Some(1_700_000_000)
        );

        let error = store.last_activity_secs("ghost").await.unwrap_err();
        assert!(matches!(error, StoreError::SessionNotFound { id } if id == "ghost"));
    }

    fn tool_result(name: &str) -> Message {
        Message {
            role: Role::User,
            block: Block::ToolResult {
                id: "call-1".into(),
                name: name.into(),
                is_error: false,
                content: json!({}),
            },
        }
    }

    fn file(path: &str, op: FileOp, lines: Option<(u64, u64)>, by: &str) -> FileChange {
        FileChange {
            path: path.into(),
            op,
            lines,
            by: by.into(),
            at_ms: Some(1),
            diff: Default::default(),
        }
    }

    #[tokio::test]
    async fn append_tool_result_merges_a_paths_changes_into_its_tree_row() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("root-1")).await.unwrap();
        store
            .create_session(&child_session("child-1", "root-1"))
            .await
            .unwrap();

        store
            .append_tool_result(
                "child-1",
                &tool_result("file_write"),
                vec![file("new.md", FileOp::Created, Some((2, 0)), "child-1")],
            )
            .await
            .unwrap();
        let mut edit = file("new.md", FileOp::Edited, Some((1, 1)), "child-1");
        edit.diff = bosun_common::crew::edit_diff("a", "c", bosun_common::crew::MAX_DIFF_LINES);
        store
            .append_tool_result("child-1", &tool_result("edit"), vec![edit.clone()])
            .await
            .unwrap();
        store
            .append_tool_result(
                "root-1",
                &tool_result("shell"),
                vec![
                    file("gone.rs", FileOp::Deleted, None, "root-1"),
                    file("made.rs", FileOp::Created, None, "root-1"),
                ],
            )
            .await
            .unwrap();

        let files = store.tree_files("root-1").await.unwrap();
        assert_eq!(
            files,
            vec![
                file("made.rs", FileOp::Created, None, "root-1"),
                file("gone.rs", FileOp::Deleted, None, "root-1"),
                FileChange {
                    op: FileOp::Created,
                    lines: Some((3, 1)),
                    ..edit
                },
            ],
            "newest first, the write and the edit summed"
        );
        assert!(store.tree_files("child-1").await.unwrap().is_empty());
        let messages = store.messages("child-1", false).await.unwrap();
        assert_eq!(messages.len(), 2, "each result is appended");
        let events = store.events_after("child-1", 0).await.unwrap();
        assert_eq!(events.len(), 2, "each result has its message event");
    }

    #[tokio::test]
    async fn append_tool_result_keeps_the_newest_paths_of_a_tree() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("root-1")).await.unwrap();
        let files: Vec<FileChange> = (0..MAX_FILES + 3)
            .map(|index| file(&format!("f{index}"), FileOp::Edited, None, "root-1"))
            .collect();
        store
            .append_tool_result("root-1", &tool_result("shell"), files[..3].to_vec())
            .await
            .unwrap();
        store
            .append_tool_result("root-1", &tool_result("shell"), files[3..].to_vec())
            .await
            .unwrap();

        let kept = store.tree_files("root-1").await.unwrap();
        assert_eq!(kept.len(), MAX_FILES);
        assert_eq!(kept[0].path, format!("f{}", MAX_FILES + 2));
        assert_eq!(kept[MAX_FILES - 1].path, "f3", "the oldest paths drop");
    }

    #[tokio::test]
    async fn append_tool_result_writes_no_row_when_the_message_fails() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("root-1")).await.unwrap();
        store
            .conn
            .lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER no_messages BEFORE INSERT ON messages
                 BEGIN SELECT RAISE(ABORT, 'no messages'); END;",
            )
            .unwrap();

        let result = store
            .append_tool_result(
                "root-1",
                &tool_result("shell"),
                vec![file("a.rs", FileOp::Edited, None, "root-1")],
            )
            .await;
        assert!(matches!(result, Err(StoreError::Internal(_))), "{result:?}");
        assert!(store.tree_files("root-1").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn append_tool_result_on_a_missing_session_is_session_not_found() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        let result = store
            .append_tool_result(
                "ghost",
                &tool_result("shell"),
                vec![file("a.rs", FileOp::Edited, None, "ghost")],
            )
            .await;
        assert!(
            matches!(result, Err(StoreError::SessionNotFound { .. })),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn a_fork_starts_with_no_tree_files() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("original")).await.unwrap();
        store
            .append_tool_result(
                "original",
                &tool_result("shell"),
                vec![file("a.rs", FileOp::Edited, None, "original")],
            )
            .await
            .unwrap();
        store
            .set_state("original", SessionState::WaitingForInput)
            .await
            .unwrap();
        let source = store.fork_source("original").await.unwrap().unwrap();
        store
            .fork_session(&session("fork"), "original", &source.window)
            .await
            .unwrap();

        assert!(store.tree_files("fork").await.unwrap().is_empty());
        assert_eq!(store.tree_files("original").await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn remove_session_deletes_a_roots_tree_files() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("root-1")).await.unwrap();
        store
            .create_session(&child_session("child-1", "root-1"))
            .await
            .unwrap();
        store
            .append_tool_result(
                "child-1",
                &tool_result("shell"),
                vec![file("a.rs", FileOp::Edited, None, "child-1")],
            )
            .await
            .unwrap();

        store.remove_session("child-1").await.unwrap();
        assert_eq!(
            store.tree_files("root-1").await.unwrap().len(),
            1,
            "a child's removal keeps the tree's files"
        );
        store.remove_session("root-1").await.unwrap();
        assert!(store.tree_files("root-1").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn remove_session_clears_pending_asks_bound_to_it() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        let store = Store::open(&path).unwrap();
        store.create_session(&session("root-1")).await.unwrap();
        store
            .create_session(&child_session("mid-1", "root-1"))
            .await
            .unwrap();
        let mut leaf = child_session("leaf-1", "mid-1");
        leaf.owner_id = "root-1".into();
        store.create_session(&leaf).await.unwrap();
        let ask_id = store
            .append_message(
                "root-1",
                Role::Assistant,
                &surfaced_ask("mid-1", "may I push?"),
            )
            .await
            .unwrap();
        store
            .set_pending_ask("root-1", "mid-1", "leaf-1", "may I push?", ask_id)
            .await
            .unwrap();
        let mid_ask_id = store
            .append_message(
                "mid-1",
                Role::Assistant,
                &surfaced_ask("leaf-1", "may I push?"),
            )
            .await
            .unwrap();
        store
            .set_pending_ask("mid-1", "leaf-1", "leaf-1", "may I push?", mid_ask_id)
            .await
            .unwrap();

        // Stopping the origin leaf clears every binding that routes to it:
        // the root's row that names it as the origin, and the mid-level row
        // that raised it directly. An answer to a stopped leaf must not route
        // into the void.
        store.remove_session("leaf-1").await.unwrap();
        assert!(store.get_pending_ask("root-1").await.unwrap().is_none());
        assert!(store.get_pending_ask("mid-1").await.unwrap().is_none());

        // Stopping the root clears its own binding too.
        store
            .set_pending_ask("root-1", "mid-1", "leaf-1", "may I push?", ask_id)
            .await
            .unwrap();
        store.remove_session("root-1").await.unwrap();
        let conn = rusqlite::Connection::open(&path).unwrap();
        let pending: i64 = conn
            .query_row("SELECT COUNT(*) FROM pending_asks", [], |row| row.get(0))
            .unwrap();
        assert_eq!(pending, 0);
    }

    /// A skill package with the given references; fields the tests do not
    /// assert on carry fixed values.
    fn package(address: &str, repo: &str, name: &str, references: &[(&str, &str)]) -> SkillPackage {
        SkillPackage {
            address: address.to_string(),
            repo: repo.to_string(),
            name: name.to_string(),
            description: format!("does {name}"),
            when_to_use: Some("use when needed".to_string()),
            license: Some("MIT".to_string()),
            author: Some("the author".to_string()),
            instructions: format!("how to {name}"),
            references: references
                .iter()
                .map(|(path, content)| bosun_common::skills::SkillReference {
                    path: path.to_string(),
                    content: content.to_string(),
                })
                .collect(),
            sha: format!("sha-of-{name}"),
        }
    }

    #[tokio::test]
    async fn skill_packages_round_trip() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();

        store
            .insert_skill_repo("owner/acme", "github.com", Some("main"))
            .await
            .unwrap();
        let error = store
            .insert_skill_repo("owner/acme", "github.com", None)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, StoreError::RepoAlreadyExists { repo } if repo == "owner/acme"),
            "unexpected error: {error}"
        );

        store
            .replace_skill_repo(
                "owner/acme",
                "sha-1",
                &[
                    package(
                        "github.com/owner/acme/tools/skills/checkout",
                        "owner/acme",
                        "checkout",
                        &[
                            ("REFERENCE.md", "reference text"),
                            ("FORMS.md", "form text"),
                        ],
                    ),
                    package(
                        "github.com/owner/acme/tools/skills/review",
                        "owner/acme",
                        "review",
                        &[],
                    ),
                ],
            )
            .await
            .unwrap();

        // The advertisement lists the enabled repo's packages, sorted by
        // address.
        assert_eq!(
            store.advertised_skill_packages().await.unwrap(),
            [
                SkillAd {
                    address: "github.com/owner/acme/tools/skills/checkout".into(),
                    name: "checkout".into(),
                    description: "does checkout".into(),
                },
                SkillAd {
                    address: "github.com/owner/acme/tools/skills/review".into(),
                    name: "review".into(),
                    description: "does review".into(),
                },
            ]
        );

        // Short-name lookup returns every package with that name, sorted by
        // address.
        let by_name = store.skill_packages_by_name("checkout").await.unwrap();
        assert_eq!(by_name.len(), 1);
        assert_eq!(
            by_name[0].address,
            "github.com/owner/acme/tools/skills/checkout"
        );
        assert!(
            store
                .skill_packages_by_name("missing")
                .await
                .unwrap()
                .is_empty()
        );

        // Loading returns the instructions and the sorted reference paths.
        let (instructions, paths) = store
            .load_skill_package("github.com/owner/acme/tools/skills/checkout")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(instructions, "how to checkout");
        assert_eq!(paths, ["FORMS.md", "REFERENCE.md"]);

        // A reference chunk is one row, read by package and path.
        assert_eq!(
            store
                .read_skill_reference(
                    "github.com/owner/acme/tools/skills/checkout",
                    "REFERENCE.md"
                )
                .await
                .unwrap()
                .as_deref(),
            Some("reference text")
        );
        assert!(
            store
                .load_skill_package("github.com/owner/acme/skills/ghost")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .read_skill_reference("github.com/owner/acme/tools/skills/checkout", "ghost.md")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn disabling_a_skill_repo_hides_its_advertisements_but_keeps_rows() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();

        store
            .insert_skill_repo("owner/acme", "github.com", None)
            .await
            .unwrap();
        store
            .replace_skill_repo(
                "owner/acme",
                "sha-1",
                &[package(
                    "github.com/owner/acme/skills/a",
                    "owner/acme",
                    "a",
                    &[],
                )],
            )
            .await
            .unwrap();

        store
            .set_skill_repo_enabled("owner/acme", false)
            .await
            .unwrap();
        assert!(store.advertised_skill_packages().await.unwrap().is_empty());

        // The rows stay: the repo is still listed as disabled and its package
        // still loads.
        let repos = store.list_skill_repos().await.unwrap();
        assert_eq!(repos.len(), 1);
        assert!(!repos[0].enabled);
        assert!(
            store
                .load_skill_package("github.com/owner/acme/skills/a")
                .await
                .unwrap()
                .is_some()
        );

        store
            .set_skill_repo_enabled("owner/acme", true)
            .await
            .unwrap();
        let advertised = store.advertised_skill_packages().await.unwrap();
        assert_eq!(advertised.len(), 1);
        assert_eq!(advertised[0].address, "github.com/owner/acme/skills/a");
    }

    #[tokio::test]
    async fn replace_skill_repo_swaps_a_repos_packages_in_one_transaction() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();

        store
            .insert_skill_repo("owner/acme", "github.com", None)
            .await
            .unwrap();
        store
            .replace_skill_repo(
                "owner/acme",
                "sha-1",
                &[package(
                    "github.com/owner/acme/skills/a",
                    "owner/acme",
                    "a",
                    &[("OLD.md", "old reference")],
                )],
            )
            .await
            .unwrap();
        store
            .set_skill_repo_error("owner/acme", "previous failure")
            .await
            .unwrap();

        store
            .replace_skill_repo(
                "owner/acme",
                "sha-2",
                &[package(
                    "github.com/owner/acme/skills/b",
                    "owner/acme",
                    "b",
                    &[("NEW.md", "new reference")],
                )],
            )
            .await
            .unwrap();

        // The old package is gone with its references.
        assert!(
            store
                .load_skill_package("github.com/owner/acme/skills/a")
                .await
                .unwrap()
                .is_none()
        );
        // The new package carried exactly its own references.
        let (instructions, paths) = store
            .load_skill_package("github.com/owner/acme/skills/b")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(instructions, "how to b");
        assert_eq!(paths, ["NEW.md"]);
        assert_eq!(
            store
                .read_skill_reference("github.com/owner/acme/skills/b", "NEW.md")
                .await
                .unwrap()
                .as_deref(),
            Some("new reference")
        );
        assert!(
            store
                .read_skill_reference("github.com/owner/acme/skills/b", "OLD.md")
                .await
                .unwrap()
                .is_none()
        );

        // The repo row carries the new sha, a fresh timestamp and no error.
        let repos = store.list_skill_repos().await.unwrap();
        assert_eq!(repos.len(), 1);
        assert_eq!(repos[0].sha.as_deref(), Some("sha-2"));
        assert_eq!(repos[0].last_error, None);
        assert_eq!(repos[0].package_count, 1);
        assert!(repos[0].updated_at_secs.is_some());
    }

    #[tokio::test]
    async fn a_failed_package_insert_rolls_back_the_repos_old_rows_and_sha() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();

        store
            .insert_skill_repo("owner/acme", "github.com", None)
            .await
            .unwrap();
        store
            .replace_skill_repo(
                "owner/acme",
                "sha-1",
                &[package(
                    "github.com/owner/acme/skills/a",
                    "owner/acme",
                    "a",
                    &[("A.md", "a content")],
                )],
            )
            .await
            .unwrap();

        // The second replace carries two packages with the same address; the
        // address's primary key makes the second insert fail after the first
        // package of the same batch was already inserted inside the
        // transaction.
        store
            .insert_skill_repo("owner/beta", "github.com", None)
            .await
            .unwrap();
        store
            .replace_skill_repo(
                "owner/beta",
                "sha-1",
                &[package(
                    "github.com/owner/beta/skills/b",
                    "owner/beta",
                    "b",
                    &[],
                )],
            )
            .await
            .unwrap();
        store
            .replace_skill_repo(
                "owner/beta",
                "sha-2",
                &[
                    package("github.com/owner/beta/skills/c", "owner/beta", "c", &[]),
                    package("github.com/owner/beta/skills/c", "owner/beta", "c", &[]),
                ],
            )
            .await
            .unwrap_err();

        // beta keeps exactly its old package and sha; nothing from the failed
        // replace survives, and acme's package is untouched.
        let (_, paths) = store
            .load_skill_package("github.com/owner/beta/skills/b")
            .await
            .unwrap()
            .unwrap();
        assert!(paths.is_empty());
        assert!(
            store
                .load_skill_package("github.com/owner/beta/skills/c")
                .await
                .unwrap()
                .is_none()
        );
        let beta = store
            .list_skill_repos()
            .await
            .unwrap()
            .into_iter()
            .find(|r| r.repo == "owner/beta")
            .unwrap();
        assert_eq!(beta.sha.as_deref(), Some("sha-1"));
        assert_eq!(beta.package_count, 1);
        assert!(
            store
                .load_skill_package("github.com/owner/acme/skills/a")
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn replace_skill_repo_rejects_a_package_that_names_another_repo_before_any_write() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();

        store
            .insert_skill_repo("owner/acme", "github.com", None)
            .await
            .unwrap();
        store
            .replace_skill_repo(
                "owner/acme",
                "sha-1",
                &[package(
                    "github.com/owner/acme/skills/a",
                    "owner/acme",
                    "a",
                    &[("A.md", "a content")],
                )],
            )
            .await
            .unwrap();

        // A package whose repo names another repo would be stored under that
        // repo, so the call fails before its transaction starts.
        let error = store
            .replace_skill_repo(
                "owner/acme",
                "sha-2",
                &[package(
                    "github.com/owner/acme/skills/b",
                    "owner/beta",
                    "b",
                    &[],
                )],
            )
            .await
            .unwrap_err();
        assert!(matches!(
            &error,
            StoreError::PackageRepoMismatch {
                repo,
                address,
                package_repo,
            } if repo == "owner/acme"
                && address == "github.com/owner/acme/skills/b"
                && package_repo == "owner/beta"
        ));

        // Nothing changed: the old index survives and the mismatched package
        // was never stored.
        let (_, paths) = store
            .load_skill_package("github.com/owner/acme/skills/a")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(paths, ["A.md"]);
        assert!(
            store
                .load_skill_package("github.com/owner/acme/skills/b")
                .await
                .unwrap()
                .is_none()
        );
        let repos = store.list_skill_repos().await.unwrap();
        assert_eq!(repos.len(), 1);
        assert_eq!(repos[0].sha.as_deref(), Some("sha-1"));
        assert_eq!(repos[0].package_count, 1);
    }

    #[tokio::test]
    async fn remove_skill_repo_deletes_the_repo_its_packages_and_its_references() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        let store = Store::open(&path).unwrap();

        store
            .insert_skill_repo("owner/acme", "github.com", None)
            .await
            .unwrap();
        store
            .replace_skill_repo(
                "owner/acme",
                "sha-1",
                &[package(
                    "github.com/owner/acme/skills/a",
                    "owner/acme",
                    "a",
                    &[("A.md", "a content")],
                )],
            )
            .await
            .unwrap();
        store
            .insert_skill_repo("owner/other", "github.com", None)
            .await
            .unwrap();

        store.remove_skill_repo("owner/acme").await.unwrap();

        assert!(
            store
                .load_skill_package("github.com/owner/acme/skills/a")
                .await
                .unwrap()
                .is_none()
        );
        assert!(store.skill_packages_by_name("a").await.unwrap().is_empty());
        let repos = store.list_skill_repos().await.unwrap();
        assert_eq!(repos.len(), 1);
        assert_eq!(repos[0].repo, "owner/other");

        let conn = rusqlite::Connection::open(&path).unwrap();
        let references: i64 = conn
            .query_row("SELECT COUNT(*) FROM skill_references", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(references, 0);
    }

    #[tokio::test]
    async fn set_skill_repo_error_records_the_message_and_leaves_packages_intact() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();

        store
            .insert_skill_repo("owner/acme", "github.com", None)
            .await
            .unwrap();
        store
            .replace_skill_repo(
                "owner/acme",
                "sha-1",
                &[package(
                    "github.com/owner/acme/skills/a",
                    "owner/acme",
                    "a",
                    &[("A.md", "a content")],
                )],
            )
            .await
            .unwrap();

        store
            .set_skill_repo_error("owner/acme", "fetch failed: 500 from github")
            .await
            .unwrap();

        let repos = store.list_skill_repos().await.unwrap();
        assert_eq!(
            repos[0].last_error.as_deref(),
            Some("fetch failed: 500 from github")
        );
        assert!(
            store
                .load_skill_package("github.com/owner/acme/skills/a")
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(store.advertised_skill_packages().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn get_skill_repo_returns_one_row_or_none() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        assert!(
            store.get_skill_repo("owner/acme").await.unwrap().is_none(),
            "an untracked repo has no row"
        );

        store
            .insert_skill_repo("owner/acme", "github.com", Some("main"))
            .await
            .unwrap();
        store
            .replace_skill_repo(
                "owner/acme",
                "sha-1",
                &[package(
                    "github.com/owner/acme/skills/a",
                    "owner/acme",
                    "a",
                    &[("A.md", "a content")],
                )],
            )
            .await
            .unwrap();
        store
            .set_skill_repo_error("owner/acme", "fetch failed")
            .await
            .unwrap();

        let row = store.get_skill_repo("owner/acme").await.unwrap().unwrap();
        assert_eq!(row.repo, "owner/acme");
        assert_eq!(row.sha.as_deref(), Some("sha-1"));
        assert_eq!(row.package_count, 1);
        assert_eq!(row.last_error.as_deref(), Some("fetch failed"));

        // The stored row matches the list view exactly.
        assert_eq!(store.list_skill_repos().await.unwrap()[0], row);
    }

    #[tokio::test]
    async fn clear_skill_repo_error_clears_the_recorded_error_but_keeps_packages() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();

        store
            .insert_skill_repo("owner/acme", "github.com", None)
            .await
            .unwrap();
        store
            .replace_skill_repo(
                "owner/acme",
                "sha-1",
                &[package(
                    "github.com/owner/acme/skills/a",
                    "owner/acme",
                    "a",
                    &[],
                )],
            )
            .await
            .unwrap();
        store
            .set_skill_repo_error("owner/acme", "fetch failed: 500 from github")
            .await
            .unwrap();

        store.clear_skill_repo_error("owner/acme").await.unwrap();

        let repos = store.list_skill_repos().await.unwrap();
        assert_eq!(repos[0].last_error, None);
        assert_eq!(repos[0].sha.as_deref(), Some("sha-1"));
        assert!(store.advertised_skill_packages().await.unwrap().len() == 1);
    }

    #[tokio::test]
    async fn skill_repo_writes_on_an_unknown_repo_fail_with_repo_not_found() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();

        let error = store
            .replace_skill_repo(
                "owner/ghost",
                "sha-1",
                &[package(
                    "github.com/owner/ghost/skills/a",
                    "owner/ghost",
                    "a",
                    &[],
                )],
            )
            .await
            .unwrap_err();
        assert!(matches!(
            &error,
            StoreError::RepoNotFound { repo } if repo == "owner/ghost"
        ));

        let error = store.remove_skill_repo("owner/ghost").await.unwrap_err();
        assert!(matches!(error, StoreError::RepoNotFound { ref repo } if repo == "owner/ghost"));

        let error = store
            .set_skill_repo_enabled("owner/ghost", false)
            .await
            .unwrap_err();
        assert!(matches!(error, StoreError::RepoNotFound { ref repo } if repo == "owner/ghost"));

        let error = store
            .set_skill_repo_error("owner/ghost", "fetch failed")
            .await
            .unwrap_err();
        assert!(matches!(error, StoreError::RepoNotFound { ref repo } if repo == "owner/ghost"));

        let error = store
            .clear_skill_repo_error("owner/ghost")
            .await
            .unwrap_err();
        assert!(matches!(error, StoreError::RepoNotFound { ref repo } if repo == "owner/ghost"));

        // The failed writes changed nothing and inserted no orphan rows.
        assert!(store.list_skill_repos().await.unwrap().is_empty());
        assert!(store.advertised_skill_packages().await.unwrap().is_empty());
        assert!(store.skill_packages_by_name("a").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_fresh_store_has_no_skill_repos_or_packages() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();

        assert!(store.list_skill_repos().await.unwrap().is_empty());
        assert!(store.advertised_skill_packages().await.unwrap().is_empty());
        assert!(
            store
                .skill_packages_by_name("anything")
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .load_skill_package("github.com/owner/repo/skills/nope")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .read_skill_reference("github.com/owner/repo/skills/nope", "A.md")
                .await
                .unwrap()
                .is_none()
        );
    }

    /// A full MCP server row with secret values set so tests can assert the
    /// split between the public and secret shapes.
    fn mcp_server(name: &str, enabled: bool) -> McpServerSecret {
        McpServerSecret {
            name: name.to_string(),
            url: format!("https://{name}.example"),
            enabled,
            auth: McpAuth::Bearer,
            bearer_token: Some(format!("bearer-{name}")),
            oauth_client_id: Some(format!("client-{name}")),
            oauth_client_secret: Some(format!("secret-{name}")),
            oauth_access_token: Some(format!("access-{name}")),
            oauth_refresh_token: Some(format!("refresh-{name}")),
            oauth_expires_at_secs: Some(1_800_000_000),
            oauth_scope: Some(format!("scope-{name}")),
            added_at_secs: 1_700_000_000,
            updated_at_secs: None,
            last_error: None,
        }
    }

    #[tokio::test]
    async fn inserting_and_listing_an_mcp_server_returns_the_public_shape_without_secrets() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();

        store
            .insert_mcp_server(&mcp_server("srv", true))
            .await
            .unwrap();

        let listed = store.list_mcp_servers().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "srv");
        assert_eq!(listed[0].auth, McpAuth::Bearer);

        let json = serde_json::to_value(&listed[0]).unwrap();
        assert!(json.get("bearer_token").is_none());
        assert!(json.get("oauth_client_id").is_none());
        assert!(json.get("oauth_client_secret").is_none());
        assert!(json.get("oauth_access_token").is_none());
        assert!(json.get("oauth_refresh_token").is_none());
        assert!(json.get("oauth_scope").is_none());
    }

    #[tokio::test]
    async fn load_mcp_server_returns_the_full_secret_row() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();

        store
            .insert_mcp_server(&mcp_server("srv", true))
            .await
            .unwrap();

        let loaded = store.load_mcp_server("srv").await.unwrap().unwrap();
        assert_eq!(loaded.name, "srv");
        assert_eq!(loaded.bearer_token.as_deref(), Some("bearer-srv"));
        assert_eq!(loaded.oauth_scope.as_deref(), Some("scope-srv"));
    }

    #[tokio::test]
    async fn inserting_a_duplicate_mcp_server_name_fails_with_already_exists() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();

        store
            .insert_mcp_server(&mcp_server("srv", true))
            .await
            .unwrap();

        let error = store
            .insert_mcp_server(&mcp_server("srv", false))
            .await
            .unwrap_err();
        assert!(
            matches!(&error, StoreError::McpServerAlreadyExists { name } if name == "srv"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn updating_an_unknown_mcp_server_fails_with_not_found_and_leaves_the_row_unchanged() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();

        store
            .insert_mcp_server(&mcp_server("srv", true))
            .await
            .unwrap();

        let error = store
            .update_mcp_server(
                "ghost",
                "https://ghost.example",
                McpAuth::None,
                None,
                None,
                None,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(&error, StoreError::McpServerNotFound { name } if name == "ghost"),
            "unexpected error: {error}"
        );

        let loaded = store.load_mcp_server("srv").await.unwrap().unwrap();
        assert_eq!(loaded.url, "https://srv.example");
        assert!(loaded.enabled);
        assert_eq!(loaded.auth, McpAuth::Bearer);
        assert_eq!(loaded.bearer_token.as_deref(), Some("bearer-srv"));
    }

    #[tokio::test]
    async fn set_mcp_oauth_tokens_updates_expiry_and_authorizes_without_exposing_tokens() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();

        store
            .insert_mcp_server(&mcp_server("srv", true))
            .await
            .unwrap();
        store
            .set_mcp_oauth_tokens(
                "srv",
                "new-access",
                Some("new-refresh"),
                Some(1_800_000_100),
                Some("files.read files.write"),
            )
            .await
            .unwrap();

        let public = store.get_mcp_server("srv").await.unwrap().unwrap();
        assert!(public.oauth_authorized);
        assert_eq!(public.oauth_expires_at_secs, Some(1_800_000_100));

        let json = serde_json::to_value(&public).unwrap();
        assert!(json.get("oauth_access_token").is_none());
        assert!(json.get("oauth_refresh_token").is_none());

        let secret = store.load_mcp_server("srv").await.unwrap().unwrap();
        assert_eq!(secret.oauth_access_token.as_deref(), Some("new-access"));
        assert_eq!(secret.oauth_refresh_token.as_deref(), Some("new-refresh"));
        assert_eq!(
            secret.oauth_scope.as_deref(),
            Some("files.read files.write")
        );
    }

    #[tokio::test]
    async fn a_database_without_the_oauth_scope_column_is_migrated() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            // The pre-scope shape: every other MCP column exists, and the row
            // was authorized before the granted scope was recorded.
            conn.execute_batch(
                "CREATE TABLE mcp_servers (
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
                   added_at_secs INTEGER NOT NULL,
                   updated_at_secs INTEGER,
                   last_error TEXT
                 );
                 INSERT INTO mcp_servers (name, url, enabled, auth, oauth_access_token, added_at_secs)
                 VALUES ('old', 'https://old.example', 1, 'oauth', 'access', 1700000000);",
            )
            .unwrap();
        }

        let store = Store::open(&path).unwrap();
        let loaded = store.load_mcp_server("old").await.unwrap().unwrap();
        assert_eq!(
            loaded.oauth_scope, None,
            "a row authorized before the scope was stored records no scope"
        );
        assert_eq!(loaded.oauth_access_token.as_deref(), Some("access"));

        // The migrated column takes a write and reads back.
        store
            .set_mcp_oauth_tokens("old", "access", None, None, Some("files.read"))
            .await
            .unwrap();
        let loaded = store.load_mcp_server("old").await.unwrap().unwrap();
        assert_eq!(loaded.oauth_scope.as_deref(), Some("files.read"));
    }

    #[tokio::test]
    async fn set_mcp_server_enabled_flips_the_flag_and_remove_mcp_server_deletes() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();

        store
            .insert_mcp_server(&mcp_server("srv", true))
            .await
            .unwrap();

        store.set_mcp_server_enabled("srv", false).await.unwrap();
        assert!(!store.get_mcp_server("srv").await.unwrap().unwrap().enabled);

        store.set_mcp_server_enabled("srv", true).await.unwrap();
        assert!(store.get_mcp_server("srv").await.unwrap().unwrap().enabled);

        store.remove_mcp_server("srv").await.unwrap();
        assert!(store.get_mcp_server("srv").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn enabled_mcp_servers_returns_only_enabled_servers_with_secrets() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();

        store
            .insert_mcp_server(&mcp_server("on", true))
            .await
            .unwrap();
        store
            .insert_mcp_server(&mcp_server("off", false))
            .await
            .unwrap();

        let enabled = store.enabled_mcp_servers().await.unwrap();
        assert_eq!(enabled.len(), 1);
        assert_eq!(enabled[0].name, "on");
        assert_eq!(enabled[0].bearer_token.as_deref(), Some("bearer-on"));
    }

    #[tokio::test]
    async fn set_and_clear_mcp_server_error_round_trip_last_error() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();

        store
            .insert_mcp_server(&mcp_server("srv", true))
            .await
            .unwrap();

        store.set_mcp_server_error("srv", "boom").await.unwrap();
        assert_eq!(
            store
                .get_mcp_server("srv")
                .await
                .unwrap()
                .unwrap()
                .last_error
                .as_deref(),
            Some("boom")
        );

        store.clear_mcp_server_error("srv").await.unwrap();
        assert_eq!(
            store
                .get_mcp_server("srv")
                .await
                .unwrap()
                .unwrap()
                .last_error,
            None
        );
    }

    #[tokio::test]
    async fn a_prefixed_clear_leaves_a_different_error_alone() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store
            .insert_mcp_server(&mcp_server("srv", true))
            .await
            .unwrap();

        // The step-up reason goes, and nothing else was recorded.
        store
            .set_mcp_server_error("srv", "the server requires more OAuth scopes; re-authorize")
            .await
            .unwrap();
        store
            .clear_mcp_server_error_with_prefix("srv", "the server requires more OAuth scopes")
            .await
            .unwrap();
        assert_eq!(
            store
                .get_mcp_server("srv")
                .await
                .unwrap()
                .unwrap()
                .last_error,
            None
        );

        // A connection failure does not, even though the same clear ran.
        store.set_mcp_server_error("srv", "boom").await.unwrap();
        store
            .clear_mcp_server_error_with_prefix("srv", "the server requires more OAuth scopes")
            .await
            .unwrap();
        assert_eq!(
            store
                .get_mcp_server("srv")
                .await
                .unwrap()
                .unwrap()
                .last_error
                .as_deref(),
            Some("boom")
        );
    }

    fn shell_result(id: &str, content: Value) -> Message {
        Message {
            role: Role::User,
            block: Block::ToolResult {
                id: id.to_string(),
                name: "shell".to_string(),
                is_error: false,
                content,
            },
        }
    }

    #[tokio::test]
    async fn the_readers_seen_time_is_none_until_set_and_then_replaced() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        assert_eq!(store.reader_seen_at_ms().await.unwrap(), None);
        store.set_reader_seen_at_ms(1_000).await.unwrap();
        store.set_reader_seen_at_ms(2_000).await.unwrap();
        assert_eq!(store.reader_seen_at_ms().await.unwrap(), Some(2_000));
    }

    #[tokio::test]
    async fn the_cost_since_a_time_sums_only_the_calls_recorded_after_it() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        let conn = rusqlite::Connection::open(dir.path().join("sessions.db")).unwrap();
        for (started_at_secs, cost) in [(9, 1.0), (10, 2.0), (11, 4.0), (12, 8.0)] {
            conn.execute(
                "INSERT INTO model_calls (session_id, model, provider, kind, cost, started_at_secs)
                 VALUES ('a', 'm', 'p', 'completion', ?1, ?2)",
                params![cost, started_at_secs],
            )
            .unwrap();
        }
        assert_eq!(store.cost_since_ms(10_000).await.unwrap(), 12.0);
        assert_eq!(store.cost_since_ms(10_500).await.unwrap(), 12.0);
        assert_eq!(store.cost_since_ms(99_000).await.unwrap(), 0.0);
    }

    #[tokio::test]
    async fn a_secret_is_set_listed_without_its_value_replaced_and_removed() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();

        store
            .set_secret("GITHUB_TOKEN", "ghp_first_value", 100)
            .await
            .unwrap();
        store
            .set_secret("CRATES_TOKEN", "cio_value_1234", 110)
            .await
            .unwrap();
        let listed = store.list_secrets().await.unwrap();
        assert_eq!(
            listed,
            [
                SecretInfo {
                    name: "CRATES_TOKEN".into(),
                    created_at_secs: 110,
                    updated_at_secs: 110,
                    last_used_at_secs: None,
                    uses: 0,
                },
                SecretInfo {
                    name: "GITHUB_TOKEN".into(),
                    created_at_secs: 100,
                    updated_at_secs: 100,
                    last_used_at_secs: None,
                    uses: 0,
                },
            ]
        );
        let text = serde_json::to_string(&listed).unwrap();
        assert!(!text.contains("ghp_first_value"));
        assert!(!text.contains("cio_value_1234"));

        store
            .set_secret("GITHUB_TOKEN", "ghp_second_value", 200)
            .await
            .unwrap();
        let replaced = store.list_secrets().await.unwrap();
        assert_eq!(replaced[1].created_at_secs, 100);
        assert_eq!(replaced[1].updated_at_secs, 200);
        assert_eq!(
            store
                .use_secrets(&["GITHUB_TOKEN".to_string()], 300)
                .await
                .unwrap()
                .0["GITHUB_TOKEN"],
            "ghp_second_value"
        );

        store.delete_secret("GITHUB_TOKEN").await.unwrap();
        assert_eq!(store.secret_names().await.unwrap(), ["CRATES_TOKEN"]);
        let error = store.delete_secret("GITHUB_TOKEN").await.unwrap_err();
        assert!(matches!(error, StoreError::SecretNotFound { name } if name == "GITHUB_TOKEN"));
    }

    #[tokio::test]
    async fn using_secrets_returns_their_values_and_counts_each_use() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store
            .set_secret("A_TOKEN", "value-aaaa", 100)
            .await
            .unwrap();
        store
            .set_secret("B_TOKEN", "value-bbbb", 100)
            .await
            .unwrap();

        let env = store
            .use_secrets(&["A_TOKEN".to_string(), "A_TOKEN".to_string()], 150)
            .await
            .unwrap();
        assert_eq!(
            env.0,
            BTreeMap::from([("A_TOKEN".to_string(), "value-aaaa".to_string())])
        );
        store
            .use_secrets(&["A_TOKEN".to_string()], 160)
            .await
            .unwrap();

        let listed = store.list_secrets().await.unwrap();
        assert_eq!(
            (listed[0].uses, listed[0].last_used_at_secs),
            (2, Some(160))
        );
        assert_eq!((listed[1].uses, listed[1].last_used_at_secs), (0, None));
    }

    #[tokio::test]
    async fn reading_a_secret_value_counts_no_use() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store
            .set_secret("A_TOKEN", "value-aaaa", 100)
            .await
            .unwrap();

        assert_eq!(
            store.secret_value("A_TOKEN").await.unwrap().as_deref(),
            Some("value-aaaa")
        );
        assert_eq!(store.secret_value("GHOST").await.unwrap(), None);
        assert_eq!(store.list_secrets().await.unwrap()[0].uses, 0);
    }

    #[tokio::test]
    async fn an_unknown_secret_fails_the_use_and_counts_nothing() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store
            .set_secret("A_TOKEN", "value-aaaa", 100)
            .await
            .unwrap();

        let error = store
            .use_secrets(&["A_TOKEN".to_string(), "GHOST".to_string()], 150)
            .await
            .unwrap_err();

        assert!(matches!(error, StoreError::SecretNotFound { name } if name == "GHOST"));
        assert_eq!(store.list_secrets().await.unwrap()[0].uses, 0);
    }

    #[tokio::test]
    async fn a_tool_result_is_stored_with_each_secret_value_replaced() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.create_session(&session("a")).await.unwrap();
        store
            .set_secret("GITHUB_TOKEN", "ghp_value123", 100)
            .await
            .unwrap();
        let output = json!({ "output": "token=ghp_value123\n", "exit_code": 0 });
        let redacted = json!({ "output": "token=[secret GITHUB_TOKEN]\n", "exit_code": 0 });

        store
            .append_tool_call(
                "a",
                "c1",
                "shell",
                &json!({ "command": "echo $GITHUB_TOKEN" }),
            )
            .await
            .unwrap();
        store
            .complete_tool_call("a", "c1", &output, false)
            .await
            .unwrap();
        let (_, stored) = store
            .append_tool_result("a", &shell_result("c1", output.clone()), Vec::new())
            .await
            .unwrap();
        assert!(
            matches!(&stored.block, Block::ToolResult { content, .. } if content == &redacted),
            "{stored:?}"
        );
        let (_, stored) = store
            .append_message_as_stored("a", Role::User, &shell_result("c2", output.clone()).block)
            .await
            .unwrap();
        assert!(
            matches!(&stored.block, Block::ToolResult { content, .. } if content == &redacted),
            "{stored:?}"
        );

        assert_eq!(
            store.tool_calls("a").await.unwrap()[0].result,
            Some(redacted.clone())
        );
        let messages = store.messages("a", false).await.unwrap();
        for (_, message) in &messages {
            let Block::ToolResult { content, .. } = &message.block else {
                panic!("only tool results were stored");
            };
            assert_eq!(content, &redacted);
        }
        let events = store.events_after("a", 0).await.unwrap();
        let text = serde_json::to_string(&events).unwrap();
        assert!(text.contains("[secret GITHUB_TOKEN]"));
        assert!(
            !text.contains("ghp_value123"),
            "an event carries the value: {text}"
        );
    }

    #[tokio::test]
    async fn the_redactor_holds_every_stored_value() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store
            .set_secret("A_TOKEN", "value-aaaa", 100)
            .await
            .unwrap();

        let redactor = store.redactor().await.unwrap();

        assert_eq!(redactor.redact_text("x value-aaaa"), "x [secret A_TOKEN]");
    }
}
