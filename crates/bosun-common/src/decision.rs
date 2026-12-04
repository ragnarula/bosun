//! A key decision in a session tree, kept as a record the reader can keep or
//! change: one an agent made alone with the `decide` tool, or one the reader
//! made by answering a question.

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use thiserror::Error;

use crate::session::ACTION_NUDGE;
use crate::session::Block;
use crate::session::Message;
use crate::session::Role;
use crate::tool::parse_allowed_tools;

/// The longest title a decision may have, in characters.
pub const MAX_TITLE_CHARS: usize = 200;

/// The longest reason a decision may give, in characters.
pub const MAX_WHY_CHARS: usize = 4000;

/// The most options considered, and the most files, one decision may name.
pub const MAX_DECISION_ENTRIES: usize = 20;

/// The longest option or file path a decision may name, in characters.
pub const MAX_ENTRY_CHARS: usize = 500;

/// The most decisions of one tree a client receives, newest first.
pub const MAX_TREE_DECISIONS: usize = 500;

/// Who made a decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DecisionMade {
    /// An agent made it with the `decide` tool, without asking the reader.
    Alone,
    /// The reader made it by answering a question.
    WithReader,
}

impl DecisionMade {
    pub fn as_str(self) -> &'static str {
        match self {
            DecisionMade::Alone => "alone",
            DecisionMade::WithReader => "with_reader",
        }
    }
}

/// What the reader did with a decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DecisionState {
    /// Made alone and not yet reviewed.
    Open,
    /// The reader kept it. A decision made with the reader starts kept.
    Kept,
    /// The reader asked the root to change it.
    Changed,
}

impl DecisionState {
    pub fn as_str(self) -> &'static str {
        match self {
            DecisionState::Open => "open",
            DecisionState::Kept => "kept",
            DecisionState::Changed => "changed",
        }
    }

    /// Whether the reader may move a decision from this state to `to`. Open
    /// becomes kept or changed, and kept becomes changed. A changed decision
    /// stays changed.
    pub fn can_become(self, to: DecisionState) -> bool {
        matches!(
            (self, to),
            (DecisionState::Open, DecisionState::Kept)
                | (DecisionState::Open, DecisionState::Changed)
                | (DecisionState::Kept, DecisionState::Changed)
        )
    }
}

impl std::fmt::Display for DecisionState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What the reader can do with a decision now, from its state, so a client
/// draws the actions without rules of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DecisionMoves {
    /// An agent made it alone and the reader has not kept or changed it.
    pub needs_reader: bool,
    pub can_keep: bool,
    pub can_change: bool,
}

impl DecisionMoves {
    pub fn of(made: DecisionMade, state: DecisionState) -> Self {
        DecisionMoves {
            needs_reader: made == DecisionMade::Alone && state == DecisionState::Open,
            can_keep: state.can_become(DecisionState::Kept),
            can_change: state.can_become(DecisionState::Changed),
        }
    }
}

/// One decision of a session tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Decision {
    pub id: i64,
    /// The root of the tree the decision belongs to.
    pub root_id: String,
    /// The session that made the decision with `decide`, or the session
    /// whose ask block the reader answered.
    pub session_id: String,
    pub title: String,
    /// The agent's reason, or the reader's answer.
    pub why: String,
    /// The other options the agent looked at, or the options the question
    /// offered.
    pub options_considered: Vec<String>,
    /// The files the decision changed.
    pub files: Vec<String>,
    pub made: DecisionMade,
    pub state: DecisionState,
    /// When the decision was recorded, in unix milliseconds.
    pub created_at_ms: u64,
    /// The session that holds the reader's chat about the decision, once
    /// the reader has written in it. Its crew stream carries the chat.
    #[serde(default)]
    pub chat_session_id: Option<String>,
    #[serde(flatten)]
    pub moves: DecisionMoves,
}

impl Decision {
    /// The decision moved to `state`, with the moves that state allows.
    pub fn in_state(self, state: DecisionState) -> Self {
        Decision {
            state,
            moves: DecisionMoves::of(self.made, state),
            ..self
        }
    }
}

/// A tree's decisions, newest first, with the counts a client shows.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TreeDecisions {
    /// At most `MAX_TREE_DECISIONS`, newest first.
    pub decisions: Vec<Decision>,
    /// The decisions that need the reader: made alone and still open.
    pub need_you: usize,
    /// The decisions that do not need the reader.
    pub settled: usize,
    /// The decisions agents made without the reader.
    pub made_alone: usize,
}

/// `decisions`, newest first, with their counts. A tree's card and its crew
/// both count with this function.
pub fn tree_decisions(mut decisions: Vec<Decision>) -> TreeDecisions {
    decisions.sort_by_key(|decision| std::cmp::Reverse(decision.id));
    decisions.truncate(MAX_TREE_DECISIONS);
    let need_you = decisions
        .iter()
        .filter(|decision| decision.moves.needs_reader)
        .count();
    TreeDecisions {
        need_you,
        settled: decisions.len() - need_you,
        made_alone: decisions
            .iter()
            .filter(|decision| decision.made == DecisionMade::Alone)
            .count(),
        decisions,
    }
}

/// A decision before the store gives it an id, a root and a time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewDecision {
    pub title: String,
    pub why: String,
    pub options_considered: Vec<String>,
    pub files: Vec<String>,
    pub made: DecisionMade,
}

/// Why the `decide` tool refused its arguments. The model reads the message.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum InvalidDecide {
    #[error("give a `title`: the decision in one line")]
    NoTitle,
    #[error("give `why`: the reason for the decision")]
    NoWhy,
    #[error("the title is longer than {MAX_TITLE_CHARS} characters")]
    TitleTooLong,
    #[error("`why` is longer than {MAX_WHY_CHARS} characters")]
    WhyTooLong,
    #[error(
        "name at most {MAX_DECISION_ENTRIES} entries in `{field}`, each non-empty and at most {MAX_ENTRY_CHARS} characters"
    )]
    BadList { field: &'static str },
    #[error("the arguments do not match the decide tool's schema: {0}")]
    Malformed(String),
}

#[derive(Deserialize)]
struct RawDecideArgs {
    #[serde(default)]
    title: String,
    #[serde(default)]
    why: String,
    #[serde(default)]
    options_considered: Vec<String>,
    #[serde(default)]
    files: Vec<String>,
}

/// Reads and checks the `decide` tool's arguments into a decision made alone.
pub fn parse_decide_args(args: &Value) -> Result<NewDecision, InvalidDecide> {
    let raw: RawDecideArgs = serde_json::from_value(args.clone())
        .map_err(|error| InvalidDecide::Malformed(error.to_string()))?;
    let title = raw.title.trim().to_string();
    let why = raw.why.trim().to_string();
    if title.is_empty() {
        return Err(InvalidDecide::NoTitle);
    }
    if why.is_empty() {
        return Err(InvalidDecide::NoWhy);
    }
    if title.chars().count() > MAX_TITLE_CHARS {
        return Err(InvalidDecide::TitleTooLong);
    }
    if why.chars().count() > MAX_WHY_CHARS {
        return Err(InvalidDecide::WhyTooLong);
    }
    Ok(NewDecision {
        title,
        why,
        options_considered: checked_list(raw.options_considered, "options_considered")?,
        files: checked_list(raw.files, "files")?,
        made: DecisionMade::Alone,
    })
}

fn checked_list(entries: Vec<String>, field: &'static str) -> Result<Vec<String>, InvalidDecide> {
    if entries.len() > MAX_DECISION_ENTRIES {
        return Err(InvalidDecide::BadList { field });
    }
    entries
        .into_iter()
        .map(|entry| {
            let entry = entry.trim().to_string();
            if entry.is_empty() || entry.chars().count() > MAX_ENTRY_CHARS {
                Err(InvalidDecide::BadList { field })
            } else {
                Ok(entry)
            }
        })
        .collect()
}

/// The most characters of a decision's chat the tree's root receives with a
/// change. The newest lines are kept.
pub const MAX_CHAT_CHARS: usize = 12_000;

/// The text the tree's root receives when the reader asks it to change
/// `decision`, with the text lines of the reader's chat about it, oldest
/// first, less the loop's nudges. An empty `chat` adds nothing.
pub fn change_message(decision: &Decision, instruction: &str, chat: &[Message]) -> String {
    let mut text = format!(
        "The reader asks you to change decision {} \"{}\": {}",
        decision.id, decision.title, instruction
    );
    let lines: Vec<String> = chat
        .iter()
        .filter_map(|message| match &message.block {
            // The reader did not write the loop's nudge.
            Block::Text { text } if text == ACTION_NUDGE => None,
            Block::Text { text } => Some(match message.role {
                Role::User => format!("Reader: {text}"),
                Role::Assistant => format!("Agent: {text}"),
            }),
            _ => None,
        })
        .collect();
    if lines.is_empty() {
        return text;
    }
    let mut kept = Vec::new();
    let mut chars = 0;
    for line in lines.iter().rev() {
        chars += line.chars().count();
        if chars > MAX_CHAT_CHARS {
            break;
        }
        kept.push(line.as_str());
    }
    kept.reverse();
    text.push_str(
        "\n\nThe reader first talked the decision over with the agent that made it, in a read-only chat:\n",
    );
    if kept.len() < lines.len() {
        text.push_str("\n(earlier lines left out)\n");
    }
    for line in kept {
        text.push('\n');
        text.push_str(line);
        text.push('\n');
    }
    text
}

/// The tools a chat about a decision may use: the ones that read and change
/// nothing, on the node or in the tree.
pub const DECISION_CHAT_TOOLS: &[&str] = &[
    "file_read",
    "grep",
    "glob",
    "history_read",
    "webfetch",
    "skill",
];

/// The allowed-tools value of a chat about a decision made by a session
/// whose allowed-tools value is `maker`: the chat's tools that the maker
/// was allowed too, so a chat never has a tool its maker lacked.
pub fn decision_chat_tools(maker: &str) -> String {
    // The maker's value ran its session, so it parses; one that does not
    // allows the chat nothing.
    let maker = parse_allowed_tools(maker).unwrap_or(Some(Vec::new()));
    DECISION_CHAT_TOOLS
        .iter()
        .copied()
        .filter(|name| {
            maker
                .as_ref()
                .is_none_or(|names| names.iter().any(|each| each == name))
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// The first row of a chat about `decision`, which the chat's model reads
/// and the reader does not see: what the chat is for and what it may do.
pub fn chat_instructions(decision: &Decision) -> String {
    let how = match decision.made {
        DecisionMade::Alone => "you recorded it with the `decide` tool",
        DecisionMade::WithReader => "the reader made it by answering your question",
    };
    let mut text = format!(
        "The reader opened a chat about decision {} \"{}\". Your thread stops where {how}; nothing after that point is here.\n\n\
         This chat is read-only. You can read files and the repository's history, but you cannot change files, start sessions, ask questions or record decisions, and nothing you write here reaches the rest of your session tree. Answer the reader's questions about the decision and why it was made. When the reader wants it changed, they ask the lead from the decision itself.\n\n\
         Why: {}",
        decision.id, decision.title, decision.why
    );
    if !decision.options_considered.is_empty() {
        text.push_str("\n\nOther options looked at:");
        for option in &decision.options_considered {
            text.push_str("\n- ");
            text.push_str(option);
        }
    }
    text
}

/// The rows of a decision maker's window that a chat about the decision
/// copies: the rows up to `at`, the newest row of the maker's thread when
/// the decision was recorded, and the results of the calls among them. A
/// call with no result there is left out, so the chat's thread holds only
/// complete exchanges. `None`, for a decision recorded before the row was
/// kept, cuts nothing.
pub fn chat_window(window: Vec<(i64, Message)>, at: Option<i64>) -> Vec<(i64, Message)> {
    let at = at.unwrap_or(i64::MAX);
    let calls: Vec<String> = window
        .iter()
        .filter(|(id, _)| *id <= at)
        .filter_map(|(_, message)| match &message.block {
            Block::ToolCall { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    let kept: Vec<(i64, Message)> = window
        .into_iter()
        .filter(|(id, message)| {
            *id <= at
                || matches!(&message.block, Block::ToolResult { id: call, .. } if calls.contains(call))
        })
        .collect();
    let answered: Vec<String> = kept
        .iter()
        .filter_map(|(_, message)| match &message.block {
            Block::ToolResult { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    kept.into_iter()
        .filter(|(_, message)| {
            !matches!(&message.block, Block::ToolCall { id, .. } if !answered.contains(id))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn decide_reads_a_title_a_reason_and_the_optional_lists() {
        let decision = parse_decide_args(&json!({
            "title": " Retry in the sender ",
            "why": "The receiver cannot tell a lost beat from a slow one.",
            "options_considered": ["retry in the receiver"],
            "files": ["node/health.rs"],
        }))
        .unwrap();
        assert_eq!(decision.title, "Retry in the sender");
        assert_eq!(decision.options_considered, ["retry in the receiver"]);
        assert_eq!(decision.files, ["node/health.rs"]);
        assert_eq!(decision.made, DecisionMade::Alone);

        let bare = parse_decide_args(&json!({"title": "t", "why": "w"})).unwrap();
        assert!(bare.options_considered.is_empty() && bare.files.is_empty());
    }

    #[test]
    fn decide_refuses_a_missing_or_long_title_or_reason() {
        let long = |n: usize| "x".repeat(n);
        let cases = [
            (json!({"why": "w"}), InvalidDecide::NoTitle),
            (json!({"title": "  ", "why": "w"}), InvalidDecide::NoTitle),
            (json!({"title": "t", "why": ""}), InvalidDecide::NoWhy),
            (
                json!({"title": long(MAX_TITLE_CHARS + 1), "why": "w"}),
                InvalidDecide::TitleTooLong,
            ),
            (
                json!({"title": "t", "why": long(MAX_WHY_CHARS + 1)}),
                InvalidDecide::WhyTooLong,
            ),
        ];
        for (args, expected) in cases {
            assert_eq!(parse_decide_args(&args), Err(expected), "{args}");
        }
        assert!(parse_decide_args(&json!({"title": long(MAX_TITLE_CHARS), "why": "w"})).is_ok());
    }

    #[test]
    fn decide_refuses_bad_lists_and_a_wrong_shape() {
        let many: Vec<String> = (0..=MAX_DECISION_ENTRIES).map(|i| i.to_string()).collect();
        assert_eq!(
            parse_decide_args(&json!({"title": "t", "why": "w", "files": many})),
            Err(InvalidDecide::BadList { field: "files" })
        );
        assert_eq!(
            parse_decide_args(&json!({"title": "t", "why": "w", "options_considered": [""]})),
            Err(InvalidDecide::BadList {
                field: "options_considered"
            })
        );
        assert!(matches!(
            parse_decide_args(&json!({"title": "t", "why": "w", "files": "a.rs"})),
            Err(InvalidDecide::Malformed(_))
        ));
    }

    #[test]
    fn an_open_decision_is_kept_or_changed_and_a_changed_one_stays() {
        use DecisionState::*;
        let allowed = [(Open, Kept), (Open, Changed), (Kept, Changed)];
        for from in [Open, Kept, Changed] {
            for to in [Open, Kept, Changed] {
                assert_eq!(
                    from.can_become(to),
                    allowed.contains(&(from, to)),
                    "{from} to {to}"
                );
            }
        }
    }

    #[test]
    fn the_moves_follow_the_state_and_only_an_open_decision_made_alone_needs_the_reader() {
        use DecisionMade::*;
        use DecisionState::*;
        let moves = |made, state| {
            let m = DecisionMoves::of(made, state);
            (m.needs_reader, m.can_keep, m.can_change)
        };
        assert_eq!(moves(Alone, Open), (true, true, true));
        assert_eq!(moves(Alone, Kept), (false, false, true));
        assert_eq!(moves(WithReader, Kept), (false, false, true));
        assert_eq!(moves(Alone, Changed), (false, false, false));
    }

    #[test]
    fn a_trees_decisions_are_newest_first_and_counted() {
        let decision = |id: i64, made, state| Decision {
            id,
            root_id: "r".into(),
            session_id: "r".into(),
            title: "t".into(),
            why: "w".into(),
            options_considered: Vec::new(),
            files: Vec::new(),
            made,
            state,
            created_at_ms: 0,
            chat_session_id: None,
            moves: DecisionMoves::of(made, state),
        };
        let tree = tree_decisions(vec![
            decision(1, DecisionMade::Alone, DecisionState::Open),
            decision(3, DecisionMade::WithReader, DecisionState::Kept),
            decision(2, DecisionMade::Alone, DecisionState::Kept),
        ]);
        let ids: Vec<i64> = tree.decisions.iter().map(|d| d.id).collect();
        assert_eq!(ids, [3, 2, 1]);
        assert_eq!((tree.need_you, tree.settled, tree.made_alone), (1, 2, 2));
    }

    fn sample(id: i64) -> Decision {
        Decision {
            id,
            root_id: "r".into(),
            session_id: "r".into(),
            title: "Retry in the sender".into(),
            why: "w".into(),
            options_considered: Vec::new(),
            files: Vec::new(),
            made: DecisionMade::Alone,
            state: DecisionState::Open,
            created_at_ms: 0,
            chat_session_id: None,
            moves: DecisionMoves::of(DecisionMade::Alone, DecisionState::Open),
        }
    }

    fn text(role: Role, text: &str) -> Message {
        Message {
            role,
            block: Block::Text { text: text.into() },
        }
    }

    #[test]
    fn a_change_names_the_decision_and_carries_the_chat() {
        let decision = sample(7);
        let change = change_message(&decision, "retry in the receiver", &[]);
        assert!(change.contains("decision 7") && change.contains("Retry in the sender"));
        assert!(
            change.ends_with("retry in the receiver"),
            "with no chat the instruction ends it"
        );

        let chat = [
            text(Role::User, "why not the receiver?"),
            Message {
                role: Role::Assistant,
                block: Block::ToolCall {
                    id: "c1".into(),
                    name: "file_read".into(),
                    args: json!({}),
                    continues_completion: false,
                },
            },
            text(Role::Assistant, "it cannot tell a lost beat"),
            text(Role::User, ACTION_NUDGE),
        ];
        let change = change_message(&decision, "retry in the receiver", &chat);
        let reader = change.find("Reader: why not the receiver?").unwrap();
        let agent = change.find("Agent: it cannot tell a lost beat").unwrap();
        assert!(reader < agent, "the chat keeps its order");
        assert!(!change.contains("file_read"), "only the text lines go");
        assert!(!change.contains("harness nudge"), "the reader's lines only");
    }

    #[test]
    fn a_long_chat_keeps_its_newest_lines() {
        let long = "x".repeat(MAX_CHAT_CHARS / 2);
        let chat = [
            text(Role::User, "first"),
            text(Role::Assistant, &long),
            text(Role::User, &long),
            text(Role::Assistant, "last"),
        ];
        let change = change_message(&sample(1), "do it", &chat);
        assert!(!change.contains("Reader: first"));
        assert!(change.contains("earlier lines left out"));
        assert!(change.contains("Agent: last"));
        assert!(change.chars().count() < MAX_CHAT_CHARS + 1000);
    }

    #[test]
    fn a_chat_has_the_reading_tools_its_maker_had() {
        assert_eq!(
            decision_chat_tools("*"),
            "file_read,grep,glob,history_read,webfetch,skill"
        );
        assert_eq!(
            decision_chat_tools("shell, file/read,grep,decide"),
            "file_read,grep"
        );
        assert_eq!(decision_chat_tools("shell"), "");
        assert_eq!(decision_chat_tools("no-such-tool"), "");
    }

    #[test]
    fn a_chat_copies_the_window_up_to_the_decision_and_its_result() {
        let call = |id: &str, name: &str| Message {
            role: Role::Assistant,
            block: Block::ToolCall {
                id: id.into(),
                name: name.into(),
                args: json!({}),
                continues_completion: false,
            },
        };
        let result = |id: &str, name: &str| Message {
            role: Role::User,
            block: Block::ToolResult {
                id: id.into(),
                name: name.into(),
                is_error: false,
                content: json!({}),
            },
        };
        let window = vec![
            (1, text(Role::User, "the task")),
            (2, call("c1", "file_read")),
            (3, result("c1", "file_read")),
            (4, call("c2", "decide")),
            (5, result("c2", "decide")),
            (6, call("c3", "shell")),
            (7, result("c3", "shell")),
            (8, text(Role::Assistant, "after the decision")),
        ];
        let ids = |rows: Vec<(i64, Message)>| rows.iter().map(|(id, _)| *id).collect::<Vec<_>>();
        assert_eq!(
            ids(chat_window(window.clone(), Some(4))),
            [1, 2, 3, 4, 5],
            "the decide call's result comes along; the later call does not"
        );
        assert_eq!(
            ids(chat_window(window.clone(), Some(6))),
            [1, 2, 3, 4, 5, 6, 7],
            "a call at the cut keeps its result"
        );
        let unanswered = vec![(1, text(Role::User, "t")), (2, call("c9", "shell"))];
        assert_eq!(
            ids(chat_window(unanswered, Some(2))),
            [1],
            "a call with no result is left out"
        );
        assert_eq!(ids(chat_window(window, None)).len(), 8, "no cut copies all");
        let unanswered = vec![(1, text(Role::User, "t")), (2, call("c9", "shell"))];
        assert_eq!(
            ids(chat_window(unanswered, None)),
            [1],
            "and leaves out a call with no result too"
        );
    }

    #[test]
    fn the_chat_instructions_name_the_decision_and_its_reasons() {
        let mut decision = sample(7);
        decision.options_considered = vec!["retry in the receiver".into()];
        let text = chat_instructions(&decision);
        assert!(text.contains("decision 7") && text.contains("Retry in the sender"));
        assert!(text.contains("read-only"));
        assert!(text.contains("- retry in the receiver"));
    }
}
