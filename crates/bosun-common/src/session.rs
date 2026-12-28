use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

use crate::ask::Ask;
use crate::crew::frame_body;
use crate::decision::Decision;
use crate::tool::ALL_TOOLS;

/// The message the loop appends when a turn ends with prose and makes no tool
/// call. It is authored in the user role, so the model reads it as the next
/// message; the bracketed `[harness nudge]` attribution shows the transcript's
/// reader that the harness, not the operator, asked.
pub const ACTION_NUDGE: &str = "[harness nudge] your last message made no tool call and the work is not \
     finished. Make the call now, or say plainly that you are finished.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    ReadOnly,
    ReadWrite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Creating,
    Running,
    WaitingForInput,
    Interrupted,
    Stopped,
}

/// Why a session was interrupted, recorded on the session so stop semantics
/// can tell a user-requested halt from a crash.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum InterruptCause {
    /// The user interrupted the session.
    User,
    /// A crash interrupted the session: a control-plane restart, or a turn
    /// that failed on its own.
    Crash,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Session {
    pub id: String,
    pub node: String,
    pub repo_url: Option<String>,
    pub git_ref: Option<String>,
    pub dir: String,
    pub model: String,
    /// The persona this session runs under, resolved by name at creation.
    /// None for sessions created before personas existed; they run on the
    /// harness contract alone, and a persona without a prompt contributes no
    /// role layer.
    #[serde(default)]
    pub persona: Option<String>,
    /// The session that spawned this one. None for a root session; a child
    /// runs on its parent's node and working copy as a session of its own.
    #[serde(default)]
    pub parent_id: Option<String>,
    /// The tree root's session id; a root session owns itself. Every session
    /// in one tree shares this id, which is how list and metering views group
    /// them. A missing owner on the wire means the session predates the tree.
    #[serde(default)]
    pub owner_id: String,
    pub permission: Permission,
    /// The persona's allowed-tools spec, resolved onto the session at
    /// creation: `"*"` for every canonical tool, or a list of tool names.
    #[serde(default = "default_allowed_tools")]
    pub allowed_tools: String,
    /// The MCP servers the session may borrow, as a comma-separated list of
    /// enabled server names. Empty means none.
    #[serde(default)]
    pub mcp_servers: String,
    pub state: SessionState,
    /// Why the session was last interrupted: by the user, or by a crash.
    /// Recorded when the session becomes interrupted and kept when it later
    /// resumes, so stop semantics can still tell a user-requested halt from
    /// a crash. The next interruption replaces it. None for a session that
    /// has never been interrupted.
    #[serde(default)]
    pub interrupt_cause: Option<InterruptCause>,
    pub created_at_secs: i64,
    pub prompt: Option<String>,
    /// The model's short description of the session: what it is for and what
    /// it is doing now. The loop writes it when the session goes idle. It is
    /// a field of the session, never a transcript message.
    #[serde(default)]
    pub summary: Option<String>,
}

impl Session {
    /// The conversation the session belongs to: its tree root's id. A
    /// session stored before trees had an owner is its own conversation.
    pub fn conversation_id(&self) -> &str {
        if self.owner_id.is_empty() {
            &self.id
        } else {
            &self.owner_id
        }
    }
}

/// What a session is doing, served beside it in the session list so a client
/// can draw the session without opening its stream.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SessionOverview {
    /// The summed cost of the session's model calls whose cost is known.
    #[serde(default)]
    pub cost: f64,
    /// How many of the session's model calls have no cost, because their
    /// team model has no prices.
    #[serde(default)]
    pub unknown_cost_calls: u64,
    /// The session's newest loop activity.
    #[serde(default)]
    pub activity: Option<ActivityAt>,
    /// Whether the session's newest message is a question with no answer.
    #[serde(default)]
    pub asking: bool,
    /// The session's task list, counted by status.
    #[serde(default)]
    pub tasks: TaskCounts,
    /// When the session's newest loop activity other than a dropped wake
    /// happened, in unix milliseconds. A dropped wake did no work, and a
    /// restart drops one for every stopped session.
    #[serde(default)]
    pub active_at_ms: Option<u64>,
}

/// The summed cost of some model calls whose cost is known, and how many
/// of the calls have no cost.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ModelCost {
    pub cost: f64,
    pub unknown_cost_calls: u64,
}

/// One loop activity and when the loop recorded it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ActivityAt {
    pub at_ms: u64,
    #[serde(flatten)]
    pub phase: ActivityPhase,
}

/// A task list counted by status.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TaskCounts {
    pub total: usize,
    pub done: usize,
    pub in_progress: usize,
}

/// A session as the session list serves it: the row, then its overview.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SessionView {
    #[serde(flatten)]
    pub session: Session,
    #[serde(flatten)]
    pub overview: SessionOverview,
}

fn default_allowed_tools() -> String {
    ALL_TOOLS.into()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
}

impl SessionState {
    /// The state's wire-format name: what the store holds, what the events
    /// carry, and what both clients show.
    pub fn as_str(&self) -> &'static str {
        match self {
            SessionState::Creating => "creating",
            SessionState::Running => "running",
            SessionState::WaitingForInput => "waiting_for_input",
            SessionState::Interrupted => "interrupted",
            SessionState::Stopped => "stopped",
        }
    }
}

impl Role {
    /// The role's wire-format name.
    pub fn as_str(&self) -> &'static str {
        match self {
            Role::User => "user",
            Role::Assistant => "assistant",
        }
    }
}

/// One piece of a turn's transcript. A message carries exactly one block, so
/// tool calls, results, questions and text all append as separate messages.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Block {
    Text {
        text: String,
    },
    ToolCall {
        id: String,
        name: String,
        args: Value,
        /// True when an earlier call from the same completion precedes this
        /// one. The loop records each call just before it runs, so a
        /// completion's calls sit apart, each followed by its result, and
        /// nothing else in the transcript says where one completion ends and
        /// the next begins. Serialization reads this to send a completion back
        /// as the one assistant message the model wrote. Skipped when false,
        /// so a completion's first call serializes byte-identically to the
        /// transcript format before the flag; a call stored before the flag
        /// reads as false.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        continues_completion: bool,
    },
    ToolResult {
        id: String,
        name: String,
        is_error: bool,
        content: Value,
    },
    /// A question the session asked, with its answers once given.
    Ask(Ask),
    Summary {
        text: String,
    },
    /// How full the context was when a completion finished: that completion's
    /// input tokens, the window the loop measures them against, and the count
    /// that fires the next compaction. The loop appends one once the count
    /// reaches half the window, so the model can see how full it is — and so can
    /// the reader — and decide to compact, clear, or write something down before
    /// it loses it. It is a message and not an activity because the model has to
    /// read it: an activity reaches the reader alone.
    ContextSize {
        /// The last completion's reported input tokens.
        tokens: u64,
        /// The context window those tokens are measured against.
        window: u64,
        /// The input-token count at which the loop compacts the thread.
        compact_at: u64,
    },
    /// The record of a context clear: the session discarded the thread above
    /// this point and continued from `instructions`. The row is durable and
    /// visible, and the loop archives it with the history it closes, so the
    /// model's next window starts after it while the reader's transcript keeps
    /// everything. An empty `instructions` is the reader's clear: no prompt was
    /// written, and the session waits for the reader's next message.
    ContextCleared {
        /// Why the session cleared its context, in the words it gave. The
        /// reason is required: a clear must say what it is for.
        reason: String,
        /// The prompt the session continues from: the first row of its next
        /// window, and the task it picks the work up with. Empty when the
        /// reader cleared the context: nothing was written for the session to
        /// answer, and the reader's next message starts the new thread.
        instructions: String,
    },
    /// The model's thinking for one completion, when the provider streams it
    /// apart from the reply. It is kept because a thinking model may require
    /// it back: DeepSeek rejects a request whose in-flight turn does not
    /// replay the reasoning that produced its assistant messages.
    Reasoning {
        text: String,
    },
    /// One authored event a child session wrote into its parent's thread: a
    /// completion report, a question, or a failure notice, attributed by
    /// session id. The child's own transcript stays on the child session.
    ChildEvent {
        child_id: String,
        /// Report, ask, or failure. The outer enum already uses `kind` as its
        /// serde tag, so this field is renamed on the wire.
        #[serde(rename = "event_kind")]
        kind: ChildEventKind,
        text: String,
        /// The origin leaf of an ask event: the session whose own question the
        /// event carries — the authoring session itself when it asked its own
        /// question, or the origin leaf of the question it re-raised when it
        /// surfaced a child's question upward. The authoring loop stamps it
        /// mechanically; the model never supplies it. Reports and failures
        /// carry no question, so the field is None there. A parent binds a
        /// surfaced question to this preserved leaf, so the answer routes to
        /// the true origin no matter how the raise chain interleaves. Skipped
        /// when None, so a report or failure serializes byte-identically to
        /// the pre-origin transcript format.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<String>,
    },
}

/// What a child session authored to its parent: a completion report, a
/// question the parent answers, denies, or passes up (ask gating, S6), or a
/// failure notice (crash reporting, S8). The event channel carries all three
/// from the start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChildEventKind {
    /// The child ended its turn without an ask: its final words, reporting
    /// what it did.
    Report,
    /// The child asked its parent a question.
    Ask,
    /// The child's turn failed; the parent decides what to do with it.
    Failure,
}

impl ChildEventKind {
    /// The kind's wire-format name, which reads as the verb in transcript
    /// renderings.
    pub fn as_str(&self) -> &'static str {
        match self {
            ChildEventKind::Report => "report",
            ChildEventKind::Ask => "ask",
            ChildEventKind::Failure => "failure",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Message {
    pub role: Role,
    pub block: Block,
}

/// A durable event with its `seq`: the body of an `event` frame of a
/// session's events, and one event of a history page.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EventFrame {
    pub seq: i64,
    pub event: Event,
}

/// Live output the session's loop broadcast, which the store does not keep.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LiveDelta {
    pub text: String,
}

/// Where a tail replay starts: `before` is the `seq` of its first event, and
/// `more` says whether the session has older events to ask for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HistoryMarker {
    pub before: Option<i64>,
    pub more: bool,
}

/// One frame of a session's events. `event` is the frame's SSE `event:`
/// field, and `data` its JSON body.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum SessionEventsFrame {
    /// A durable event. Its `seq` is also the frame's SSE id.
    Event(EventFrame),
    Delta(LiveDelta),
    History(HistoryMarker),
}

impl SessionEventsFrame {
    /// The frame's SSE `event:` field.
    pub fn name(&self) -> &'static str {
        match self {
            SessionEventsFrame::Event(_) => "event",
            SessionEventsFrame::Delta(_) => "delta",
            SessionEventsFrame::History(_) => "history",
        }
    }

    /// The frame named `event` with the JSON body `data`. None for a name
    /// this crate does not know, or a body that does not parse.
    pub fn parse(event: &str, data: &str) -> Option<SessionEventsFrame> {
        Some(match event {
            "event" => SessionEventsFrame::Event(frame_body(data)?),
            "delta" => SessionEventsFrame::Delta(frame_body(data)?),
            "history" => SessionEventsFrame::History(frame_body(data)?),
            _ => return None,
        })
    }
}

/// Durable events replayed over SSE. `Delta` is not part of this enum; text
/// streaming is delivered live only and is not stored.
///
/// Every variant carries `at_ms` in unix milliseconds UTC: the moment the
/// store appended the event, or, for `Activity`, the phase transition the
/// loop recorded. It is optional because events stored before the stamp
/// existed carry no such field; serde reads a missing stamp as `None`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    Message {
        at_ms: Option<u64>,
        message: Message,
    },
    State {
        at_ms: Option<u64>,
        state: SessionState,
        /// Why the session was interrupted, on the event that interrupts it.
        /// None on every other state change: the session row keeps the cause
        /// it last recorded.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        interrupt_cause: Option<InterruptCause>,
    },
    Permission {
        at_ms: Option<u64>,
        permission: Permission,
    },
    Persona {
        at_ms: Option<u64>,
        persona: String,
    },
    ModelCall {
        at_ms: Option<u64>,
        /// The slot the call was made for. Events from before `0006_team_models.sql`,
        /// imported ones too, hold the provider's model name instead.
        model: String,
        provider: String,
        // "completion" or "compaction"; renamed away from the enum's own
        // "kind" tag, which serde forbids on a field.
        #[serde(rename = "call_kind")]
        kind: String,
        input_tokens: Option<u64>,
        /// How many of `input_tokens` the provider read from its prompt
        /// cache. `None` when the provider did not report it, and on events
        /// stored before the count was recorded.
        #[serde(default)]
        cached_input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        cost: Option<f64>,
    },
    /// A phase transition of the agent loop, stamped with `at_ms` so a client
    /// can order the session's history. The loop emits one per change; no
    /// phase carries token or cost counts, which stay on `ModelCall`.
    Activity {
        // The phase's fields flatten in beside `at_ms`, so no phase field may
        // be named `at_ms`: it would collide with the timestamp.
        at_ms: u64,
        #[serde(flatten)]
        phase: ActivityPhase,
    },
    /// The root session's task list, as `todowrite` last replaced it. Each
    /// item is the call's own object: `id`, `content`, `status`, and the
    /// optional `kind` and `owner`.
    Todos {
        at_ms: Option<u64>,
        items: Vec<Value>,
    },
    /// A note the loop recorded for the user: something it handled that the
    /// user should see, such as a selected MCP server being unavailable.
    Warning {
        text: String,
    },
    /// A failure the loop reported to the user. `code` names the failure for
    /// a client to branch on, as an API error's code does: a turn that could
    /// not call the model because the team has not mapped its slot has
    /// `model_not_set_up`.
    Error {
        at_ms: Option<u64>,
        code: String,
        text: String,
    },
    /// A decision recorded or changed: the whole record as it stands now.
    Decision {
        at_ms: Option<u64>,
        decision: Decision,
    },
}

impl Event {
    /// The event's stamp: the moment the store appended it, in unix
    /// milliseconds UTC. `None` when the payload carries no stamp: every
    /// event written before the store stamped them, and `Warning`, which
    /// carries no stamp field.
    pub fn at_ms(&self) -> Option<u64> {
        match self {
            Event::Message { at_ms, .. }
            | Event::State { at_ms, .. }
            | Event::Permission { at_ms, .. }
            | Event::Persona { at_ms, .. }
            | Event::ModelCall { at_ms, .. }
            | Event::Todos { at_ms, .. }
            | Event::Error { at_ms, .. }
            | Event::Decision { at_ms, .. } => *at_ms,
            Event::Activity { at_ms, .. } => Some(*at_ms),
            Event::Warning { .. } => None,
        }
    }
}

/// The phase of the agent loop an `Event::Activity` records. Each variant
/// carries the phase's detail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum ActivityPhase {
    WakeStarted,
    WakeDropped {
        reason: String,
    },
    RequestSent {
        model: String,
        provider: String,
    },
    FirstToken {
        latency_ms: u64,
    },
    ResponseComplete {
        stop_reason: String,
    },
    ToolStarted {
        name: String,
        /// What the call works on, read from its arguments: the path a file
        /// tool reads or writes, the first line of a shell command, a search
        /// pattern, a URL, a skill, a persona to spawn, or a child to message.
        /// A client says "editing winsw.ts" from the event alone. Skipped when
        /// None, so a call with no target serializes as it did before.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
    },
    ToolFinished {
        name: String,
        ok: bool,
        elapsed_ms: u64,
    },
    EmptyRetry {
        attempt: u32,
        limit: u32,
        reason: String,
    },
    CompactionStarted {
        input_tokens: u64,
    },
    CompactionFinished {
        retired_messages: usize,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ask::Question;
    use crate::ask::QuestionOption;

    #[test]
    fn a_session_events_frame_is_its_name_and_its_body() {
        let frames = [
            SessionEventsFrame::Event(EventFrame {
                seq: 3,
                event: Event::State {
                    at_ms: None,
                    state: SessionState::Running,
                    interrupt_cause: None,
                },
            }),
            SessionEventsFrame::Delta(LiveDelta { text: "he".into() }),
            SessionEventsFrame::History(HistoryMarker {
                before: Some(3),
                more: true,
            }),
        ];
        for frame in frames {
            let value = serde_json::to_value(&frame).unwrap();
            assert_eq!(value["event"], frame.name());
            let parsed = SessionEventsFrame::parse(frame.name(), &value["data"].to_string());
            assert_eq!(
                serde_json::to_value(parsed.unwrap()).unwrap(),
                value,
                "{} reads back",
                frame.name()
            );
        }
        assert!(SessionEventsFrame::parse("later", "{}").is_none());
    }

    #[test]
    fn a_tool_start_without_a_target_serializes_as_it_did_before_targets() {
        let phase = ActivityPhase::ToolStarted {
            name: "ask".into(),
            target: None,
        };
        assert_eq!(
            serde_json::to_value(&phase).unwrap(),
            serde_json::json!({ "phase": "tool_started", "name": "ask" })
        );
        let old: ActivityPhase =
            serde_json::from_value(serde_json::json!({ "phase": "tool_started", "name": "ask" }))
                .unwrap();
        assert_eq!(old, phase, "a stored start with no target reads back");
    }

    #[test]
    fn permission_parses_and_serializes_snake_case() {
        let read_only: Permission = serde_json::from_str("\"read_only\"").unwrap();
        let read_write: Permission = serde_json::from_str("\"read_write\"").unwrap();
        assert_eq!(read_only, Permission::ReadOnly);
        assert_eq!(read_write, Permission::ReadWrite);

        assert_eq!(serde_json::to_string(&read_only).unwrap(), "\"read_only\"");
        assert_eq!(
            serde_json::to_string(&read_write).unwrap(),
            "\"read_write\""
        );
    }

    #[test]
    fn session_state_parses_and_serializes_snake_case() {
        let cases = [
            ("creating", SessionState::Creating),
            ("running", SessionState::Running),
            ("waiting_for_input", SessionState::WaitingForInput),
            ("interrupted", SessionState::Interrupted),
            ("stopped", SessionState::Stopped),
        ];
        for (name, state) in cases {
            let parsed: SessionState = serde_json::from_str(&format!("\"{name}\"")).unwrap();
            assert_eq!(parsed, state);
            assert_eq!(
                serde_json::to_string(&state).unwrap(),
                format!("\"{name}\"")
            );
        }
    }

    #[test]
    fn interrupt_cause_parses_and_serializes_snake_case() {
        let user: InterruptCause = serde_json::from_str("\"user\"").unwrap();
        let crash: InterruptCause = serde_json::from_str("\"crash\"").unwrap();
        assert_eq!(user, InterruptCause::User);
        assert_eq!(crash, InterruptCause::Crash);
        assert_eq!(serde_json::to_string(&user).unwrap(), "\"user\"");
        assert_eq!(serde_json::to_string(&crash).unwrap(), "\"crash\"");
    }

    #[test]
    fn role_parses_and_serializes_snake_case() {
        let user: Role = serde_json::from_str("\"user\"").unwrap();
        let assistant: Role = serde_json::from_str("\"assistant\"").unwrap();
        assert_eq!(user, Role::User);
        assert_eq!(assistant, Role::Assistant);
        assert_eq!(serde_json::to_string(&assistant).unwrap(), "\"assistant\"");
        assert_eq!(assistant.as_str(), "assistant");
        assert_eq!(user.as_str(), "user");
    }

    fn assert_round_trips<T>(value: &T)
    where
        T: serde::Serialize + serde::de::DeserializeOwned,
    {
        let json = serde_json::to_value(value).unwrap();
        let decoded: T = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(serde_json::to_value(&decoded).unwrap(), json);
    }

    fn message(block: Block) -> Message {
        Message {
            role: Role::Assistant,
            block,
        }
    }

    #[test]
    fn block_round_trips_every_variant() {
        for block in [
            Block::Text {
                text: "hello".into(),
            },
            Block::ToolCall {
                id: "call-1".into(),
                name: "file_read".into(),
                args: serde_json::json!({"path": "src/main.rs"}),
                continues_completion: true,
            },
            Block::ToolResult {
                id: "call-1".into(),
                name: "file_read".into(),
                is_error: false,
                content: serde_json::json!({"text": "fn main() {}"}),
            },
            Block::Ask(Ask::new(vec![Question {
                message: "continue?".into(),
                options: vec![],
            }])),
            Block::Summary {
                text: "summarized".into(),
            },
            Block::ChildEvent {
                child_id: "child-1".into(),
                kind: ChildEventKind::Report,
                text: "finished the change".into(),
                origin: None,
            },
        ] {
            assert_round_trips(&block);
        }
    }

    #[test]
    fn child_event_kind_round_trips_and_parses_snake_case() {
        for kind in [
            ChildEventKind::Report,
            ChildEventKind::Ask,
            ChildEventKind::Failure,
        ] {
            assert_round_trips(&kind);
        }
        let report: ChildEventKind = serde_json::from_str("\"report\"").unwrap();
        let ask: ChildEventKind = serde_json::from_str("\"ask\"").unwrap();
        let failure: ChildEventKind = serde_json::from_str("\"failure\"").unwrap();
        assert_eq!(report, ChildEventKind::Report);
        assert_eq!(ask, ChildEventKind::Ask);
        assert_eq!(failure, ChildEventKind::Failure);
        assert_eq!(
            serde_json::to_string(&ChildEventKind::Ask).unwrap(),
            "\"ask\""
        );
    }

    #[test]
    fn ask_block_round_trips_with_an_answer() {
        let block = Block::Ask(Ask {
            child_id: Some("child-1".into()),
            answer: Some("yes".into()),
            answers: vec!["yes".into()],
            origin: Some("leaf-1".into()),
            ..Ask::new(vec![Question {
                message: "continue?".into(),
                options: vec![],
            }])
        });
        assert_round_trips(&block);
    }

    #[test]
    fn an_ask_without_a_child_id_field_parses_as_unbound() {
        // Asks written before the binding existed carry no child_id; they
        // parse as an unbound question, so stored transcripts stay readable.
        let ask: Block = serde_json::from_str(
            r#"{"kind":"ask","message":"continue?","options":[],"answer":null}"#,
        )
        .unwrap();
        let Block::Ask(Ask {
            child_id, origin, ..
        }) = &ask
        else {
            panic!("expected an ask block");
        };
        assert!(child_id.is_none());
        assert!(origin.is_none());
    }

    #[test]
    fn an_ask_stored_with_one_message_and_plain_options_reads_as_one_question() {
        let ask: Block = serde_json::from_str(
            r#"{"kind":"ask","message":"continue?","options":["yes","no"],"answer":"yes"}"#,
        )
        .unwrap();
        let Block::Ask(ask) = ask else {
            panic!("expected an ask block");
        };
        let label = |label: &str| QuestionOption {
            label: label.into(),
            detail: None,
            recommended: false,
        };
        assert_eq!(
            ask.questions,
            vec![Question {
                message: "continue?".into(),
                options: vec![label("yes"), label("no")],
            }]
        );
        assert_eq!(ask.answer.as_deref(), Some("yes"));
    }

    #[test]
    fn an_unbound_ask_serializes_without_a_child_id_field() {
        // Asks written before the binding existed carry no child_id; an
        // unbound ask must serialize byte-identically, so a transcript the
        // current build writes stays indistinguishable from a pre-binding one.
        let json = serde_json::to_value(Block::Ask(Ask::new(vec![Question {
            message: "continue?".into(),
            options: vec![],
        }])))
        .unwrap();
        assert_eq!(json["kind"], "ask");
        assert_eq!(json["answer"], serde_json::Value::Null);
        assert!(
            json.get("child_id").is_none(),
            "an unbound ask carries no child_id field: {json}"
        );

        let json = serde_json::to_value(Block::Ask(Ask {
            child_id: Some("child-1".into()),
            ..Ask::new(vec![Question {
                message: "may I push?".into(),
                options: vec![],
            }])
        }))
        .unwrap();
        assert_eq!(json["kind"], "ask");
        assert_eq!(json["child_id"], "child-1");
    }

    #[test]
    fn a_tool_call_stored_before_the_completion_flag_reads_as_a_first_call() {
        let block: Block = serde_json::from_value(serde_json::json!({
            "kind": "tool_call",
            "id": "call-1",
            "name": "shell",
            "args": {"command": "ls"},
        }))
        .unwrap();
        assert!(matches!(
            block,
            Block::ToolCall {
                continues_completion: false,
                ..
            }
        ));
    }

    #[test]
    fn block_uses_snake_case_kind_tags() {
        let json = serde_json::to_value(Block::ToolCall {
            id: "call-1".into(),
            name: "shell".into(),
            args: serde_json::json!({"command": "ls"}),
            continues_completion: false,
        })
        .unwrap();
        assert_eq!(json["kind"], "tool_call");
        assert!(
            json.get("continues_completion").is_none(),
            "a completion's first call omits the flag"
        );

        let json = serde_json::to_value(Block::Ask(Ask {
            child_id: Some("child-1".into()),
            ..Ask::new(vec![Question {
                message: "continue?".into(),
                options: vec![],
            }])
        }))
        .unwrap();
        assert_eq!(json["kind"], "ask");
        assert_eq!(json["child_id"], "child-1");

        let json = serde_json::to_value(Block::ChildEvent {
            child_id: "child-1".into(),
            kind: ChildEventKind::Report,
            text: "done".into(),
            origin: None,
        })
        .unwrap();
        assert_eq!(json["kind"], "child_event");
        assert_eq!(json["child_id"], "child-1");
        assert_eq!(json["event_kind"], "report");
        assert_eq!(json["text"], "done");
        assert!(json.get("origin").is_none(), "a report carries no origin");
    }

    #[test]
    fn event_round_trips_every_variant() {
        let mut events = vec![
            Event::Message {
                at_ms: Some(1_700_000_000_000),
                message: message(Block::Text {
                    text: "hello".into(),
                }),
            },
            Event::State {
                at_ms: Some(1_700_000_000_000),
                state: SessionState::WaitingForInput,
                interrupt_cause: None,
            },
            Event::Permission {
                at_ms: Some(1_700_000_000_000),
                permission: Permission::ReadWrite,
            },
            Event::Persona {
                at_ms: Some(1_700_000_000_000),
                persona: "reviewer".into(),
            },
            Event::ModelCall {
                at_ms: Some(1_700_000_000_000),
                model: "claude".into(),
                provider: "anthropic".into(),
                kind: "completion".into(),
                input_tokens: Some(100),
                cached_input_tokens: None,
                output_tokens: Some(50),
                cost: Some(0.001),
            },
            Event::Warning {
                text: "MCP server srv-a is unavailable".into(),
            },
        ];
        for phase in [
            ActivityPhase::WakeStarted,
            ActivityPhase::WakeDropped {
                reason: "blocked".into(),
            },
            ActivityPhase::RequestSent {
                model: "claude".into(),
                provider: "anthropic".into(),
            },
            ActivityPhase::FirstToken { latency_ms: 120 },
            ActivityPhase::ResponseComplete {
                stop_reason: "stop_response".into(),
            },
            ActivityPhase::ToolStarted {
                name: "shell".into(),
                target: None,
            },
            ActivityPhase::ToolStarted {
                name: "edit".into(),
                target: Some("src/main.rs".into()),
            },
            ActivityPhase::ToolFinished {
                name: "shell".into(),
                ok: true,
                elapsed_ms: 42,
            },
            ActivityPhase::EmptyRetry {
                attempt: 1,
                limit: 3,
                reason: "stop_response".into(),
            },
            ActivityPhase::CompactionStarted {
                input_tokens: 950_000,
            },
            ActivityPhase::CompactionFinished {
                retired_messages: 12,
            },
        ] {
            events.push(Event::Activity {
                at_ms: 1_700_000_000_000,
                phase,
            });
        }
        for event in events {
            assert_round_trips(&event);
        }
    }

    #[test]
    fn event_uses_snake_case_kind_tags() {
        let json = serde_json::to_value(Event::State {
            at_ms: Some(1_700_000_000_000),
            state: SessionState::Running,
            interrupt_cause: None,
        })
        .unwrap();
        assert_eq!(json["kind"], "state");
        assert_eq!(json["state"], "running");
        assert_eq!(json["at_ms"], 1_700_000_000_000_i64);

        let json = serde_json::to_value(Event::Permission {
            at_ms: Some(1_700_000_000_000),
            permission: Permission::ReadWrite,
        })
        .unwrap();
        assert_eq!(json["kind"], "permission");
        assert_eq!(json["permission"], "read_write");

        let json = serde_json::to_value(Event::Persona {
            at_ms: Some(1_700_000_000_000),
            persona: "reviewer".into(),
        })
        .unwrap();
        assert_eq!(json["kind"], "persona");
        assert_eq!(json["persona"], "reviewer");

        let json = serde_json::to_value(Event::ModelCall {
            at_ms: Some(1_700_000_000_000),
            model: "claude".into(),
            provider: "anthropic".into(),
            kind: "completion".into(),
            input_tokens: None,
            cached_input_tokens: None,
            output_tokens: None,
            cost: None,
        })
        .unwrap();
        assert_eq!(json["kind"], "model_call");
        assert_eq!(json["call_kind"], "completion");
        assert_eq!(json["input_tokens"], serde_json::Value::Null);

        let json = serde_json::to_value(Event::Activity {
            at_ms: 1_700_000_000_000,
            phase: ActivityPhase::ToolFinished {
                name: "shell".into(),
                ok: false,
                elapsed_ms: 7,
            },
        })
        .unwrap();
        assert_eq!(json["kind"], "activity");
        assert_eq!(json["at_ms"], 1_700_000_000_000_i64);
        assert_eq!(json["phase"], "tool_finished");
        assert_eq!(json["name"], "shell");
        assert_eq!(json["ok"], false);
        assert_eq!(json["elapsed_ms"], 7);

        let json = serde_json::to_value(Event::Warning {
            text: "MCP server srv-a is unavailable".into(),
        })
        .unwrap();
        assert_eq!(json["kind"], "warning");
        assert_eq!(json["text"], "MCP server srv-a is unavailable");
    }

    #[test]
    fn at_ms_reports_the_stamp_of_every_variant() {
        let events = [
            Event::Message {
                at_ms: Some(1_700_000_000_001),
                message: message(Block::Text { text: "hi".into() }),
            },
            Event::State {
                at_ms: Some(1_700_000_000_002),
                state: SessionState::Running,
                interrupt_cause: None,
            },
            Event::Permission {
                at_ms: Some(1_700_000_000_003),
                permission: Permission::ReadOnly,
            },
            Event::Persona {
                at_ms: Some(1_700_000_000_004),
                persona: "reviewer".into(),
            },
            Event::ModelCall {
                at_ms: Some(1_700_000_000_005),
                model: "claude".into(),
                provider: "anthropic".into(),
                kind: "completion".into(),
                input_tokens: None,
                cached_input_tokens: None,
                output_tokens: None,
                cost: None,
            },
            Event::Activity {
                at_ms: 1_700_000_000_006,
                phase: ActivityPhase::WakeStarted,
            },
        ];
        for (index, event) in events.into_iter().enumerate() {
            assert_eq!(
                event.at_ms(),
                Some(1_700_000_000_001 + index as u64),
                "for {event:?}"
            );
        }
    }

    #[test]
    fn an_event_without_a_stamp_field_parses_as_unstamped() {
        // Events appended before the store stamped them carry no at_ms, so a
        // stored payload must keep parsing after the field is added.
        for payload in [
            r#"{"kind":"state","state":"running"}"#,
            r#"{"kind":"permission","permission":"read_write"}"#,
            r#"{"kind":"persona","persona":"reviewer"}"#,
            r#"{"kind":"model_call","call_kind":"completion","model":"claude","provider":"anthropic","input_tokens":null,"output_tokens":null,"cost":null}"#,
            r#"{"kind":"message","message":{"role":"assistant","block":{"kind":"text","text":"hi"}}}"#,
        ] {
            let event: Event = serde_json::from_str(payload).unwrap();
            assert_eq!(event.at_ms(), None, "for {payload}");
        }
    }

    #[test]
    fn message_round_trips() {
        assert_round_trips(&message(Block::Summary {
            text: "done".into(),
        }));
    }

    #[test]
    fn session_round_trips_persona_and_allowed_tools() {
        let session = Session {
            id: "s1".into(),
            node: "n1".into(),
            repo_url: None,
            git_ref: None,
            dir: "/work".into(),
            model: "main".into(),
            persona: Some("reviewer".into()),
            parent_id: Some("root-1".into()),
            owner_id: "root-1".into(),
            permission: Permission::ReadOnly,
            allowed_tools: "file_read, git".into(),
            mcp_servers: "srv-a,srv-b".into(),
            state: SessionState::Interrupted,
            interrupt_cause: Some(InterruptCause::User),
            created_at_secs: 1_700_000_000,
            prompt: None,
            summary: Some("port the harness contract".into()),
        };
        assert_round_trips(&session);
    }

    #[test]
    fn session_without_persona_or_allowed_tools_defaults() {
        let session: Session = serde_json::from_value(serde_json::json!({
            "id": "s1",
            "node": "n1",
            "repo_url": null,
            "git_ref": null,
            "dir": "/work",
            "model": "main",
            "permission": "read_write",
            "state": "waiting_for_input",
            "created_at_secs": 1_700_000_000,
            "prompt": null,
        }))
        .unwrap();
        assert_eq!(session.persona, None);
        assert_eq!(session.allowed_tools, "*");
        assert_eq!(session.mcp_servers, "");
        // A session without tree fields predates children, so it is a root.
        assert_eq!(session.parent_id, None);
        assert_eq!(session.owner_id, "");
        assert_eq!(session.interrupt_cause, None);
        assert_eq!(session.summary, None);
    }

    #[test]
    fn a_child_session_round_trips_its_tree_fields() {
        let session = Session {
            id: "child-1".into(),
            node: "n1".into(),
            repo_url: None,
            git_ref: None,
            dir: "/work".into(),
            model: "cheap".into(),
            persona: Some("reviewer".into()),
            parent_id: Some("root-1".into()),
            owner_id: "root-1".into(),
            permission: Permission::ReadOnly,
            allowed_tools: "file_read, grep".into(),
            mcp_servers: "".into(),
            state: SessionState::Running,
            interrupt_cause: None,
            created_at_secs: 1_700_000_000,
            prompt: Some("review the change".into()),
            summary: None,
        };
        assert_round_trips(&session);
    }
}
