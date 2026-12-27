//! The errors and records the store's methods return.

use bosun_common::decision::Decision;
use bosun_common::decision::DecisionState;
use bosun_common::session::Event;
use bosun_common::session::Message;
use bosun_common::session::Session;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use thiserror::Error;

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
    #[error("connection {name} was not found")]
    ConnectionNotFound { name: String },
    #[error("connection {name} needs a key, because it is new or its kind or base URL changes")]
    ConnectionKeyMissing { name: String },
    #[error("template {name} was not found")]
    TemplateNotFound { name: String },
    #[error("template {name} made a sandbox that still exists")]
    TemplateInUse { name: String },
    #[error("connection {name} is used by the team models for {}", slots.join(", "))]
    ConnectionInUse { name: String, slots: Vec<String> },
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
    /// The slot the call was made for. Rows from before `0006_team_models.sql`,
    /// imported ones too, hold the provider's model name instead.
    pub model: String,
    /// The model name sent to the endpoint. None for calls recorded before
    /// it was kept.
    pub model_name: Option<String>,
    pub provider: String,
    /// The team connection the call went through. None for calls recorded
    /// before `0006_team_models.sql`.
    pub connection: Option<String>,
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
