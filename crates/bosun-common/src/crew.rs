//! The crew of a session tree, built from the tree's events and session rows:
//! its members with their status, the thread items between them, the task
//! list and the files changed. It holds no drawing code, so any client can
//! run it.

use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::HashSet;

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

use crate::ask::Ask;
use crate::ask::Question;
use crate::decision::Decision;
use crate::decision::TreeDecisions;
use crate::decision::tree_decisions;
use crate::session::ActivityAt;
use crate::session::ActivityPhase;
use crate::session::Block;
use crate::session::ChildEventKind;
use crate::session::Event;
use crate::session::InterruptCause;
use crate::session::Message;
use crate::session::ModelCost;
use crate::session::Permission;
use crate::session::Role;
use crate::session::Session;
use crate::session::SessionOverview;
use crate::session::SessionState;
use crate::session::SessionView;
use crate::session::TaskCounts;

/// The durable line a rejected question leaves in the transcript. It is read
/// by the session's model, so the words stay literal and stable.
pub const USER_REJECTED_TEXT: &str = "user rejected the question";

/// Thread items kept in memory across the whole tree; the oldest drop when
/// the cap is hit.
pub const MAX_CHAT_ENTRIES: usize = 5000;
/// Changed paths the store keeps per tree; the oldest change drops first.
pub const MAX_FILES: usize = 500;
/// Open `edit` and `file_write` calls waiting for their result. A call whose
/// result never comes is forgotten when the map is cleared at the cap.
const MAX_PENDING_CALLS: usize = 256;
/// Diff lines a file entry carries; the rest are counted in its diff's
/// `more`.
pub const MAX_DIFF_LINES: usize = 100;
/// Diff lines a thread item carries. A crew holds thousands of items, so an
/// item carries fewer lines than a file entry.
pub const MAX_ITEM_DIFF_LINES: usize = 30;
/// The longest diff line kept; a longer one is cut.
pub const MAX_DIFF_LINE_CHARS: usize = 200;
/// Calls one folded line lists; further calls are counted, not listed.
const MAX_FOLD_CALLS: usize = 8;
/// The longest target `tool_target` gives. A command or a pattern can be any
/// length, and a caption or a listed call is one line wide.
pub const TOOL_TARGET_MAX_CHARS: usize = 120;

/// A persona's name as a crew member is called: its first letter capitalised.
pub fn display_name(persona: &str) -> String {
    let mut chars = persona.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// Which ring and colour a member shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MemberState {
    NeedsYou,
    Working,
    Waiting,
    Idle,
    /// A crash interrupted the session.
    Stopped,
}

/// The word of a member's state pill. On the wire it is the word itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum StateWord {
    /// The root asks the reader.
    #[serde(rename = "needs you")]
    NeedsYou,
    /// The leaf of the question the root passed to the reader.
    #[serde(rename = "asks you")]
    AsksYou,
    #[serde(rename = "working")]
    Working,
    #[serde(rename = "waiting")]
    Waiting,
    #[serde(rename = "stopped")]
    Stopped,
    /// A child with nothing to do: it has reported.
    #[serde(rename = "done")]
    Done,
    /// A root with nothing to do.
    #[serde(rename = "ready")]
    Ready,
}

impl StateWord {
    pub fn text(self) -> &'static str {
        match self {
            StateWord::NeedsYou => "needs you",
            StateWord::AsksYou => "asks you",
            StateWord::Working => "working",
            StateWord::Waiting => "waiting",
            StateWord::Stopped => "stopped",
            StateWord::Done => "done",
            StateWord::Ready => "ready",
        }
    }
}

/// A member's status, ready to draw.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MemberStatus {
    pub state: MemberState,
    pub word: StateWord,
    /// What the member does now, in a few words.
    pub caption: String,
    /// When the member's newest activity happened.
    pub since_ms: Option<u64>,
}

/// A member's id and display name, for captions that name a member.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberName {
    pub id: String,
    pub name: String,
}

/// The question the root passed to the reader from a member below it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuestionRoute {
    /// The members from the leaf that asked to the root.
    pub path: Vec<String>,
    pub leaf_name: String,
}

/// A member's status from its session row and overview, the route of the
/// question the root passed to the reader, its direct children that are not
/// stopped, and each member's id and name, which a caption names a member by.
pub fn member_status(
    session: &Session,
    overview: &SessionOverview,
    question: Option<&QuestionRoute>,
    live_children: usize,
    names: &[MemberName],
) -> MemberStatus {
    let is_root = session.parent_id.is_none();
    // A route of one member is the root's own question: it has no leaf below
    // the root.
    let route = question.filter(|route| route.path.len() > 1);
    let on_route = route.is_some_and(|route| route.path.contains(&session.id));
    let state = member_state(session, overview, route, live_children);
    let word = match state {
        MemberState::NeedsYou if is_root => StateWord::NeedsYou,
        MemberState::NeedsYou => StateWord::AsksYou,
        MemberState::Working => StateWord::Working,
        MemberState::Waiting => StateWord::Waiting,
        MemberState::Stopped => StateWord::Stopped,
        MemberState::Idle if is_root => StateWord::Ready,
        MemberState::Idle => StateWord::Done,
    };
    let caption = match (state, route) {
        (MemberState::NeedsYou, Some(route)) if is_root => {
            format!("passed a question from {} to you", route.leaf_name)
        }
        (MemberState::NeedsYou, _) => "asks you".into(),
        (MemberState::Waiting, _) if live_children > 0 => format!("waiting on {live_children}"),
        (MemberState::Waiting, _) if overview.asking && !on_route => {
            "waiting for its parent's answer".into()
        }
        (MemberState::Waiting, _) => "waiting for your answer".into(),
        (MemberState::Working, _) => overview
            .activity
            .as_ref()
            .and_then(|activity| activity_caption(&activity.phase, names))
            .unwrap_or_else(|| "working".into()),
        _ => word.text().into(),
    };
    MemberStatus {
        state,
        word,
        caption,
        since_ms: overview.activity.as_ref().map(|activity| activity.at_ms),
    }
}

fn member_state(
    session: &Session,
    overview: &SessionOverview,
    route: Option<&QuestionRoute>,
    live_children: usize,
) -> MemberState {
    if let Some(route) = route {
        if route.path[0] == session.id {
            return MemberState::NeedsYou;
        }
        if route.path[1..route.path.len() - 1].contains(&session.id) {
            return MemberState::Waiting;
        }
    }
    if session.state == SessionState::Interrupted
        && session.interrupt_cause == Some(InterruptCause::Crash)
    {
        return MemberState::Stopped;
    }
    if overview.asking {
        // A child's open question goes to its parent, not to the reader.
        return if session.parent_id.is_none() {
            MemberState::NeedsYou
        } else {
            MemberState::Waiting
        };
    }
    match session.state {
        SessionState::Running | SessionState::Creating => MemberState::Working,
        SessionState::WaitingForInput if live_children > 0 => MemberState::Waiting,
        _ => MemberState::Idle,
    }
}

/// What a member doing `tool` is said to be doing, before its target.
pub fn tool_verb(tool: &str) -> Cow<'static, str> {
    match tool {
        "edit" => "editing".into(),
        "file_write" => "writing".into(),
        "file_read" | "webfetch" => "reading".into(),
        "grep" => "searching for".into(),
        "glob" => "looking for".into(),
        "shell" => "running".into(),
        "skill" => "loading skill".into(),
        "spawn" => "starting a".into(),
        "message_child" => "messaging".into(),
        "history_read" => "reading history".into(),
        "ask" => "asking".into(),
        "todowrite" => "updating tasks".into(),
        other => format!("using {other}").into(),
    }
}

/// The last part of a path: a caption names the file, not where it lives.
fn file_name(path: &str) -> &str {
    path.split('/')
        .rfind(|part| !part.is_empty())
        .unwrap_or(path)
}

/// What a member is doing, read from its newest loop activity: "editing
/// winsw.ts", "running npm test", "messaging Builder", "thinking". A child
/// named by `message_child` is called by its name in `names`, or its short id.
pub fn activity_caption(phase: &ActivityPhase, names: &[MemberName]) -> Option<String> {
    match phase {
        ActivityPhase::ToolStarted { name, target } => {
            let verb = tool_verb(name);
            let target = match target {
                Some(target) if name != "todowrite" && name != "ask" => target,
                _ => return Some(verb.into_owned()),
            };
            let target = match name.as_str() {
                "edit" | "file_write" | "file_read" => file_name(target).to_string(),
                "message_child" => names
                    .iter()
                    .find(|member| member.id == *target)
                    .map_or_else(|| short_id(target), |member| member.name.clone()),
                _ => target.clone(),
            };
            Some(format!("{verb} {target}"))
        }
        ActivityPhase::WakeStarted
        | ActivityPhase::RequestSent { .. }
        | ActivityPhase::FirstToken { .. }
        | ActivityPhase::ResponseComplete { .. }
        | ActivityPhase::ToolFinished { .. }
        | ActivityPhase::EmptyRetry { .. } => Some("thinking".into()),
        ActivityPhase::CompactionStarted { .. } | ActivityPhase::CompactionFinished { .. } => {
            Some("tidying its notes".into())
        }
        ActivityPhase::WakeDropped { .. } => None,
    }
}

/// The first eight characters of a session id, for a session the crew does
/// not list.
pub fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

/// One session of a tree as the crew shows it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Member {
    pub id: String,
    pub parent_id: Option<String>,
    pub persona: String,
    /// The persona's name, numbered when the crew has more than one member
    /// of that persona.
    pub name: String,
    pub node: String,
    pub dir: String,
    pub model: String,
    pub permission: Permission,
    pub summary: Option<String>,
    /// The first line of the session's prompt, for a member with no summary.
    pub brief: Option<String>,
    pub cost: f64,
    /// How many of the member's model calls have no cost.
    pub unknown_cost_calls: u64,
    pub created_at_secs: i64,
    pub session_state: SessionState,
    pub interrupt_cause: Option<InterruptCause>,
    pub status: MemberStatus,
    /// The newest order the member received or report it sent; for the
    /// root, the reader's newest message. None until the crew's items name
    /// one.
    pub latest: Option<Exchange>,
}

/// One order, report or question between two parties, as a member's newest
/// line shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Exchange {
    pub kind: FlowKind,
    /// The first line of its text, cut to `QUESTION_CAPTION_CHARS`.
    pub text: String,
}

/// The member whose own question an ask is. An ask stored before asks named
/// their origin comes from the child it names, or from `asker` itself.
pub fn ask_origin<'a>(
    origin: Option<&'a str>,
    child_id: Option<&'a str>,
    asker: &'a str,
) -> &'a str {
    origin.or(child_id).unwrap_or(asker)
}

/// The longest brief a member carries, in characters: one line of a row.
pub const MEMBER_BRIEF_CHARS: usize = 60;

fn brief(prompt: Option<&str>) -> Option<String> {
    let first = prompt?
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    Some(clip(first, MEMBER_BRIEF_CHARS))
}

/// The persona a session with none named runs: the catalog's default, or
/// `lead` when the catalog is unknown.
const FALLBACK_PERSONA: &str = "lead";

fn live_children(sessions: &[SessionView], id: &str) -> usize {
    sessions
        .iter()
        .filter(|child| {
            child.session.parent_id.as_deref() == Some(id)
                && child.session.state != SessionState::Stopped
        })
        .count()
}

/// The members of the tree `root_id` names: the root first, then the others
/// in the order they were created. Two members of one persona are named
/// "Builder 1" and "Builder 2". Their status knows of no passed question.
pub fn crew_members(
    root_id: &str,
    sessions: &[SessionView],
    default_persona: Option<&str>,
) -> Vec<Member> {
    let mut tree: Vec<&SessionView> = sessions
        .iter()
        .filter(|view| view.session.owner_id == root_id || view.session.id == root_id)
        .collect();
    tree.sort_by(|a, b| {
        let key = |view: &&SessionView| {
            (
                view.session.id != root_id,
                view.session.created_at_secs,
                view.session.id.clone(),
            )
        };
        key(a).cmp(&key(b))
    });
    let persona_of = |session: &Session| {
        session
            .persona
            .clone()
            .or_else(|| default_persona.map(str::to_string))
            .unwrap_or_else(|| FALLBACK_PERSONA.to_string())
    };
    let personas_in_tree: Vec<String> = tree.iter().map(|view| persona_of(&view.session)).collect();
    let names: Vec<MemberName> = tree
        .iter()
        .zip(&personas_in_tree)
        .enumerate()
        .map(|(index, (view, persona))| {
            let same = personas_in_tree.iter().filter(|p| *p == persona).count();
            let name = if same < 2 {
                display_name(persona)
            } else {
                let number = personas_in_tree[..=index]
                    .iter()
                    .filter(|p| *p == persona)
                    .count();
                format!("{} {number}", display_name(persona))
            };
            MemberName {
                id: view.session.id.clone(),
                name,
            }
        })
        .collect();
    tree.iter()
        .zip(&personas_in_tree)
        .zip(&names)
        .map(|((view, persona), MemberName { name, .. })| {
            let session = &view.session;
            Member {
                id: session.id.clone(),
                parent_id: session.parent_id.clone(),
                persona: persona.clone(),
                name: name.clone(),
                node: session.node.clone(),
                dir: session.dir.clone(),
                model: session.model.clone(),
                permission: session.permission,
                summary: session.summary.clone(),
                brief: brief(session.prompt.as_deref()),
                cost: view.overview.cost,
                unknown_cost_calls: view.overview.unknown_cost_calls,
                created_at_secs: session.created_at_secs,
                session_state: session.state,
                interrupt_cause: session.interrupt_cause,
                status: member_status(
                    session,
                    &view.overview,
                    None,
                    live_children(sessions, &session.id),
                    &names,
                ),
                latest: None,
            }
        })
        .collect()
}

/// A session with its overview and its status, as the client session list
/// serves it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SessionWithStatus {
    #[serde(flatten)]
    pub view: SessionView,
    pub status: MemberStatus,
}

/// The route of a question the root put to the reader, from the member
/// `origin` that first asked it. None for the root's own question.
fn question_route(members: &[Member], root_id: &str, origin: &str) -> Option<QuestionRoute> {
    if origin == root_id {
        return None;
    }
    let leaf = members.iter().find(|member| member.id == origin)?;
    Some(QuestionRoute {
        path: path_to_root(members, &leaf.id),
        leaf_name: leaf.name.clone(),
    })
}

/// The question a root's newest message puts to the reader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootQuestion {
    /// The member whose own question it is.
    pub origin: String,
    pub message: String,
}

/// The question the root `root` puts to the reader, when its newest message
/// `event` is an ask with no answer.
pub fn open_question(event: &Event, root: &str) -> Option<RootQuestion> {
    let Event::Message { message, .. } = event else {
        return None;
    };
    let Block::Ask(
        ask @ Ask {
            answer: None,
            origin,
            child_id,
            ..
        },
    ) = &message.block
    else {
        return None;
    };
    Some(RootQuestion {
        origin: ask_origin(origin.as_deref(), child_id.as_deref(), root).to_string(),
        message: ask.first_message().to_string(),
    })
}

/// The first line of a question, for a one-line notice.
fn question_caption(message: &str) -> String {
    clip(
        message.lines().next().unwrap_or_default(),
        QUESTION_CAPTION_CHARS,
    )
}

fn member_names(members: &[Member]) -> Vec<MemberName> {
    members
        .iter()
        .map(|member| MemberName {
            id: member.id.clone(),
            name: member.name.clone(),
        })
        .collect()
}

/// The members of tree `root_id`, as `crew_members` gives them, with the
/// status that `question`, the root's open question, gives each.
fn tree_members(
    root_id: &str,
    views: &[SessionView],
    default_persona: Option<&str>,
    question: Option<&RootQuestion>,
) -> Vec<Member> {
    let mut members = crew_members(root_id, views, default_persona);
    let Some(route) =
        question.and_then(|question| question_route(&members, root_id, &question.origin))
    else {
        return members;
    };
    let names = member_names(&members);
    for member in &mut members {
        let Some(view) = views.iter().find(|view| view.session.id == member.id) else {
            continue;
        };
        member.status = member_status(
            &view.session,
            &view.overview,
            Some(&route),
            live_children(views, &member.id),
            &names,
        );
    }
    members
}

/// Each session with its status. `questions` holds, by root id, each root's
/// open question.
pub fn sessions_with_status(
    views: Vec<SessionView>,
    default_persona: Option<&str>,
    questions: &HashMap<String, RootQuestion>,
) -> Vec<SessionWithStatus> {
    let mut trees: HashMap<&str, Vec<Member>> = HashMap::new();
    for view in &views {
        let root = view.session.owner_id.as_str();
        if !trees.contains_key(root) {
            let members = tree_members(root, &views, default_persona, questions.get(root));
            trees.insert(root, members);
        }
    }
    let statuses: Vec<MemberStatus> = views
        .iter()
        .map(|view| {
            trees[view.session.owner_id.as_str()]
                .iter()
                .find(|member| member.id == view.session.id)
                .expect("a tree's members hold every session it owns")
                .status
                .clone()
        })
        .collect();
    views
        .into_iter()
        .zip(statuses)
        .map(|(view, status)| SessionWithStatus { view, status })
        .collect()
}

/// Which group Home shows a tree in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TreeGroup {
    /// The root asks the reader. A child's question reaches the reader
    /// through the root.
    NeedsYou,
    /// A member is running or being created.
    Working,
    /// Quiet for less than the parked threshold: the reader has work to look
    /// at.
    ToReview,
    /// Quiet for the parked threshold or longer.
    Parked,
}

/// The reader's open question in a tree, as a Home card names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TreeQuestion {
    /// The member whose own question it is.
    pub origin: String,
    /// The question's first line.
    pub caption: String,
}

/// One session tree as Home shows it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TreeCard {
    pub root: Member,
    /// The root first, then the others in the order they were created.
    pub members: Vec<Member>,
    pub group: TreeGroup,
    pub question: Option<TreeQuestion>,
    /// The root's task list, counted.
    pub tasks: TaskCounts,
    /// The summed cost of every member.
    pub cost: f64,
    /// Whether the root's node is connected and sending heartbeats.
    pub node_up: bool,
    /// When the tree last did any work, in unix milliseconds: the newest
    /// `active_at_ms` of any member, else the root's creation.
    pub active_at_ms: u64,
    /// The decisions agents of the tree made without the reader that the
    /// reader has not yet kept or changed.
    pub open_decisions: usize,
}

/// One card per tree whose root `views` holds, newest first. `questions`
/// holds, by root id, each root's open question, `open_decisions` each
/// root's count of open decisions, and `nodes_up` the names of the nodes that
/// are up. A quiet tree whose newest activity is
/// `parked_after_ms` or more before `now_ms` is parked.
pub fn tree_cards(
    views: &[SessionView],
    default_persona: Option<&str>,
    questions: &HashMap<String, RootQuestion>,
    open_decisions: &HashMap<String, usize>,
    nodes_up: &HashSet<String>,
    now_ms: u64,
    parked_after_ms: u64,
) -> Vec<TreeCard> {
    let mut roots: Vec<&SessionView> = views
        .iter()
        .filter(|view| view.session.parent_id.is_none())
        .collect();
    roots.sort_by(|a, b| {
        (b.session.created_at_secs, &b.session.id).cmp(&(a.session.created_at_secs, &a.session.id))
    });
    roots
        .into_iter()
        .map(|root| {
            let id = root.session.id.as_str();
            let question = questions.get(id);
            let members = tree_members(id, views, default_persona, question);
            let active_at_ms = views
                .iter()
                .filter(|view| view.session.owner_id == id || view.session.id == id)
                .filter_map(|view| view.overview.active_at_ms)
                .max()
                .unwrap_or(root.session.created_at_secs.max(0) as u64 * 1000);
            let group = if root.overview.asking {
                TreeGroup::NeedsYou
            } else if members.iter().any(|member| {
                matches!(
                    member.session_state,
                    SessionState::Running | SessionState::Creating
                )
            }) {
                TreeGroup::Working
            } else if now_ms.saturating_sub(active_at_ms) >= parked_after_ms {
                TreeGroup::Parked
            } else {
                TreeGroup::ToReview
            };
            TreeCard {
                root: members[0].clone(),
                cost: tree_cost(&members),
                group,
                question: question.map(|question| TreeQuestion {
                    origin: question.origin.clone(),
                    caption: question_caption(&question.message),
                }),
                tasks: root.overview.tasks,
                node_up: nodes_up.contains(&root.session.node),
                active_at_ms,
                open_decisions: open_decisions.get(id).copied().unwrap_or(0),
                members,
            }
        })
        .collect()
}

/// Whether `session` matches the reader's search: its summary or prompt
/// contains `query`, ignoring case. The prompt's first line is the member's
/// brief, so the brief matches too. A blank query matches every session. A
/// tree matches when any of its sessions does.
pub fn session_matches(session: &Session, query: &str) -> bool {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return true;
    }
    [session.summary.as_deref(), session.prompt.as_deref()]
        .into_iter()
        .flatten()
        .any(|text| text.to_lowercase().contains(&needle))
}

/// What changed since the reader last left the Work list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SinceYouLeft {
    /// When the reader last left the Work list, in unix milliseconds. None
    /// until the reader has left it once; the counts then cover all time.
    pub seen_at_ms: Option<u64>,
    /// Trees that went quiet since then: to review or parked now, with their
    /// newest activity after `seen_at_ms`.
    pub finished: usize,
    /// Trees that need the reader now.
    pub need_you: usize,
    /// Decisions agents made without the reader since then.
    pub decisions_alone: usize,
    /// The cost of the model calls recorded since then whose cost is known.
    pub cost: f64,
    /// How many of those calls have no cost.
    pub unknown_cost_calls: u64,
    /// How many quiet days park a tree, so a client can name the rule.
    pub parked_after_days: u64,
}

/// What changed since `seen_at_ms` among `cards`. `cost` is the cost of the
/// model calls recorded since then, and `decisions_alone` the count of
/// decisions made without the reader since then.
pub fn since_you_left(
    cards: &[TreeCard],
    seen_at_ms: Option<u64>,
    cost: ModelCost,
    decisions_alone: usize,
    parked_after_days: u64,
) -> SinceYouLeft {
    let since = seen_at_ms.unwrap_or(0);
    SinceYouLeft {
        parked_after_days,
        seen_at_ms,
        finished: cards
            .iter()
            .filter(|card| matches!(card.group, TreeGroup::ToReview | TreeGroup::Parked))
            .filter(|card| card.active_at_ms > since)
            .count(),
        need_you: cards
            .iter()
            .filter(|card| card.group == TreeGroup::NeedsYou)
            .count(),
        decisions_alone,
        cost: cost.cost,
        unknown_cost_calls: cost.unknown_cost_calls,
    }
}

/// The summed cost of every member of a tree.
pub fn tree_cost(members: &[Member]) -> f64 {
    members.iter().map(|member| member.cost).sum()
}

/// One side of an exchange between the reader and the agents of a tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Party {
    You,
    Member {
        id: String,
    },
    /// A persona a spawn starts, before the result names the child.
    Persona {
        name: String,
    },
}

impl Party {
    fn member(id: &str) -> Self {
        Party::Member { id: id.to_string() }
    }
}

/// Who an item passes between. The Flow view lists the items that have one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Flow {
    pub from: Party,
    pub to: Party,
}

impl Flow {
    pub fn new(from: Party, to: Party) -> Self {
        Self { from, to }
    }
}

/// One kind of tool call a folded line counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoldItem {
    Read,
    Search,
    Shell,
    Fetch,
    Skill,
    Tasks,
    Other,
}

/// One call a folded line lists: the tool and what it works on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FoldCall {
    pub name: String,
    pub target: Option<String>,
}

/// The lines an edit changed, up to a cap, and how many more it changed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Diff {
    pub lines: Vec<DiffLine>,
    pub more: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DiffLine {
    pub added: bool,
    pub text: String,
}

/// How an order ended, read from the child's next event after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OrderOutcome {
    Done,
    Asked,
    Failed,
}

impl From<ChildEventKind> for OrderOutcome {
    fn from(kind: ChildEventKind) -> Self {
        match kind {
            ChildEventKind::Report => OrderOutcome::Done,
            ChildEventKind::Ask => OrderOutcome::Asked,
            ChildEventKind::Failure => OrderOutcome::Failed,
        }
    }
}

/// A `spawn` or `message_child` call: an order from a session to its child.
/// Its item's flow goes to the persona a spawn starts until the result names
/// the child.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Order {
    /// The child; None until the spawn's result names it.
    pub child: Option<String>,
    /// The persona a spawn starts.
    pub persona: Option<String>,
    pub text: String,
    /// Set by the child's newest event after the order, or by a failed call.
    pub outcome: Option<OrderOutcome>,
    /// The call's result finds the order by it.
    #[serde(skip)]
    call_id: String,
}

/// What one thread item holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ItemBody {
    /// A user-role text: the reader's message in the root's thread, an order
    /// from the parent in a child's.
    Received {
        text: String,
    },
    /// The member's own text.
    Text {
        text: String,
    },
    /// The tool calls the member made between two messages.
    Tools {
        text: String,
        /// The first `MAX_FOLD_CALLS` calls, and how many came after them.
        calls: Vec<FoldCall>,
        more_calls: usize,
        /// The calls counted by kind, which the next call adds to.
        #[serde(skip)]
        counts: Vec<(FoldItem, usize)>,
    },
    /// An `edit` or `file_write` call. The counts are None until its result
    /// arrives, and stay None when the call failed.
    Diff {
        path: String,
        added: Option<u64>,
        removed: Option<u64>,
        failed: bool,
        diff: Diff,
    },
    Order(Order),
    /// The member's own question. `raised_from` names the direct child whose
    /// question it passes on, and `origin` the leaf that first asked it.
    /// `path` lists the members from the origin to the root.
    Question {
        questions: Vec<Question>,
        raised_from: Option<String>,
        origin: Option<String>,
        path: Vec<String>,
        /// The answer as the asking member received it.
        answer: Option<String>,
        /// The reader's answer to each question, in order, when the reader
        /// answered them one by one. Empty otherwise.
        answers: Vec<String>,
    },
    /// A child's report, question or failure to its parent.
    Report {
        child: String,
        kind: ChildEventKind,
        text: String,
        origin: Option<String>,
    },
    /// The reader's answer to a question in the root's thread, delivered to
    /// its flow's member. Only the flow draws it: the thread draws the answer
    /// under its question.
    Answer {
        text: String,
    },
    /// The reader rejected the question on screen.
    Rejected,
    /// The member cleared its context, for the reason it gave.
    Cleared {
        reason: String,
    },
    /// A decision of the member, as it stands now.
    Decision {
        decision: Decision,
    },
    /// A failure the member's loop reported, such as a turn with no key for
    /// its model's provider. `code` is the event's code.
    Error {
        code: String,
        text: String,
    },
}

/// One item of the crew's threads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Item {
    /// The `seq` of the event that created the item.
    pub id: String,
    /// The member whose words or calls the item holds.
    pub author: String,
    /// The members whose threads draw the item. The first is the member that
    /// wrote the event.
    pub threads: Vec<String>,
    pub at_ms: Option<u64>,
    /// Set on orders, reports, answers, the questions put to the reader and
    /// the reader's messages to the root.
    #[serde(flatten)]
    pub flow: Option<Flow>,
    #[serde(flatten)]
    pub body: ItemBody,
}

impl Item {
    /// Whether member `thread` wrote the event that created the item.
    fn written_by(&self, thread: &str) -> bool {
        self.threads.first().is_some_and(|first| first == thread)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Todo,
    InProgress,
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TodoItem {
    pub content: String,
    pub status: TodoStatus,
    pub kind: Option<String>,
    /// The child session the task is assigned to.
    pub owner: Option<String>,
}

/// Reads one item of an `Event::Todos`. An item without content is skipped.
fn parse_todo(item: &Value) -> Option<TodoItem> {
    let content = item["content"].as_str()?.to_string();
    let status = match item["status"].as_str() {
        Some("in_progress") => TodoStatus::InProgress,
        Some("done") => TodoStatus::Done,
        _ => TodoStatus::Todo,
    };
    Some(TodoItem {
        content,
        status,
        kind: item["kind"].as_str().map(str::to_string),
        owner: item["owner"].as_str().map(str::to_string),
    })
}

/// The task list's groups in the order the Tasks view shows them, empty
/// groups left out.
pub fn task_groups(items: &[TodoItem]) -> Vec<(&'static str, Vec<&TodoItem>)> {
    [
        ("IN PROGRESS", TodoStatus::InProgress),
        ("TO DO", TodoStatus::Todo),
        ("DONE", TodoStatus::Done),
    ]
    .into_iter()
    .map(|(heading, status)| {
        let group: Vec<&TodoItem> = items.iter().filter(|item| item.status == status).collect();
        (heading, group)
    })
    .filter(|(_, group)| !group.is_empty())
    .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FileOp {
    Created,
    Edited,
    Deleted,
}

impl FileOp {
    pub fn letter(self) -> char {
        match self {
            FileOp::Created => 'C',
            FileOp::Edited => 'E',
            FileOp::Deleted => 'D',
        }
    }
}

/// One path the crew changed, with every change to it summed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FileChange {
    pub path: String,
    pub op: FileOp,
    /// Lines added and removed, summed over the changes that counted them.
    /// None when only shell runs changed the path: they report no counts.
    pub lines: Option<(u64, u64)>,
    /// The member that changed it last.
    pub by: String,
    pub at_ms: Option<u64>,
    /// The newest edit's or write's diff; empty when only shell runs
    /// changed it.
    pub diff: Diff,
}

/// The paths one tool result of `by` changed, at `at_ms`: the path of a
/// successful `edit` or `file_write` with its counts, and the paths a `shell`
/// run reports. A failed command may still have changed files, so a shell
/// result is read whether or not it failed.
pub fn tool_file_changes(
    by: &str,
    at_ms: Option<u64>,
    name: &str,
    args: &Value,
    is_error: bool,
    content: &Value,
) -> Vec<FileChange> {
    let change = |path: &str, op, lines, diff| FileChange {
        path: path.to_string(),
        op,
        lines,
        by: by.to_string(),
        at_ms,
        diff,
    };
    match name {
        "edit" | "file_write" if !is_error => {
            let op = if content["created"].as_bool() == Some(true) {
                FileOp::Created
            } else {
                FileOp::Edited
            };
            let lines = (
                content["added"].as_u64().unwrap_or(0),
                content["removed"].as_u64().unwrap_or(0),
            );
            let diff = call_diff(name, args, MAX_DIFF_LINES);
            let Some(path) = args["path"].as_str() else {
                return Vec::new();
            };
            vec![change(path, op, Some(lines), diff)]
        }
        "shell" => content["files"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|file| {
                let op = match file["op"].as_str() {
                    Some("created") => FileOp::Created,
                    Some("deleted") => FileOp::Deleted,
                    _ => FileOp::Edited,
                };
                Some(change(file["path"].as_str()?, op, None, Diff::default()))
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// The lines an `edit` or `file_write` call changes, read from its
/// arguments, at most `max_lines`: a write's whole content is added.
pub fn call_diff(name: &str, args: &Value, max_lines: usize) -> Diff {
    let text = |key: &str| args[key].as_str().unwrap_or_default();
    match name {
        "edit" => edit_diff(text("old"), text("new"), max_lines),
        "file_write" => edit_diff("", text("content"), max_lines),
        _ => Diff::default(),
    }
}

/// `change` summed with what an earlier change did to the same path.
pub fn record_file(earlier: FileChange, mut change: FileChange) -> FileChange {
    change.op = match (earlier.op, change.op) {
        (_, FileOp::Deleted) => FileOp::Deleted,
        // A file the crew created is still new after an edit.
        (FileOp::Created, FileOp::Edited) => FileOp::Created,
        (_, op) => op,
    };
    change.lines = match (earlier.lines, change.lines) {
        (Some((a, r)), Some((added, removed))) => Some((a + added, r + removed)),
        (earlier, None) => earlier,
        (None, now) => now,
    };
    if change.diff.lines.is_empty() {
        change.diff = earlier.diff;
    }
    change
}

/// The edit or write the Files view leads with: the newest one, running or
/// finished.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NowEdit {
    pub by: String,
    pub path: String,
    /// The last two lines of the text it writes.
    pub tail: Vec<String>,
    pub finished: bool,
    /// The call's result finishes the edit by it.
    #[serde(skip)]
    call: String,
}

/// An `edit` or `file_write` call waiting for its result, which carries the
/// counts the chat and the Files view show.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingCall {
    by: String,
    name: String,
    args: Value,
    /// The diff item the call created.
    item: String,
}

/// The root's open question to the reader.
#[derive(Debug, Clone, PartialEq, Eq)]
struct OpenQuestion {
    item_id: String,
    /// The member whose own question it is: the root, or the leaf below it
    /// that first asked it.
    origin: String,
}

/// What one event changed in a crew.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CrewChange {
    /// The ids of the items the event added or changed, in that order.
    pub items: Vec<String>,
    pub now: bool,
    pub tasks: bool,
    pub question: bool,
    pub decisions: bool,
    /// Whether any member's status or session state changed.
    pub members: bool,
}

/// What a tree's events and session rows say about a crew: its members, every
/// member's thread items, the task list and the files changed. The fields
/// marked `serde(skip)` are the reducer's own bookkeeping, so a crew read
/// from JSON is for drawing only: it cannot keep applying events.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Crew {
    pub root_id: String,
    pub members: Vec<Member>,
    /// The items of every thread in the tree, in stream order.
    pub items: Vec<Item>,
    pub tasks: Vec<TodoItem>,
    /// Newest change first, from the store: the reducer does not build it.
    pub files: Vec<FileChange>,
    pub now: Option<NowEdit>,
    /// Read from the store when the crew is built, then kept current by the
    /// decision events.
    pub decisions: TreeDecisions,
    /// The tree's session rows, which events keep current between polls.
    #[serde(skip)]
    sessions: Vec<SessionView>,
    /// The members' names, kept in step with `members` by `set_sessions`.
    #[serde(skip)]
    names: Vec<MemberName>,
    #[serde(skip)]
    question: Option<OpenQuestion>,
    #[serde(skip)]
    pending: HashMap<String, PendingCall>,
    /// What the event being applied changed.
    #[serde(skip)]
    change: CrewChange,
}

/// The reader's open question, as a client draws it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CrewQuestion {
    /// The question item in the root's thread.
    pub item_id: String,
    /// The member whose own question it is.
    pub origin: String,
    /// The members from the origin to the root.
    pub path: Vec<String>,
    /// The question's first line, for a one-line notice.
    pub caption: String,
    pub questions: Vec<Question>,
}

/// A crew as the client API serves it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CrewView {
    pub root_id: String,
    pub members: Vec<Member>,
    /// Oldest first.
    pub items: Vec<Item>,
    pub tasks: Vec<TodoItem>,
    /// Newest change first.
    pub files: Vec<FileChange>,
    pub now: Option<NowEdit>,
    pub question: Option<CrewQuestion>,
    /// The tree's decisions with their counts. The open question is not one
    /// of them: `question` holds it.
    pub decisions: TreeDecisions,
    /// The summed cost of every member.
    pub cost: f64,
}

/// Live output a member's loop broadcast, which a client adds to the
/// member's live paragraph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CrewDelta {
    pub member: String,
    pub text: String,
}

/// The body of the `ended` frame, which is empty.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CrewEnded {}

/// One frame of a crew stream. `event` is the frame's SSE `event:` field,
/// and `data` its JSON body.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum CrewFrame<'a> {
    /// The whole crew, first on every connection.
    Snapshot(Cow<'a, CrewView>),
    /// Every member of the tree.
    Members(Cow<'a, [Member]>),
    /// The summed cost of every member, after a `members` frame that
    /// changed it.
    Cost(f64),
    /// An item added, or an item an event changed.
    Item(Cow<'a, Item>),
    /// The root's task list.
    Tasks(Cow<'a, [TodoItem]>),
    /// The entry of one path a tool result changed.
    File(Cow<'a, FileChange>),
    /// The leading edit.
    Now(Cow<'a, Option<NowEdit>>),
    /// The reader's open question.
    Question(Option<CrewQuestion>),
    /// The tree's decisions with their counts.
    Decisions(Cow<'a, TreeDecisions>),
    Delta(CrewDelta),
    /// The root's session is gone, and the server closes the stream.
    Ended(CrewEnded),
}

impl CrewFrame<'_> {
    /// The frame's SSE `event:` field.
    pub fn name(&self) -> &'static str {
        match self {
            CrewFrame::Snapshot(_) => "snapshot",
            CrewFrame::Members(_) => "members",
            CrewFrame::Cost(_) => "cost",
            CrewFrame::Item(_) => "item",
            CrewFrame::Tasks(_) => "tasks",
            CrewFrame::File(_) => "file",
            CrewFrame::Now(_) => "now",
            CrewFrame::Question(_) => "question",
            CrewFrame::Decisions(_) => "decisions",
            CrewFrame::Delta(_) => "delta",
            CrewFrame::Ended(_) => "ended",
        }
    }
}

impl CrewFrame<'static> {
    /// The frame named `event` with the JSON body `data`. None for a name
    /// this crate does not know, or a body that does not parse.
    pub fn parse(event: &str, data: &str) -> Option<CrewFrame<'static>> {
        Some(match event {
            "snapshot" => CrewFrame::Snapshot(Cow::Owned(frame_body(data)?)),
            "members" => CrewFrame::Members(Cow::Owned(frame_body(data)?)),
            "cost" => CrewFrame::Cost(frame_body(data)?),
            "item" => CrewFrame::Item(Cow::Owned(frame_body(data)?)),
            "tasks" => CrewFrame::Tasks(Cow::Owned(frame_body(data)?)),
            "file" => CrewFrame::File(Cow::Owned(frame_body(data)?)),
            "now" => CrewFrame::Now(Cow::Owned(frame_body(data)?)),
            "question" => CrewFrame::Question(frame_body(data)?),
            "decisions" => CrewFrame::Decisions(Cow::Owned(frame_body(data)?)),
            "delta" => CrewFrame::Delta(frame_body(data)?),
            "ended" => CrewFrame::Ended(frame_body(data)?),
            _ => return None,
        })
    }
}

/// A frame's JSON body, or None when it does not parse.
pub(crate) fn frame_body<T: for<'de> Deserialize<'de>>(data: &str) -> Option<T> {
    serde_json::from_str(data).ok()
}

/// The longest caption a question gives.
const QUESTION_CAPTION_CHARS: usize = 120;

impl Crew {
    pub fn new(root_id: &str) -> Self {
        Self {
            root_id: root_id.to_string(),
            ..Self::default()
        }
    }

    /// Takes the session list's view of the tree and builds the members from
    /// it. A newer activity the stream already gave a member is kept.
    /// Returns true when any member changed.
    pub fn set_sessions(
        &mut self,
        sessions: &[SessionView],
        default_persona: Option<&str>,
    ) -> bool {
        let mut tree: Vec<SessionView> = sessions
            .iter()
            .filter(|view| view.session.owner_id == self.root_id || view.session.id == self.root_id)
            .cloned()
            .collect();
        for view in &mut tree {
            let earlier = self
                .sessions
                .iter()
                .find(|old| old.session.id == view.session.id)
                .and_then(|old| old.overview.activity.as_ref());
            let polled_at = view.overview.activity.as_ref().map(|a| a.at_ms);
            if let Some(earlier) = earlier
                && polled_at.is_none_or(|at| at < earlier.at_ms)
            {
                view.overview.activity = Some(earlier.clone());
            }
        }
        let mut members = crew_members(&self.root_id, &tree, default_persona);
        for member in &mut members {
            member.latest = newest_exchange(self, &member.id);
        }
        self.sessions = tree;
        let changed = members != self.members;
        self.names = member_names(&members);
        self.members = members;
        self.refresh_members() || changed
    }

    pub fn member(&self, id: &str) -> Option<&Member> {
        self.members.iter().find(|member| member.id == id)
    }

    /// Takes the tree's changed files, newest first, as the store keeps them.
    /// Takes the tree's decisions from the store.
    pub fn set_decisions(&mut self, decisions: Vec<Decision>) {
        self.decisions = tree_decisions(decisions);
    }

    pub fn set_files(&mut self, files: Vec<FileChange>) {
        self.files = files;
    }

    /// Takes the root's task list as the store keeps it.
    pub fn set_tasks(&mut self, items: &[Value]) {
        self.tasks = items.iter().filter_map(parse_todo).collect();
    }

    /// The item with `id`, searched from the newest.
    pub fn item(&self, id: &str) -> Option<&Item> {
        self.items.iter().rev().find(|item| item.id == id)
    }

    pub fn open_question(&self) -> Option<CrewQuestion> {
        let question = self.question.as_ref()?;
        let questions = match self.item(&question.item_id).map(|item| &item.body) {
            Some(ItemBody::Question { questions, .. }) => questions.as_slice(),
            _ => &[],
        };
        let message = questions
            .first()
            .map(|question| question.message.as_str())
            .unwrap_or_default();
        Some(CrewQuestion {
            item_id: question.item_id.clone(),
            origin: question.origin.clone(),
            path: path_to_root(&self.members, &question.origin),
            caption: question_caption(message),
            questions: questions.to_vec(),
        })
    }

    pub fn view(&self) -> CrewView {
        CrewView {
            root_id: self.root_id.clone(),
            members: self.members.clone(),
            items: self.items.clone(),
            tasks: self.tasks.clone(),
            files: self.files.clone(),
            now: self.now.clone(),
            question: self.open_question(),
            decisions: self.decisions.clone(),
            cost: tree_cost(&self.members),
        }
    }

    /// The route of the question the root passed to the reader from a member
    /// below it.
    fn question_route(&self) -> Option<QuestionRoute> {
        let origin = &self.question.as_ref()?.origin;
        question_route(&self.members, &self.root_id, origin)
    }

    /// Computes every member's status again from the session rows. Returns
    /// true when any member changed.
    fn refresh_members(&mut self) -> bool {
        let route = self.question_route();
        let mut changed = false;
        for member in &mut self.members {
            let Some(view) = self.sessions.iter().find(|v| v.session.id == member.id) else {
                continue;
            };
            let session = &view.session;
            let status = member_status(
                session,
                &view.overview,
                route.as_ref(),
                live_children(&self.sessions, &member.id),
                &self.names,
            );
            if status != member.status
                || session.state != member.session_state
                || session.interrupt_cause != member.interrupt_cause
                || session.permission != member.permission
            {
                member.status = status;
                member.session_state = session.state;
                member.interrupt_cause = session.interrupt_cause;
                member.permission = session.permission;
                changed = true;
            }
        }
        changed
    }

    /// Reads every member's newest exchange again from the items. Returns
    /// true when any member's changed.
    fn refresh_latest(&mut self) -> bool {
        let latest: Vec<Option<Exchange>> = self
            .members
            .iter()
            .map(|member| newest_exchange(self, &member.id))
            .collect();
        let mut changed = false;
        for (member, latest) in self.members.iter_mut().zip(latest) {
            if member.latest != latest {
                member.latest = latest;
                changed = true;
            }
        }
        changed
    }

    fn view_mut(&mut self, id: &str) -> Option<&mut SessionView> {
        self.sessions.iter_mut().find(|view| view.session.id == id)
    }

    /// Applies the durable event `seq` that `session_id` wrote, and returns
    /// what it changed.
    pub fn apply(&mut self, seq: i64, session_id: &str, event: &Event) -> CrewChange {
        let is_root = session_id == self.root_id;
        let question = self.question.clone();
        match event {
            Event::Message { message, at_ms } => {
                if let Some(view) = self.view_mut(session_id) {
                    view.overview.asking =
                        matches!(message.block, Block::Ask(Ask { answer: None, .. }));
                }
                // Any message of the root closes its open question; an open
                // ask sets it again below.
                if is_root {
                    self.question = None;
                }
                self.apply_message(&seq.to_string(), session_id, message, *at_ms);
            }
            Event::Activity { phase, at_ms } => {
                if let Some(view) = self.view_mut(session_id) {
                    view.overview.activity = Some(ActivityAt {
                        at_ms: *at_ms,
                        phase: phase.clone(),
                    });
                }
            }
            Event::Todos { items, .. } if is_root => {
                self.set_tasks(items);
                self.change.tasks = true;
            }
            // Only an interrupt carries a cause. The store keeps the recorded
            // cause across later state changes, so the row's cause stays.
            Event::State {
                state,
                interrupt_cause,
                ..
            } => {
                if let Some(view) = self.view_mut(session_id) {
                    view.session.state = *state;
                    if interrupt_cause.is_some() {
                        view.session.interrupt_cause = *interrupt_cause;
                    }
                }
            }
            Event::Permission { permission, .. } => {
                if let Some(view) = self.view_mut(session_id) {
                    view.session.permission = *permission;
                }
            }
            Event::Decision { decision, at_ms } => {
                self.apply_decision(&seq.to_string(), session_id, decision, *at_ms);
            }
            Event::Error { at_ms, code, text } => {
                self.push(
                    &seq.to_string(),
                    session_id,
                    *at_ms,
                    ItemBody::Error {
                        code: code.clone(),
                        text: text.clone(),
                    },
                );
            }
            _ => {}
        }
        self.change.question = self.question != question;
        if self.change.items.iter().any(|id| {
            self.item(id).is_some_and(|item| {
                matches!(
                    item.body,
                    ItemBody::Order(_) | ItemBody::Report { .. } | ItemBody::Received { .. }
                )
            })
        }) {
            self.change.members |= self.refresh_latest();
        }
        if matches!(
            event,
            Event::Message { .. }
                | Event::Activity { .. }
                | Event::State { .. }
                | Event::Permission { .. }
        ) {
            self.change.members |= self.refresh_members();
        }
        std::mem::take(&mut self.change)
    }

    fn apply_message(&mut self, id: &str, session_id: &str, message: &Message, at_ms: Option<u64>) {
        let is_root = session_id == self.root_id;
        match (&message.role, &message.block) {
            (Role::User, Block::Text { text }) if is_root && text == USER_REJECTED_TEXT => {
                self.push(id, session_id, at_ms, ItemBody::Rejected);
            }
            (Role::User, Block::Text { text }) => {
                if self.answer_open_ask(session_id, text) {
                    if is_root {
                        self.push_flow(
                            id,
                            session_id,
                            at_ms,
                            Flow::new(Party::You, Party::member(session_id)),
                            ItemBody::Answer { text: text.clone() },
                        );
                    }
                    return;
                }
                let received = ItemBody::Received { text: text.clone() };
                // A text a child receives is an order, which is in the flow as
                // the parent's order item.
                if is_root {
                    let flow = Flow::new(Party::You, Party::member(session_id));
                    self.push_flow(id, session_id, at_ms, flow, received);
                } else {
                    self.push(id, session_id, at_ms, received);
                }
            }
            (Role::Assistant, Block::Text { text }) => {
                if !text.trim().is_empty() {
                    self.push(id, session_id, at_ms, ItemBody::Text { text: text.clone() });
                }
            }
            (
                _,
                Block::ToolCall {
                    id: call,
                    name,
                    args,
                    ..
                },
            ) => {
                self.apply_call(id, session_id, call, name, args, at_ms);
            }
            (
                _,
                Block::ToolResult {
                    id: call,
                    name,
                    is_error,
                    content,
                },
            ) => self.apply_result(session_id, call, name, *is_error, content),
            (_, Block::Ask(ask)) => {
                let origin = ask_origin(ask.origin.as_deref(), ask.child_id.as_deref(), session_id);
                self.apply_ask(id, session_id, ask, origin, at_ms)
            }
            (
                _,
                Block::ChildEvent {
                    child_id,
                    kind,
                    text,
                    origin,
                },
            ) => {
                // The event follows every open order to the child in this
                // thread, so each of them ends with it.
                for item in &mut self.items {
                    let written = item.written_by(session_id);
                    if let ItemBody::Order(order) = &mut item.body
                        && written
                        && order.outcome.is_none()
                        && order.child.as_deref() == Some(child_id.as_str())
                    {
                        order.outcome = Some((*kind).into());
                        self.change.items.push(item.id.clone());
                    }
                }
                // A child's question is its own question item, so only its
                // reports and failures are drawn in its thread too.
                let mut threads = vec![session_id.to_string()];
                if *kind != ChildEventKind::Ask {
                    threads.push(child_id.clone());
                }
                self.push_item(Item {
                    id: id.to_string(),
                    author: child_id.clone(),
                    threads,
                    at_ms,
                    flow: Some(Flow::new(
                        Party::member(child_id),
                        Party::member(session_id),
                    )),
                    body: ItemBody::Report {
                        child: child_id.clone(),
                        kind: *kind,
                        text: text.clone(),
                        origin: origin.clone(),
                    },
                });
            }
            (_, Block::ContextCleared { reason, .. }) => {
                self.push(
                    id,
                    session_id,
                    at_ms,
                    ItemBody::Cleared {
                        reason: reason.clone(),
                    },
                );
            }
            _ => {}
        }
    }

    /// Adds the decision's item, or replaces the decision in the item that
    /// already holds it: a later event carries the same decision with its new
    /// state.
    fn apply_decision(
        &mut self,
        id: &str,
        session_id: &str,
        decision: &Decision,
        at_ms: Option<u64>,
    ) {
        let mut decisions = std::mem::take(&mut self.decisions.decisions);
        decisions.retain(|held| held.id != decision.id);
        decisions.push(decision.clone());
        self.decisions = tree_decisions(decisions);
        self.change.decisions = true;
        let held = self.items.iter_mut().find(|item| {
            matches!(&item.body, ItemBody::Decision { decision: held } if held.id == decision.id)
        });
        if let Some(item) = held {
            item.body = ItemBody::Decision {
                decision: decision.clone(),
            };
            self.change.items.push(item.id.clone());
            return;
        }
        self.push(
            id,
            session_id,
            at_ms,
            ItemBody::Decision {
                decision: decision.clone(),
            },
        );
    }

    /// Fills the thread's open question with `text` when the question is the
    /// thread's newest item and the member asked it itself. A passed-on
    /// question is answered by the store, not by a text in this thread.
    fn answer_open_ask(&mut self, thread: &str, text: &str) -> bool {
        let newest = self
            .items
            .iter_mut()
            .rev()
            .filter(|item| item.written_by(thread))
            .find(|item| !matches!(item.body, ItemBody::Tools { .. }));
        let Some(Item {
            id,
            body:
                ItemBody::Question {
                    raised_from: None,
                    answer: slot @ None,
                    ..
                },
            ..
        }) = newest
        else {
            return false;
        };
        *slot = Some(text.to_string());
        self.change.items.push(id.clone());
        true
    }

    fn apply_ask(&mut self, id: &str, thread: &str, ask: &Ask, origin: &str, at_ms: Option<u64>) {
        let is_root = thread == self.root_id;
        if let Some(answer) = &ask.answer {
            // The store records an answer by appending the answered ask again;
            // it fills the ask it answers. An ask the answer's text already
            // filled takes the reader's answer to each question from it.
            let open = self.items.iter_mut().rev().find_map(|item| {
                let written = item.written_by(thread);
                match &mut item.body {
                    ItemBody::Question {
                        questions,
                        answer: slot,
                        answers,
                        ..
                    } if written
                        && *questions == ask.questions
                        && (slot.is_none() || answers.is_empty() && !ask.answers.is_empty()) =>
                    {
                        Some((&item.id, slot, answers))
                    }
                    _ => None,
                }
            });
            if let Some((item_id, slot, answers)) = open {
                let delivered = slot.is_some();
                slot.get_or_insert_with(|| answer.clone());
                answers.clone_from(&ask.answers);
                self.change.items.push(item_id.clone());
                if is_root && !delivered {
                    self.push_flow(
                        id,
                        thread,
                        at_ms,
                        Flow::new(Party::You, Party::member(origin)),
                        ItemBody::Answer {
                            text: answer.clone(),
                        },
                    );
                }
                return;
            }
        }
        if is_root && ask.answer.is_none() {
            self.question = Some(OpenQuestion {
                item_id: id.to_string(),
                origin: origin.to_string(),
            });
        }
        let question = ItemBody::Question {
            questions: ask.questions.clone(),
            raised_from: ask.child_id.clone(),
            origin: Some(origin.to_string()),
            path: path_to_root(&self.members, origin),
            answer: ask.answer.clone(),
            answers: ask.answers.clone(),
        };
        // A child's question to its parent is in the flow as the parent's
        // report of kind ask.
        if is_root {
            let flow = Flow::new(Party::member(origin), Party::You);
            self.push_flow(id, thread, at_ms, flow, question);
        } else {
            self.push(id, thread, at_ms, question);
        }
    }

    fn apply_call(
        &mut self,
        id: &str,
        session_id: &str,
        call: &str,
        name: &str,
        args: &Value,
        at_ms: Option<u64>,
    ) {
        let text = |key: &str| args[key].as_str().unwrap_or_default().to_string();
        match name {
            "spawn" => self.push_flow(
                id,
                session_id,
                at_ms,
                Flow::new(
                    Party::member(session_id),
                    Party::Persona {
                        name: text("persona"),
                    },
                ),
                ItemBody::Order(Order {
                    child: None,
                    persona: Some(text("persona")),
                    text: text("instructions"),
                    outcome: None,
                    call_id: call.to_string(),
                }),
            ),
            "message_child" => self.push_flow(
                id,
                session_id,
                at_ms,
                Flow::new(Party::member(session_id), Party::member(&text("id"))),
                ItemBody::Order(Order {
                    child: Some(text("id")),
                    persona: None,
                    text: text("text"),
                    outcome: None,
                    call_id: call.to_string(),
                }),
            ),
            "edit" | "file_write" => {
                let key = call_key(session_id, call);
                let written = if name == "edit" {
                    text("new")
                } else {
                    text("content")
                };
                self.now = Some(NowEdit {
                    by: session_id.to_string(),
                    path: text("path"),
                    tail: last_lines(&written, 2),
                    finished: false,
                    call: key.clone(),
                });
                self.change.now = true;
                if self.pending.len() >= MAX_PENDING_CALLS {
                    self.pending.clear();
                }
                self.pending.insert(
                    key,
                    PendingCall {
                        by: session_id.to_string(),
                        name: name.to_string(),
                        args: args.clone(),
                        item: id.to_string(),
                    },
                );
                self.push(
                    id,
                    session_id,
                    at_ms,
                    ItemBody::Diff {
                        path: text("path"),
                        added: None,
                        removed: None,
                        failed: false,
                        diff: call_diff(name, args, MAX_ITEM_DIFF_LINES),
                    },
                );
            }
            "ask" => {}
            _ => self.fold(id, session_id, name, args, at_ms),
        }
    }

    fn apply_result(
        &mut self,
        session_id: &str,
        call: &str,
        name: &str,
        is_error: bool,
        content: &Value,
    ) {
        match name {
            // A spawn's result names the child its order went to; a failed
            // call means the order never reached a child.
            "spawn" | "message_child" => {
                let item = self.items.iter_mut().rev().find(|item| {
                    item.written_by(session_id)
                        && matches!(&item.body, ItemBody::Order(order) if order.call_id == call)
                });
                let Some(Item {
                    id: item_id,
                    flow,
                    body: ItemBody::Order(order),
                    ..
                }) = item
                else {
                    return;
                };
                if is_error {
                    order.outcome = Some(OrderOutcome::Failed);
                } else if name == "spawn" {
                    order.child = content["child_id"].as_str().map(str::to_string);
                    if let (Some(child), Some(flow)) = (&order.child, flow) {
                        flow.to = Party::member(child);
                    }
                }
                self.change.items.push(item_id.clone());
            }
            "edit" | "file_write" => {
                let key = call_key(session_id, call);
                let Some(pending) = self.pending.remove(&key) else {
                    return;
                };
                if let Some(now) = &mut self.now
                    && now.call == key
                {
                    now.finished = true;
                    self.change.now = true;
                }
                let Some(Item {
                    id: item_id,
                    body:
                        ItemBody::Diff {
                            added,
                            removed,
                            failed,
                            ..
                        },
                    ..
                }) = self
                    .items
                    .iter_mut()
                    .rev()
                    .find(|item| item.id == pending.item)
                else {
                    return;
                };
                if is_error {
                    *failed = true;
                } else {
                    *added = Some(content["added"].as_u64().unwrap_or(0));
                    *removed = Some(content["removed"].as_u64().unwrap_or(0));
                }
                self.change.items.push(item_id.clone());
            }
            _ => {}
        }
    }

    /// Counts a tool call into the thread's tools item. Only a tools item
    /// that is the thread's newest item counts it, so any other item of the
    /// thread starts a new one.
    fn fold(&mut self, id: &str, thread: &str, name: &str, args: &Value, at_ms: Option<u64>) {
        let kind = fold_item(name);
        let call = FoldCall {
            name: name.to_string(),
            target: tool_target(name, args),
        };
        let newest = self
            .items
            .iter_mut()
            .rev()
            .find(|item| item.written_by(thread));
        if let Some(Item {
            id: item_id,
            body:
                ItemBody::Tools {
                    text,
                    calls,
                    more_calls,
                    counts,
                },
            ..
        }) = newest
        {
            match counts.iter_mut().find(|(each, _)| *each == kind) {
                Some((_, count)) => *count += 1,
                None => counts.push((kind, 1)),
            }
            if calls.len() < MAX_FOLD_CALLS {
                calls.push(call);
            } else {
                *more_calls += 1;
            }
            *text = fold_text(counts);
            self.change.items.push(item_id.clone());
            return;
        }
        let counts = vec![(kind, 1)];
        self.push(
            id,
            thread,
            at_ms,
            ItemBody::Tools {
                text: fold_text(&counts),
                calls: vec![call],
                more_calls: 0,
                counts,
            },
        );
    }

    /// Adds an item that `thread` wrote and only its thread draws.
    fn push(&mut self, id: &str, thread: &str, at_ms: Option<u64>, body: ItemBody) {
        self.push_item(Item {
            id: id.to_string(),
            author: thread.to_string(),
            threads: vec![thread.to_string()],
            at_ms,
            flow: None,
            body,
        });
    }

    /// Adds an item that `thread` wrote, only its thread draws, and the Flow
    /// view lists.
    fn push_flow(
        &mut self,
        id: &str,
        thread: &str,
        at_ms: Option<u64>,
        flow: Flow,
        body: ItemBody,
    ) {
        self.push_item(Item {
            id: id.to_string(),
            author: thread.to_string(),
            threads: vec![thread.to_string()],
            at_ms,
            flow: Some(flow),
            body,
        });
    }

    fn push_item(&mut self, item: Item) {
        if self.items.len() >= MAX_CHAT_ENTRIES {
            self.items.remove(0);
        }
        self.change.items.push(item.id.clone());
        self.items.push(item);
    }
}

/// The items the thread of member `id` draws, oldest first.
pub fn thread_items<'a>(items: &'a [Item], id: &'a str) -> impl Iterator<Item = &'a Item> {
    items
        .iter()
        .filter(move |item| item.threads.iter().any(|thread| thread == id))
}

/// Where a member's questions and reports go: the reader for the root `root_id`,
/// the parent for a child. None for a session `members` does not list.
pub fn upward(members: &[Member], root_id: &str, id: &str) -> Option<Party> {
    if id == root_id {
        return Some(Party::You);
    }
    members
        .iter()
        .find(|member| member.id == id)?
        .parent_id
        .as_deref()
        .map(Party::member)
}

/// The sessions from `id` up its `parent_id` chain to the root, `id` first.
/// A chain longer than the crew is cut there, so a loop in the list ends.
pub fn path_to_root(members: &[Member], id: &str) -> Vec<String> {
    let mut path = vec![id.to_string()];
    while path.len() <= members.len() {
        let current = path.last().map(String::as_str).unwrap_or_default();
        let Some(parent) = members
            .iter()
            .find(|member| member.id == current)
            .and_then(|member| member.parent_id.clone())
        else {
            break;
        };
        path.push(parent);
    }
    path
}

/// The sessions a passed-on question climbs while the root waits on it: the
/// origin leaf first, the root last. Empty when the root waits on none.
#[cfg(test)]
fn question_path(crew: &Crew) -> Vec<String> {
    crew.question_route()
        .map(|route| route.path)
        .unwrap_or_default()
}

/// What an order row shows after the child's tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OrderState {
    /// A spawn whose result has not named its child yet.
    Starting,
    /// The child's state word, until its next event.
    Live(StateWord),
    Ended(OrderOutcome),
}

impl OrderState {
    pub fn text(self) -> &'static str {
        match self {
            OrderState::Starting => "starting",
            OrderState::Live(word) => word.text(),
            OrderState::Ended(OrderOutcome::Done) => "done",
            OrderState::Ended(OrderOutcome::Asked) => "asked",
            OrderState::Ended(OrderOutcome::Failed) => "failed",
        }
    }
}

pub fn order_state(members: &[Member], order: &Order) -> OrderState {
    if let Some(outcome) = order.outcome {
        return OrderState::Ended(outcome);
    }
    let Some(child) = &order.child else {
        return OrderState::Starting;
    };
    // A child the crew does not list yet has just been started.
    OrderState::Live(
        members
            .iter()
            .find(|member| &member.id == child)
            .map_or(StateWord::Working, |member| member.status.word),
    )
}

/// What passes between two parties of a tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FlowKind {
    Order,
    Report,
    /// A child's question to its parent.
    Ask,
    Failure,
    /// A member's own question.
    Question,
    Answer,
}

impl FlowKind {
    pub fn label(self) -> &'static str {
        match self {
            FlowKind::Order => "order",
            FlowKind::Report => "reported",
            FlowKind::Ask => "asked",
            FlowKind::Failure => "failed",
            FlowKind::Question => "asks",
            FlowKind::Answer => "answer",
        }
    }
}

impl From<ChildEventKind> for FlowKind {
    fn from(kind: ChildEventKind) -> Self {
        match kind {
            ChildEventKind::Report => FlowKind::Report,
            ChildEventKind::Ask => FlowKind::Ask,
            ChildEventKind::Failure => FlowKind::Failure,
        }
    }
}

/// The newest order a member received or report it sent; for the root, the
/// reader's newest message.
pub fn newest_exchange(crew: &Crew, id: &str) -> Option<Exchange> {
    let is_root = id == crew.root_id;
    let (kind, text) = crew.items.iter().rev().find_map(|item| match &item.body {
        ItemBody::Order(order) if order.child.as_deref() == Some(id) => {
            Some((FlowKind::Order, order.text.as_str()))
        }
        ItemBody::Report {
            child, kind, text, ..
        } if child == id => Some(((*kind).into(), text.as_str())),
        ItemBody::Received { text } if is_root && item.written_by(id) => {
            Some((FlowKind::Order, text.as_str()))
        }
        _ => None,
    })?;
    let first = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    Some(Exchange {
        kind,
        text: clip(first, QUESTION_CAPTION_CHARS),
    })
}

/// Tool call ids come from the provider, so the session is part of the key.
fn call_key(session_id: &str, id: &str) -> String {
    format!("{session_id}/{id}")
}

fn last_lines(text: &str, count: usize) -> Vec<String> {
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    lines[lines.len().saturating_sub(count)..]
        .iter()
        .map(|line| line.to_string())
        .collect()
}

fn fold_item(name: &str) -> FoldItem {
    match name {
        "file_read" | "history_read" => FoldItem::Read,
        "grep" | "glob" => FoldItem::Search,
        "shell" => FoldItem::Shell,
        "webfetch" => FoldItem::Fetch,
        "skill" => FoldItem::Skill,
        "todowrite" => FoldItem::Tasks,
        _ => FoldItem::Other,
    }
}

fn counted(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// A folded line's text, each kind in the order it first came: "read 4 files
/// · ran 1 command".
pub fn fold_text(items: &[(FoldItem, usize)]) -> String {
    items
        .iter()
        .map(|(item, count)| match item {
            FoldItem::Read => format!("read {}", counted(*count, "file", "files")),
            FoldItem::Search => format!("searched {}", counted(*count, "time", "times")),
            FoldItem::Shell => format!("ran {}", counted(*count, "command", "commands")),
            FoldItem::Fetch => format!("fetched {}", counted(*count, "page", "pages")),
            FoldItem::Skill => format!("loaded {}", counted(*count, "skill", "skills")),
            FoldItem::Tasks => "updated the task list".to_string(),
            FoldItem::Other => format!("used {}", counted(*count, "tool", "tools")),
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

/// What a tool call works on, read from its arguments: a path, the first line
/// of a command, a pattern, a URL, a skill, a persona, or a child. None for a
/// tool with no such argument, such as an MCP tool.
pub fn tool_target(name: &str, args: &Value) -> Option<String> {
    let key = match name {
        "file_read" | "file_write" | "edit" => "path",
        "shell" => "command",
        "grep" | "glob" => "pattern",
        "webfetch" => "url",
        "skill" => "name",
        "spawn" => "persona",
        "message_child" => "id",
        "history_read" => "op",
        _ => return None,
    };
    let text = args.get(key)?.as_str()?;
    let line = text.lines().find(|line| !line.trim().is_empty())?.trim();
    Some(line.chars().take(TOOL_TARGET_MAX_CHARS).collect())
}

/// The lines an edit changed: every non-empty line of the old text, then of
/// the new text, at most `max_lines`, each cut to `MAX_DIFF_LINE_CHARS`. The
/// lines past the cap are counted, not kept.
pub fn edit_diff(old: &str, new: &str, max_lines: usize) -> Diff {
    let changed = || {
        let removed = old
            .lines()
            .filter(|line| !line.is_empty())
            .map(|line| (false, line));
        let added = new
            .lines()
            .filter(|line| !line.is_empty())
            .map(|line| (true, line));
        removed.chain(added)
    };
    let lines = changed()
        .take(max_lines)
        .map(|(added, text)| DiffLine {
            added,
            text: clip(text, MAX_DIFF_LINE_CHARS),
        })
        .collect();
    Diff {
        lines,
        more: changed().skip(max_lines).count(),
    }
}

pub fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut clipped: String = text.chars().take(max.saturating_sub(1)).collect();
    clipped.push('…');
    clipped
}

/// Builders of sessions, events and crews for the crew's tests and its
/// clients' tests.
#[cfg(any(test, feature = "test-support"))]
pub mod fixtures {
    use serde_json::Value;

    use super::Crew;
    use crate::ask::Ask;
    use crate::ask::Question;
    use crate::session::Block;
    use crate::session::ChildEventKind;
    use crate::session::Event;
    use crate::session::Message;
    use crate::session::Permission;
    use crate::session::Role;
    use crate::session::Session;
    use crate::session::SessionOverview;
    use crate::session::SessionState;
    use crate::session::SessionView;

    /// A running session `id` of tree `owner`, under `parent`.
    pub fn view(id: &str, owner: &str, parent: Option<&str>, persona: &str) -> SessionView {
        SessionView {
            session: Session {
                id: id.into(),
                node: "n1".into(),
                repo_url: None,
                git_ref: None,
                dir: "/work".into(),
                model: "m".into(),
                persona: Some(persona.into()),
                parent_id: parent.map(str::to_string),
                owner_id: owner.into(),
                permission: Permission::ReadWrite,
                allowed_tools: "*".into(),
                mcp_servers: "".into(),
                state: SessionState::Running,
                interrupt_cause: None,
                created_at_secs: 0,
                prompt: None,
                summary: None,
            },
            overview: SessionOverview::default(),
        }
    }

    pub fn message(role: Role, block: Block) -> Event {
        Event::Message {
            at_ms: None,
            message: Message { role, block },
        }
    }

    pub fn call(id: &str, name: &str, args: Value) -> Event {
        message(
            Role::Assistant,
            Block::ToolCall {
                id: id.into(),
                name: name.into(),
                args,
                continues_completion: false,
            },
        )
    }

    pub fn result(id: &str, name: &str, content: Value) -> Event {
        message(
            Role::User,
            Block::ToolResult {
                id: id.into(),
                name: name.into(),
                is_error: false,
                content,
            },
        )
    }

    pub fn text(role: Role, text: &str) -> Event {
        message(role, Block::Text { text: text.into() })
    }

    pub fn child_event(
        child: &str,
        kind: ChildEventKind,
        text: &str,
        origin: Option<&str>,
    ) -> Event {
        message(
            Role::Assistant,
            Block::ChildEvent {
                child_id: child.into(),
                kind,
                text: text.into(),
                origin: origin.map(str::to_string),
            },
        )
    }

    /// A question whose own asker is `origin`, passed on from `child_id`.
    pub fn ask(text: &str, child_id: Option<&str>, origin: &str, answer: Option<&str>) -> Event {
        message(
            Role::Assistant,
            Block::Ask(Ask {
                child_id: child_id.map(str::to_string),
                answer: answer.map(str::to_string),
                origin: Some(origin.into()),
                ..Ask::new(vec![Question {
                    message: text.into(),
                    options: vec![],
                }])
            }),
        )
    }

    /// A crew of a lead `root` and one builder `child`, both running.
    pub fn crew() -> Crew {
        let mut crew = Crew::new("root");
        crew.set_sessions(
            &[
                view("root", "root", None, "lead"),
                view("child", "root", Some("root"), "builder"),
            ],
            None,
        );
        crew
    }

    /// A crew three deep: lead `root`, builder `mid` under it, researcher
    /// `leaf` under `mid`, all running.
    pub fn deep_crew() -> Crew {
        let mut mid = view("mid", "root", Some("root"), "builder");
        mid.session.created_at_secs = 1;
        let mut leaf = view("leaf", "root", Some("mid"), "researcher");
        leaf.session.created_at_secs = 2;
        let mut crew = Crew::new("root");
        crew.set_sessions(&[view("root", "root", None, "lead"), mid, leaf], None);
        crew
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::fixtures::*;
    use super::*;

    /// One frame of each kind.
    pub(crate) fn one_of_each_crew_frame() -> Vec<CrewFrame<'static>> {
        let item = Item {
            id: "1".into(),
            author: "root".into(),
            threads: vec!["root".into()],
            at_ms: Some(1),
            flow: None,
            body: ItemBody::Text { text: "hi".into() },
        };
        let file = FileChange {
            path: "a.rs".into(),
            op: FileOp::Edited,
            lines: Some((1, 2)),
            by: "root".into(),
            at_ms: Some(1),
            diff: Diff::default(),
        };
        vec![
            CrewFrame::Snapshot(Cow::Owned(Crew::new("root").view())),
            CrewFrame::Members(Cow::Owned(Vec::new())),
            CrewFrame::Cost(1.5),
            CrewFrame::Item(Cow::Owned(item)),
            CrewFrame::Tasks(Cow::Owned(Vec::new())),
            CrewFrame::File(Cow::Owned(file)),
            CrewFrame::Now(Cow::Owned(None)),
            CrewFrame::Question(None),
            CrewFrame::Decisions(Cow::Owned(TreeDecisions::default())),
            CrewFrame::Delta(CrewDelta {
                member: "root".into(),
                text: "he".into(),
            }),
            CrewFrame::Ended(CrewEnded {}),
        ]
    }

    #[test]
    fn a_crew_frame_is_its_name_and_its_body() {
        for frame in one_of_each_crew_frame() {
            let value = serde_json::to_value(&frame).unwrap();
            assert_eq!(value["event"], frame.name());
            let data = value["data"].to_string();
            assert_eq!(CrewFrame::parse(frame.name(), &data), Some(frame));
        }
        assert_eq!(
            CrewFrame::parse("ended", "{}"),
            Some(CrewFrame::Ended(CrewEnded {}))
        );
        assert_eq!(CrewFrame::parse("unknown", "{}"), None);
    }

    fn bodies<'a>(items: impl Iterator<Item = &'a Item>) -> Vec<&'a ItemBody> {
        items.map(|item| &item.body).collect()
    }

    fn orders(crew: &Crew) -> Vec<&Order> {
        crew.items
            .iter()
            .filter_map(|item| match &item.body {
                ItemBody::Order(order) => Some(order),
                _ => None,
            })
            .collect()
    }

    fn words(crew: &Crew) -> Vec<StateWord> {
        crew.members.iter().map(|m| m.status.word).collect()
    }

    fn activity(name: &str, target: Option<&str>) -> Event {
        Event::Activity {
            at_ms: 7,
            phase: ActivityPhase::ToolStarted {
                name: name.into(),
                target: target.map(str::to_string),
            },
        }
    }

    fn state(state: SessionState) -> Event {
        Event::State {
            at_ms: None,
            state,
            interrupt_cause: None,
        }
    }

    #[test]
    fn crew_members_put_the_root_first_and_number_a_repeated_persona() {
        let mut second = view("b2", "root", Some("root"), "builder");
        second.session.created_at_secs = 5;
        let mut first = view("b1", "root", Some("root"), "builder");
        first.session.created_at_secs = 1;
        let mut root = view("root", "root", None, "lead");
        root.session.state = SessionState::WaitingForInput;
        let members = crew_members(
            "root",
            &[second, view("other", "other", None, "lead"), first, root],
            None,
        );
        let names: Vec<&str> = members.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, vec!["Lead", "Builder 1", "Builder 2"]);
        assert_eq!(members[0].status.caption, "waiting on 2");
    }

    #[test]
    fn a_members_brief_is_the_first_line_of_its_prompt() {
        let mut root = view("root", "root", None, "lead");
        root.session.prompt = Some(format!("\n  \n  look around {}\nthen fix", "x".repeat(80)));
        let mut child = view("child", "root", Some("root"), "builder");
        child.session.prompt = Some("  \n".into());
        let members = crew_members("root", &[root, child], None);
        let brief = members[0].brief.as_deref().unwrap();
        assert!(brief.starts_with("look around x"), "{brief}");
        assert!(brief.chars().count() <= MEMBER_BRIEF_CHARS, "{brief}");
        assert_eq!(members[1].brief, None, "a blank prompt gives no brief");
    }

    #[test]
    fn a_session_without_a_persona_takes_the_default() {
        let mut root = view("root", "root", None, "x");
        root.session.persona = None;
        let members = crew_members("root", std::slice::from_ref(&root), Some("architect"));
        assert_eq!(members[0].persona, "architect");
        let members = crew_members("root", &[root], None);
        assert_eq!(members[0].persona, "lead");
    }

    #[test]
    fn a_crews_cost_sums_its_members() {
        let mut root = view("root", "root", None, "lead");
        root.overview.cost = 1.25;
        let mut child = view("child", "root", Some("root"), "builder");
        child.overview.cost = 0.5;
        let mut crew = Crew::new("root");
        crew.set_sessions(&[root, child], None);
        assert_eq!(crew.view().cost, 1.75);
    }

    #[test]
    fn a_member_carries_its_session_row_and_cost() {
        let mut root = view("root", "root", None, "lead");
        root.session.summary = Some("ports the parser".into());
        root.session.created_at_secs = 9;
        root.overview.cost = 1.5;
        let member = &crew_members("root", &[root], None)[0];
        assert_eq!(
            (
                member.node.as_str(),
                member.dir.as_str(),
                member.model.as_str(),
                member.permission,
                member.summary.as_deref(),
                member.cost,
                member.created_at_secs,
                member.session_state,
            ),
            (
                "n1",
                "/work",
                "m",
                Permission::ReadWrite,
                Some("ports the parser"),
                1.5,
                9,
                SessionState::Running,
            )
        );
    }

    #[test]
    fn a_member_is_sent_without_an_avatar() {
        let members = crew_members("root", &[view("root", "root", None, "lead")], None);
        let wire = serde_json::to_value(&members[0]).unwrap();
        assert!(wire.get("avatar").is_none(), "{wire}");
    }

    fn status_of(view: &SessionView, live_children: usize) -> MemberStatus {
        member_status(&view.session, &view.overview, None, live_children, &[])
    }

    #[test]
    fn a_stopped_session_is_ready_or_done_and_a_creating_one_works() {
        let mut root = view("root", "root", None, "lead");
        let mut child = view("child", "root", Some("root"), "builder");
        root.session.state = SessionState::Stopped;
        child.session.state = SessionState::Stopped;
        assert_eq!(status_of(&root, 0).word, StateWord::Ready);
        assert_eq!(status_of(&child, 0).word, StateWord::Done);
        child.session.state = SessionState::Creating;
        assert_eq!(status_of(&child, 0).word, StateWord::Working);
    }

    #[test]
    fn a_message_child_caption_names_the_member() {
        let mut crew = crew();
        crew.apply(1, "root", &activity("message_child", Some("child")));
        assert_eq!(crew.members[0].status.caption, "messaging Builder");
        crew.apply(2, "root", &activity("message_child", Some("0123456789")));
        assert_eq!(
            crew.members[0].status.caption, "messaging 01234567",
            "a session the crew does not list is named by its short id"
        );
        let mut root = view("root", "root", None, "lead");
        let mut child = view("child", "root", Some("root"), "builder");
        root.overview.activity = Some(ActivityAt {
            at_ms: 1,
            phase: ActivityPhase::ToolStarted {
                name: "message_child".into(),
                target: Some("child".into()),
            },
        });
        child.session.created_at_secs = 1;
        let members = crew_members("root", &[root, child], None);
        assert_eq!(members[0].status.caption, "messaging Builder");
    }

    #[test]
    fn state_and_permission_events_update_the_member() {
        let mut crew = crew();
        let mut child = view("child", "root", Some("root"), "builder");
        child.session.state = SessionState::Interrupted;
        child.session.interrupt_cause = Some(InterruptCause::Crash);
        crew.set_sessions(&[view("root", "root", None, "lead"), child], None);
        assert_eq!(crew.members[1].interrupt_cause, Some(InterruptCause::Crash));
        assert_eq!(crew.members[1].status.word, StateWord::Stopped);

        let change = crew.apply(1, "child", &state(SessionState::Running));
        assert!(change.members);
        assert_eq!(crew.members[1].status.word, StateWord::Working);

        let change = crew.apply(
            2,
            "child",
            &Event::Permission {
                at_ms: None,
                permission: Permission::ReadOnly,
            },
        );
        assert!(change.members);
        assert_eq!(crew.members[1].permission, Permission::ReadOnly);
    }

    #[test]
    fn an_interrupt_event_shows_a_crash_before_the_next_poll() {
        let mut crew = crew();
        let interrupted = |cause| Event::State {
            at_ms: None,
            state: SessionState::Interrupted,
            interrupt_cause: Some(cause),
        };
        let change = crew.apply(1, "child", &interrupted(InterruptCause::Crash));
        assert!(change.members);
        assert_eq!(crew.members[1].status.word, StateWord::Stopped);
        assert_eq!(crew.members[1].interrupt_cause, Some(InterruptCause::Crash));

        crew.apply(2, "child", &state(SessionState::Running));
        assert_eq!(
            crew.members[1].interrupt_cause,
            Some(InterruptCause::Crash),
            "a later state change keeps the recorded cause"
        );
        crew.apply(3, "child", &interrupted(InterruptCause::User));
        assert_eq!(crew.members[1].status.word, StateWord::Done);
    }

    #[test]
    fn an_order_starts_only_until_it_names_its_child() {
        let mut crew = crew();
        crew.apply(
            1,
            "root",
            &call("1", "message_child", json!({"id": "new", "text": "go"})),
        );
        assert_eq!(
            order_state(&crew.members, orders(&crew)[0]),
            OrderState::Live(StateWord::Working),
            "a child the crew does not list yet has just started"
        );
    }

    #[test]
    fn an_interrupt_by_the_reader_is_ready_or_done_and_a_crash_is_stopped() {
        let mut root = view("root", "root", None, "lead");
        let mut child = view("child", "root", Some("root"), "builder");
        for view in [&mut root, &mut child] {
            view.session.state = SessionState::Interrupted;
            view.session.interrupt_cause = Some(InterruptCause::User);
        }
        assert_eq!(status_of(&root, 0).word, StateWord::Ready);
        assert_eq!(status_of(&root, 0).state, MemberState::Idle);
        assert_eq!(status_of(&child, 0).word, StateWord::Done);
        assert_eq!(status_of(&child, 0).caption, "done");

        child.session.interrupt_cause = Some(InterruptCause::Crash);
        let crashed = status_of(&child, 0);
        assert_eq!(
            (crashed.state, crashed.word, crashed.caption.as_str()),
            (MemberState::Stopped, StateWord::Stopped, "stopped")
        );
    }

    #[test]
    fn a_root_with_nothing_to_do_is_ready_and_waits_on_its_live_children() {
        let mut root = view("root", "root", None, "lead");
        root.session.state = SessionState::WaitingForInput;
        let idle = status_of(&root, 0);
        assert_eq!(
            (idle.word, idle.caption.as_str()),
            (StateWord::Ready, "ready")
        );
        let waiting = status_of(&root, 2);
        assert_eq!(
            (waiting.state, waiting.word, waiting.caption.as_str()),
            (MemberState::Waiting, StateWord::Waiting, "waiting on 2")
        );
    }

    #[test]
    fn a_roots_own_question_needs_you_and_a_childs_question_waits() {
        let mut root = view("root", "root", None, "lead");
        root.session.state = SessionState::WaitingForInput;
        root.overview.asking = true;
        let asking = status_of(&root, 0);
        assert_eq!(
            (asking.state, asking.word, asking.caption.as_str()),
            (MemberState::NeedsYou, StateWord::NeedsYou, "asks you")
        );

        let mut child = view("child", "root", Some("root"), "builder");
        child.session.state = SessionState::WaitingForInput;
        child.overview.asking = true;
        let asking = status_of(&child, 0);
        assert_eq!(
            (asking.state, asking.word, asking.caption.as_str()),
            (
                MemberState::Waiting,
                StateWord::Waiting,
                "waiting for its parent's answer"
            )
        );
    }

    #[test]
    fn a_working_member_is_captioned_by_its_newest_activity() {
        let mut child = view("child", "root", Some("root"), "builder");
        let idle = status_of(&child, 0);
        assert_eq!((idle.caption.as_str(), idle.since_ms), ("working", None));
        child.overview.activity = Some(ActivityAt {
            at_ms: 1234,
            phase: ActivityPhase::CompactionStarted { input_tokens: 1 },
        });
        let status = status_of(&child, 0);
        assert_eq!(
            (status.word, status.caption.as_str(), status.since_ms),
            (StateWord::Working, "tidying its notes", Some(1234))
        );
    }

    #[test]
    fn captions_name_what_a_tool_works_on() {
        let names = [MemberName {
            id: "child".into(),
            name: "Builder".into(),
        }];
        let started = |name: &str, target: Option<&str>| ActivityPhase::ToolStarted {
            name: name.into(),
            target: target.map(str::to_string),
        };
        let cases = [
            (started("edit", Some("src/winsw.ts")), "editing winsw.ts"),
            (started("file_write", Some("a/b.md")), "writing b.md"),
            (started("file_read", Some("README.md")), "reading README.md"),
            (started("grep", Some("fn main")), "searching for fn main"),
            (started("glob", Some("*.rs")), "looking for *.rs"),
            (started("shell", Some("npm test")), "running npm test"),
            (
                started("webfetch", Some("https://x.io")),
                "reading https://x.io",
            ),
            (started("skill", Some("tdd")), "loading skill tdd"),
            (started("spawn", Some("reviewer")), "starting a reviewer"),
            (started("message_child", Some("child")), "messaging Builder"),
            (
                started("message_child", Some("0123456789")),
                "messaging 01234567",
            ),
            (started("history_read", None), "reading history"),
            (started("ask", Some("push?")), "asking"),
            (started("todowrite", Some("3 tasks")), "updating tasks"),
            (started("lint", None), "using lint"),
            (ActivityPhase::WakeStarted, "thinking"),
            (
                ActivityPhase::CompactionFinished {
                    retired_messages: 1,
                },
                "tidying its notes",
            ),
        ];
        for (phase, expected) in cases {
            assert_eq!(
                activity_caption(&phase, &names).as_deref(),
                Some(expected),
                "{phase:?}"
            );
        }
        let dropped = ActivityPhase::WakeDropped { reason: "x".into() };
        assert_eq!(activity_caption(&dropped, &names), None);
    }

    #[test]
    fn events_keep_the_members_status_current() {
        let mut crew = crew();
        let change = crew.apply(1, "child", &activity("edit", Some("src/a.rs")));
        assert!(change.members);
        assert_eq!(crew.members[1].status.caption, "editing a.rs");
        assert_eq!(crew.members[1].status.since_ms, Some(7));

        assert!(
            !crew
                .apply(2, "child", &activity("edit", Some("src/a.rs")))
                .members
        );

        let change = crew.apply(3, "child", &state(SessionState::WaitingForInput));
        assert!(change.members);
        assert_eq!(crew.members[1].session_state, SessionState::WaitingForInput);
        assert_eq!(crew.members[1].status.word, StateWord::Done);

        // A poll with an older activity keeps the stream's newer one.
        let mut child = view("child", "root", Some("root"), "builder");
        child.session.state = SessionState::Running;
        child.overview.activity = Some(ActivityAt {
            at_ms: 1,
            phase: ActivityPhase::WakeStarted,
        });
        crew.set_sessions(&[view("root", "root", None, "lead"), child], None);
        assert_eq!(crew.members[1].status.caption, "editing a.rs");
    }

    #[test]
    fn the_chat_holds_the_roots_thread_only() {
        let mut crew = crew();
        crew.apply(1, "root", &text(Role::User, "please start"));
        crew.apply(2, "child", &text(Role::User, "build the parser"));
        crew.apply(3, "child", &text(Role::Assistant, "builder says"));
        crew.apply(4, "child", &call("1", "file_read", json!({"path": "a"})));
        crew.apply(5, "root", &text(Role::Assistant, "lead says"));
        assert_eq!(
            bodies(thread_items(&crew.items, "root")),
            vec![
                &ItemBody::Received {
                    text: "please start".into()
                },
                &ItemBody::Text {
                    text: "lead says".into()
                },
            ]
        );
        assert_eq!(
            crew.item("1").unwrap().flow,
            Some(Flow::new(Party::You, Party::member("root"))),
            "the reader's message is in the flow"
        );
        assert_eq!(crew.item("2").unwrap().flow, None);
        let child: Vec<&str> = thread_items(&crew.items, "child")
            .map(|item| item.id.as_str())
            .collect();
        assert_eq!(
            child,
            vec!["2", "3", "4"],
            "an item's id is its event's seq"
        );
        assert!(matches!(
            &crew.item("4").unwrap().body,
            ItemBody::Tools { text, .. } if text == "read 1 file"
        ));
    }

    #[test]
    fn an_order_names_its_child_and_ends_with_the_childs_next_report() {
        let mut crew = crew();
        let change = crew.apply(
            1,
            "root",
            &call(
                "1",
                "spawn",
                json!({"persona": "builder", "instructions": "build it\nwith tests"}),
            ),
        );
        assert_eq!(change.items, vec!["1"]);
        assert_eq!(
            order_state(&crew.members, orders(&crew)[0]),
            OrderState::Starting
        );
        assert_eq!(
            crew.item("1").unwrap().flow,
            Some(Flow::new(
                Party::member("root"),
                Party::Persona {
                    name: "builder".into(),
                }
            ))
        );

        let change = crew.apply(
            2,
            "root",
            &result("1", "spawn", json!({"child_id": "child"})),
        );
        assert_eq!(change.items, vec!["1"], "the result changes the order");
        assert_eq!(orders(&crew)[0].child.as_deref(), Some("child"));
        assert_eq!(
            crew.item("1").unwrap().flow,
            Some(Flow::new(Party::member("root"), Party::member("child")))
        );
        assert_eq!(
            order_state(&crew.members, orders(&crew)[0]),
            OrderState::Live(StateWord::Working)
        );

        let change = crew.apply(
            3,
            "root",
            &child_event("child", ChildEventKind::Report, "built", None),
        );
        assert_eq!(
            change.items,
            vec!["1", "3"],
            "the report sends the order again with its old id, then itself"
        );
        assert_eq!(
            order_state(&crew.members, orders(&crew)[0]),
            OrderState::Ended(OrderOutcome::Done)
        );

        crew.apply(
            4,
            "root",
            &call(
                "2",
                "message_child",
                json!({"id": "child", "text": "and docs"}),
            ),
        );
        assert_eq!(
            order_state(&crew.members, orders(&crew)[1]),
            OrderState::Live(StateWord::Working)
        );
        let change = crew.apply(
            5,
            "root",
            &child_event("child", ChildEventKind::Ask, "which docs?", Some("child")),
        );
        assert_eq!(change.items, vec!["4", "5"], "only the open order changes");
        let states: Vec<OrderState> = orders(&crew)
            .iter()
            .map(|o| order_state(&crew.members, o))
            .collect();
        assert_eq!(
            states,
            vec![
                OrderState::Ended(OrderOutcome::Done),
                OrderState::Ended(OrderOutcome::Asked)
            ],
            "an order that ended keeps its outcome"
        );
        crew.apply(
            6,
            "root",
            &call(
                "2b",
                "message_child",
                json!({"id": "child", "text": "use the wiki"}),
            ),
        );
        crew.apply(
            61,
            "root",
            &child_event("child", ChildEventKind::Failure, "crashed", None),
        );
        assert_eq!(
            order_state(&crew.members, orders(&crew)[2]),
            OrderState::Ended(OrderOutcome::Failed)
        );

        // An order to another child is not ended by this child's events.
        crew.apply(
            7,
            "root",
            &call("3", "message_child", json!({"id": "other", "text": "hi"})),
        );
        crew.apply(
            8,
            "root",
            &child_event("child", ChildEventKind::Report, "ok", None),
        );
        assert_eq!(orders(&crew)[3].outcome, None);

        // A spawn that fails never reaches a child.
        crew.apply(
            9,
            "root",
            &call(
                "4",
                "spawn",
                json!({"persona": "nobody", "instructions": "x"}),
            ),
        );
        crew.apply(
            10,
            "root",
            &message(
                Role::User,
                Block::ToolResult {
                    id: "4".into(),
                    name: "spawn".into(),
                    is_error: true,
                    content: json!({"error": "unknown persona"}),
                },
            ),
        );
        assert_eq!(
            order_state(&crew.members, orders(&crew)[4]),
            OrderState::Ended(OrderOutcome::Failed)
        );
    }

    #[test]
    fn a_childs_report_is_its_own_and_drawn_in_both_threads() {
        let mut crew = crew();
        crew.apply(
            1,
            "root",
            &child_event("child", ChildEventKind::Report, "built", None),
        );
        crew.apply(
            2,
            "root",
            &child_event("child", ChildEventKind::Ask, "push?", Some("child")),
        );
        let report = crew.item("1").unwrap();
        assert_eq!(report.author, "child");
        assert_eq!(report.threads, vec!["root", "child"]);
        assert!(matches!(
            &report.body,
            ItemBody::Report {
                kind: ChildEventKind::Report,
                ..
            }
        ));
        assert_eq!(
            report.flow,
            Some(Flow::new(Party::member("child"), Party::member("root")))
        );
        assert_eq!(
            crew.item("2").unwrap().threads,
            vec!["root"],
            "a child's question is drawn from its own question item"
        );
    }

    #[test]
    fn a_passed_question_asks_you_from_its_leaf_and_waits_between() {
        let mut crew = deep_crew();
        crew.apply(1, "leaf", &state(SessionState::WaitingForInput));
        crew.apply(2, "leaf", &ask("which db?", None, "leaf", None));
        assert_eq!(
            crew.members[2].status.word,
            StateWord::Waiting,
            "a child asking its parent waits"
        );
        crew.apply(
            3,
            "mid",
            &child_event("leaf", ChildEventKind::Ask, "which db?", Some("leaf")),
        );
        crew.apply(4, "mid", &ask("which db?", Some("leaf"), "leaf", None));
        crew.apply(
            5,
            "root",
            &child_event("mid", ChildEventKind::Ask, "which db?", Some("leaf")),
        );
        let change = crew.apply(6, "root", &ask("which db?", Some("mid"), "leaf", None));
        assert!(change.question && change.members);

        let question = crew.item("6").unwrap();
        assert!(matches!(
            &question.body,
            ItemBody::Question { origin, raised_from, path, .. }
                if origin.as_deref() == Some("leaf") && raised_from.as_deref() == Some("mid")
                    && path == &["leaf", "mid", "root"]
        ));
        assert_eq!(
            question.flow,
            Some(Flow::new(Party::member("leaf"), Party::You)),
            "a passed question comes from its leaf"
        );
        assert_eq!(
            crew.item("4").unwrap().flow,
            None,
            "a question to a parent is in the flow as the parent's report"
        );
        assert_eq!(question_path(&crew), vec!["leaf", "mid", "root"]);
        assert_eq!(
            words(&crew),
            vec![StateWord::NeedsYou, StateWord::Waiting, StateWord::AsksYou],
            "root, mid, leaf"
        );
        assert_eq!(
            crew.members[0].status.caption,
            "passed a question from Researcher to you"
        );
        assert_eq!(crew.members[1].status.caption, "waiting on 1");

        // The store routes the reader's answer to the leaf and appends the
        // answered question to the root.
        crew.apply(7, "leaf", &text(Role::User, "postgres"));
        let change = crew.apply(
            8,
            "root",
            &ask("which db?", Some("mid"), "leaf", Some("postgres")),
        );
        assert_eq!(
            change.items,
            vec!["6", "8"],
            "the question, then the answer"
        );
        assert!(change.question);
        assert!(question_path(&crew).is_empty(), "the root waits on nothing");
        assert_ne!(crew.members[2].status.word, StateWord::AsksYou);
        let answer = crew.item("8").unwrap();
        assert!(matches!(&answer.body, ItemBody::Answer { text } if text == "postgres"));
        assert_eq!(
            answer.flow,
            Some(Flow::new(Party::You, Party::member("leaf")))
        );
        let answers: Vec<(Option<&String>, &str)> = crew
            .items
            .iter()
            .filter_map(|item| match &item.body {
                ItemBody::Question { answer, .. } => Some((answer.as_ref(), item.author.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            answers,
            vec![
                (Some(&"postgres".to_string()), "leaf"),
                (None, "mid"),
                (Some(&"postgres".to_string()), "root"),
            ],
            "the leaf's own ask and the root's passed one are answered"
        );
    }

    #[test]
    fn a_question_takes_its_leaf_from_the_asks_origin() {
        let mut crew = deep_crew();
        crew.apply(1, "root", &ask("which db?", Some("mid"), "leaf", None));
        assert_eq!(question_path(&crew), vec!["leaf", "mid", "root"]);
        assert_eq!(crew.members[2].status.word, StateWord::AsksYou);
    }

    #[test]
    fn an_ask_without_an_origin_names_its_child() {
        let mut crew = crew();
        crew.apply(
            2,
            "root",
            &message(
                Role::Assistant,
                Block::Ask(Ask {
                    child_id: Some("child".into()),
                    ..Ask::new(vec![Question {
                        message: "push?".into(),
                        options: vec![],
                    }])
                }),
            ),
        );
        assert_eq!(question_path(&crew), vec!["child", "root"]);
        assert_eq!(crew.members[1].status.word, StateWord::AsksYou);

        // A redirect while the question is open is a message, not its answer.
        let change = crew.apply(3, "root", &text(Role::User, "do something else"));
        assert!(change.question);
        assert!(question_path(&crew).is_empty());
        assert!(matches!(
            crew.items.last().map(|item| &item.body),
            Some(ItemBody::Received { text }) if text == "do something else"
        ));
    }

    #[test]
    fn the_newest_exchange_is_the_childs_report() {
        let mut crew = crew();
        crew.apply(
            1,
            "root",
            &call(
                "1",
                "spawn",
                json!({"persona": "builder", "instructions": "build"}),
            ),
        );
        crew.apply(
            2,
            "root",
            &result("1", "spawn", json!({"child_id": "child"})),
        );
        crew.apply(3, "child", &text(Role::Assistant, "working on it"));
        crew.apply(
            4,
            "root",
            &child_event("child", ChildEventKind::Report, "built", None),
        );
        crew.apply(5, "root", &ask("ship it?", None, "root", None));
        crew.apply(6, "root", &text(Role::User, "yes"));
        let built = Some(Exchange {
            kind: FlowKind::Report,
            text: "built".into(),
        });
        assert_eq!(newest_exchange(&crew, "child"), built);
        assert_eq!(
            crew.member("child").unwrap().latest,
            built,
            "the member carries its newest exchange"
        );
        crew.apply(7, "root", &text(Role::User, "next\nthen more"));
        assert_eq!(
            crew.member("root").unwrap().latest,
            Some(Exchange {
                kind: FlowKind::Order,
                text: "next".into(),
            }),
            "the root's is the reader's newest message"
        );
    }

    #[test]
    fn a_members_thread_holds_its_orders_text_asks_and_reports() {
        let mut crew = crew();
        crew.apply(1, "child", &text(Role::User, "build it"));
        crew.apply(2, "child", &text(Role::Assistant, "built"));
        crew.apply(3, "child", &ask("push?", None, "child", None));
        crew.apply(
            4,
            "root",
            &child_event("child", ChildEventKind::Ask, "push?", Some("child")),
        );
        crew.apply(5, "child", &text(Role::User, "no"));
        crew.apply(
            6,
            "root",
            &child_event("child", ChildEventKind::Report, "built", None),
        );
        let thread = bodies(thread_items(&crew.items, "child"));
        assert_eq!(thread.len(), 4, "{thread:?}");
        assert!(matches!(thread[0], ItemBody::Received { .. }));
        assert!(matches!(thread[1], ItemBody::Text { .. }));
        assert!(
            matches!(thread[2], ItemBody::Question { answer: Some(answer), .. } if answer == "no"),
            "the parent's answer fills the child's question"
        );
        assert!(
            matches!(
                thread[3],
                ItemBody::Report {
                    kind: ChildEventKind::Report,
                    ..
                }
            ),
            "its report to the parent is in its thread"
        );
    }

    #[test]
    fn tool_calls_between_messages_fold_into_one_item_per_thread() {
        let mut crew = crew();
        for (seq, id) in [(1, "1"), (2, "2"), (3, "3"), (4, "4")] {
            let mut event = call(id, "file_read", json!({"path": "a"}));
            if let Event::Message { at_ms, .. } = &mut event {
                *at_ms = Some(seq as u64 * 100);
            }
            crew.apply(seq, "child", &event);
        }
        crew.apply(5, "root", &call("5", "grep", json!({"pattern": "x"})));
        let change = crew.apply(
            6,
            "child",
            &call("6", "shell", json!({"command": "npm test\nnpm run lint"})),
        );
        assert_eq!(change.items, vec!["1"], "a call changes the open item");
        assert_eq!(crew.items.len(), 2, "one tools item per thread");
        let tools = crew.item("1").unwrap();
        assert_eq!(tools.at_ms, Some(100), "the stamp of its first call");
        let ItemBody::Tools {
            text: line, calls, ..
        } = &tools.body
        else {
            panic!("a tools item");
        };
        assert_eq!(line, "read 4 files · ran 1 command");
        let listed = |name: &str, target: &str| FoldCall {
            name: name.into(),
            target: Some(target.into()),
        };
        assert_eq!(
            calls,
            &vec![
                listed("file_read", "a"),
                listed("file_read", "a"),
                listed("file_read", "a"),
                listed("file_read", "a"),
                listed("shell", "npm test"),
            ],
            "each call with what it works on"
        );

        // A message starts a new tools item.
        crew.apply(7, "child", &text(Role::Assistant, "read them"));
        crew.apply(8, "child", &call("7", "file_read", json!({"path": "b"})));
        assert_eq!(crew.items.len(), 4);
    }

    #[test]
    fn a_folded_line_counts_every_call_and_lists_the_first_few() {
        let mut crew = crew();
        let tools = [
            ("grep", json!({"pattern": "x"})),
            ("glob", json!({"pattern": "*.rs"})),
            ("webfetch", json!({"url": "https://a"})),
            ("skill", json!({"name": "s"})),
            ("todowrite", json!({"todos": []})),
            ("history_read", json!({"op": "search"})),
            ("mcp__x__y", json!({})),
            ("mcp__x__y", json!({})),
            ("grep", json!({"pattern": "y"})),
        ];
        for (seq, (name, args)) in tools.into_iter().enumerate() {
            crew.apply(seq as i64 + 1, "child", &call(&seq.to_string(), name, args));
        }
        let ItemBody::Tools {
            text,
            calls,
            more_calls,
            ..
        } = &crew.item("1").unwrap().body
        else {
            panic!("a tools item");
        };
        assert_eq!(
            text,
            "searched 3 times · fetched 1 page · loaded 1 skill · updated the task list \
             · read 1 file · used 2 tools"
        );
        assert_eq!(calls.len(), MAX_FOLD_CALLS, "the list is capped");
        assert_eq!(*more_calls, 1, "the calls past the cap are counted");
        assert_eq!(calls[6].target, None, "a tool with no target names none");
    }

    #[test]
    fn the_session_list_carries_each_members_status_with_its_trees_question() {
        let mut root = view("root", "root", None, "lead");
        root.session.state = SessionState::WaitingForInput;
        root.overview.asking = true;
        let mut mid = view("mid", "root", Some("root"), "builder");
        mid.session.state = SessionState::WaitingForInput;
        mid.session.created_at_secs = 1;
        let mut leaf = view("leaf", "root", Some("mid"), "builder");
        leaf.session.state = SessionState::WaitingForInput;
        leaf.session.created_at_secs = 2;
        let other = view("other", "other", None, "lead");
        let question = |origin: &str| RootQuestion {
            origin: origin.into(),
            message: "Which one?".into(),
        };
        let origins = HashMap::from([("root".to_string(), question("leaf"))]);
        let listed = sessions_with_status(vec![other, leaf, root, mid], None, &origins);
        let words: Vec<(&str, StateWord, &str)> = listed
            .iter()
            .map(|entry| {
                (
                    entry.view.session.id.as_str(),
                    entry.status.word,
                    entry.status.caption.as_str(),
                )
            })
            .collect();
        assert_eq!(
            words,
            vec![
                ("other", StateWord::Working, "working"),
                ("leaf", StateWord::AsksYou, "asks you"),
                (
                    "root",
                    StateWord::NeedsYou,
                    "passed a question from Builder 2 to you"
                ),
                ("mid", StateWord::Waiting, "waiting on 1"),
            ],
            "each session keeps its place, and the names number within a tree"
        );
        let own = HashMap::from([("root".to_string(), question("root"))]);
        let mut asking = view("root", "root", None, "lead");
        asking.overview.asking = true;
        let listed = sessions_with_status(vec![asking], None, &own);
        assert_eq!(
            listed[0].status.caption, "asks you",
            "the root's own question"
        );
    }

    fn waiting(id: &str, owner: &str, parent: Option<&str>, created_at_secs: i64) -> SessionView {
        let mut view = view(id, owner, parent, "builder");
        view.session.state = SessionState::WaitingForInput;
        view.session.created_at_secs = created_at_secs;
        view
    }

    const DAY_MS: u64 = 24 * 60 * 60 * 1000;
    const THREE_DAYS_MS: u64 = 3 * DAY_MS;

    /// The cards of `views` at `now_ms`, parked after three days.
    fn cards_at(views: &[SessionView], now_ms: u64) -> Vec<TreeCard> {
        tree_cards(
            views,
            None,
            &HashMap::new(),
            &HashMap::new(),
            &HashSet::new(),
            now_ms,
            THREE_DAYS_MS,
        )
    }

    /// An idle root whose newest work is at `at_ms`.
    fn quiet_at(id: &str, at_ms: u64) -> SessionView {
        let mut view = waiting(id, id, None, 0);
        view.overview.active_at_ms = Some(at_ms);
        view
    }

    #[test]
    fn a_quiet_tree_is_to_review_until_it_has_been_quiet_for_the_parked_days() {
        let now = 10 * DAY_MS;
        let cards = cards_at(
            &[
                quiet_at("one-day", now - DAY_MS),
                quiet_at("four-days", now - 4 * DAY_MS),
                quiet_at("three-days", now - THREE_DAYS_MS),
            ],
            now,
        );
        let mut groups = groups(&cards);
        groups.sort_by_key(|(id, _)| *id);
        assert_eq!(
            groups,
            vec![
                ("four-days", TreeGroup::Parked),
                ("one-day", TreeGroup::ToReview),
                ("three-days", TreeGroup::Parked),
            ]
        );
    }

    #[test]
    fn a_tree_is_active_at_its_newest_member_work_else_its_roots_creation() {
        let mut root = quiet_at("root", 5_000);
        root.session.created_at_secs = 1;
        let mut child = waiting("child", "root", Some("root"), 2);
        child.overview.active_at_ms = Some(9_000);
        let new = waiting("new", "new", None, 7);
        let cards = cards_at(&[root, child, new], 0);
        let active: Vec<(&str, u64)> = cards
            .iter()
            .map(|card| (card.root.id.as_str(), card.active_at_ms))
            .collect();
        assert_eq!(active, vec![("new", 7_000), ("root", 9_000)]);
    }

    #[test]
    fn a_tree_that_needs_the_reader_or_works_is_never_parked() {
        let now = 10 * DAY_MS;
        let mut asks = quiet_at("asks", 0);
        asks.overview.asking = true;
        let mut busy = quiet_at("busy", 0);
        busy.session.state = SessionState::Running;
        let cards = cards_at(&[asks, busy], now);
        let mut groups = groups(&cards);
        groups.sort_by_key(|(id, _)| *id);
        assert_eq!(
            groups,
            vec![("asks", TreeGroup::NeedsYou), ("busy", TreeGroup::Working)]
        );
    }

    #[test]
    fn the_search_matches_a_sessions_summary_or_prompt_ignoring_case() {
        let mut root = view("root", "root", None, "lead").session;
        root.summary = Some("Fix the Flaky heartbeat test".into());
        root.prompt = Some("Look at tree_poll\nThen the retry WINDOW".into());
        for query in ["flaky", "TREE_POLL", "retry window", "  ", ""] {
            assert!(session_matches(&root, query), "{query:?} should match");
        }
        assert!(!session_matches(&root, "vault"));
        root.summary = None;
        root.prompt = None;
        assert!(!session_matches(&root, "flaky"));
    }

    #[test]
    fn since_you_left_counts_only_what_happened_after_seen_at() {
        let now = 10 * DAY_MS;
        let seen = now - 2 * 60 * 60 * 1000;
        let mut asks = quiet_at("asks", seen - 1_000);
        asks.overview.asking = true;
        let mut busy = quiet_at("busy", now);
        busy.session.state = SessionState::Running;
        let cards = cards_at(
            &[
                asks,
                busy,
                quiet_at("finished", seen + 1_000),
                quiet_at("before", seen - 1_000),
                quiet_at("at-seen", seen),
            ],
            now,
        );
        assert_eq!(
            since_you_left(
                &cards,
                Some(seen),
                ModelCost {
                    cost: 1.5,
                    unknown_cost_calls: 4
                },
                2,
                3
            ),
            SinceYouLeft {
                seen_at_ms: Some(seen),
                finished: 1,
                need_you: 1,
                decisions_alone: 2,
                cost: 1.5,
                unknown_cost_calls: 4,
                parked_after_days: 3,
            }
        );
        assert_eq!(
            since_you_left(&cards, None, ModelCost::default(), 0, 3).finished,
            3,
            "with no time seen every quiet tree counts"
        );
    }

    fn groups(cards: &[TreeCard]) -> Vec<(&str, TreeGroup)> {
        cards
            .iter()
            .map(|card| (card.root.id.as_str(), card.group))
            .collect()
    }

    #[test]
    fn home_has_one_card_per_tree_in_the_group_of_what_it_needs() {
        let mut asks = waiting("asks", "asks", None, 10);
        asks.overview.asking = true;
        let asks_leaf = waiting("asks-leaf", "asks", Some("asks"), 11);
        let busy = waiting("busy", "busy", None, 20);
        let mut busy_child = waiting("busy-child", "busy", Some("busy"), 21);
        busy_child.session.state = SessionState::Running;
        let quiet = waiting("quiet", "quiet", None, 5);
        let questions = HashMap::from([(
            "asks".to_string(),
            RootQuestion {
                origin: "asks-leaf".into(),
                message: format!("Which one?\n{}", "more ".repeat(10)),
            },
        )]);
        let cards = tree_cards(
            &[asks_leaf, busy_child, quiet, asks, busy],
            None,
            &questions,
            &HashMap::new(),
            &HashSet::new(),
            0,
            THREE_DAYS_MS,
        );
        assert_eq!(
            groups(&cards),
            vec![
                ("busy", TreeGroup::Working),
                ("asks", TreeGroup::NeedsYou),
                ("quiet", TreeGroup::ToReview),
            ],
            "newest first, a child has no card of its own"
        );
        let asking = &cards[1];
        assert_eq!(
            asking.question,
            Some(TreeQuestion {
                origin: "asks-leaf".into(),
                caption: "Which one?".into(),
            })
        );
        let ids: Vec<&str> = asking.members.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["asks", "asks-leaf"]);
        assert_eq!(asking.members[1].status.word, StateWord::AsksYou);
        assert_eq!(
            asking.root.status.caption, "passed a question from Builder 2 to you",
            "the members carry the status the question gives them"
        );
        assert_eq!(cards[0].question, None);
    }

    #[test]
    fn a_card_says_whether_its_roots_node_is_up() {
        let mut on_up = waiting("on-up", "on-up", None, 1);
        on_up.session.node = "up".into();
        let mut on_down = waiting("on-down", "on-down", None, 0);
        on_down.session.node = "down".into();
        let nodes_up = HashSet::from(["up".to_string()]);
        let cards = tree_cards(
            &[on_up, on_down],
            None,
            &HashMap::new(),
            &HashMap::new(),
            &nodes_up,
            0,
            THREE_DAYS_MS,
        );
        let up: Vec<(&str, bool)> = cards
            .iter()
            .map(|card| (card.root.id.as_str(), card.node_up))
            .collect();
        assert_eq!(up, vec![("on-up", true), ("on-down", false)]);
    }

    #[test]
    fn a_tree_still_being_created_is_working() {
        let mut root = waiting("root", "root", None, 0);
        root.session.state = SessionState::Creating;
        let cards = cards_at(&[root], 0);
        assert_eq!(groups(&cards), vec![("root", TreeGroup::Working)]);
    }

    #[test]
    fn a_trees_cost_sums_its_members_and_its_tasks_are_the_roots() {
        let mut root = waiting("root", "root", None, 0);
        root.overview.cost = 1.25;
        root.overview.tasks = TaskCounts {
            total: 4,
            done: 1,
            in_progress: 2,
        };
        let mut child = waiting("child", "root", Some("root"), 1);
        child.overview.cost = 0.5;
        child.overview.tasks = TaskCounts {
            total: 9,
            done: 9,
            in_progress: 0,
        };
        let cards = cards_at(&[root, child], 0);
        assert_eq!(cards[0].cost, 1.75);
        assert_eq!(
            cards[0].tasks,
            TaskCounts {
                total: 4,
                done: 1,
                in_progress: 2,
            }
        );
    }

    #[test]
    fn a_roots_newest_unanswered_ask_is_its_open_question() {
        let ask = |origin: Option<&str>, child: Option<&str>, answer: Option<&str>| {
            message(
                Role::Assistant,
                Block::Ask(Ask {
                    child_id: child.map(str::to_string),
                    answer: answer.map(str::to_string),
                    origin: origin.map(str::to_string),
                    ..Ask::new(vec![Question {
                        message: "Merge?".into(),
                        options: vec![],
                    }])
                }),
            )
        };
        let open = |event: &Event| open_question(event, "root").map(|q| q.origin);
        assert_eq!(
            open(&ask(Some("leaf"), Some("kid"), None)),
            Some("leaf".into())
        );
        assert_eq!(
            open(&ask(None, Some("kid"), None)),
            Some("kid".into()),
            "an ask with no origin comes from the child it names"
        );
        assert_eq!(open(&ask(None, None, None)), Some("root".into()));
        assert_eq!(open(&ask(None, None, Some("yes"))), None);
        assert_eq!(open(&text(Role::Assistant, "hello")), None);
        assert_eq!(
            open_question(&ask(None, None, None), "root")
                .unwrap()
                .message,
            "Merge?"
        );
    }

    #[test]
    fn a_tool_target_names_what_the_call_works_on() {
        assert_eq!(
            tool_target(
                "edit",
                &json!({ "path": "src/winsw.ts", "old": "a", "new": "b" })
            ),
            Some("src/winsw.ts".into())
        );
        assert_eq!(
            tool_target(
                "shell",
                &json!({ "command": "\n  npm test -- winsw\nnpm run lint" })
            ),
            Some("npm test -- winsw".into()),
            "a command's first line that holds anything, trimmed"
        );
        assert_eq!(
            tool_target(
                "spawn",
                &json!({ "persona": "builder", "instructions": "go" })
            ),
            Some("builder".into())
        );
        assert_eq!(tool_target("ask", &json!({ "message": "which?" })), None);
        assert_eq!(tool_target("mcp__scs__save", &json!({ "path": "x" })), None);
        assert_eq!(tool_target("file_read", &json!({ "path": 3 })), None);
        let long = "x".repeat(500);
        assert_eq!(
            tool_target("grep", &json!({ "pattern": long }))
                .unwrap()
                .chars()
                .count(),
            TOOL_TARGET_MAX_CHARS
        );
    }

    #[test]
    fn the_readers_answer_joins_the_roots_own_question() {
        let mut crew = crew();
        let change = crew.apply(1, "root", &ask("push?", None, "root", None));
        assert!(change.question);
        assert_eq!(crew.members[0].status.word, StateWord::NeedsYou);
        let question = crew.item("1").unwrap();
        assert!(matches!(
            &question.body,
            ItemBody::Question { origin, .. } if origin.as_deref() == Some("root")
        ));
        assert_eq!(
            question.flow,
            Some(Flow::new(Party::member("root"), Party::You))
        );
        assert!(
            question_path(&crew).is_empty(),
            "the root's own question has no leaf"
        );
        let change = crew.apply(2, "root", &text(Role::User, "yes"));
        assert_eq!(change.items, vec!["1", "2"]);
        assert_ne!(crew.members[0].status.word, StateWord::NeedsYou);
        let thread = bodies(thread_items(&crew.items, "root"));
        assert!(
            matches!(thread[0], ItemBody::Question { answer: Some(answer), .. } if answer == "yes"),
            "{thread:?}"
        );
        assert!(matches!(thread[1], ItemBody::Answer { .. }));
        assert_eq!(
            crew.item("2").unwrap().flow,
            Some(Flow::new(Party::You, Party::member("root"))),
            "the flow records the answer"
        );
    }

    fn two_part_ask(answer: Option<&str>, answers: &[&str]) -> Event {
        let option = |label: &str, recommended: bool| crate::ask::QuestionOption {
            label: label.into(),
            detail: recommended.then(|| "the agent's pick".to_string()),
            recommended,
        };
        message(
            Role::Assistant,
            Block::Ask(Ask {
                answer: answer.map(str::to_string),
                answers: answers.iter().map(|answer| answer.to_string()).collect(),
                origin: Some("root".into()),
                ..Ask::new(vec![
                    Question {
                        message: "Which database?".into(),
                        options: vec![option("Postgres", true), option("SQLite", false)],
                    },
                    Question {
                        message: "Ship today?".into(),
                        options: vec![option("Yes", false), option("No", false)],
                    },
                ])
            }),
        )
    }

    #[test]
    fn a_question_item_and_the_open_question_carry_every_part() {
        let mut crew = crew();
        crew.apply(1, "root", &two_part_ask(None, &[]));
        let Some(ItemBody::Question { questions, .. }) = crew.item("1").map(|item| &item.body)
        else {
            panic!("a question item");
        };
        assert_eq!(questions.len(), 2);
        assert!(questions[0].options[0].recommended);
        assert_eq!(
            questions[0].options[0].detail.as_deref(),
            Some("the agent's pick")
        );
        let open = crew.open_question().expect("an open question");
        assert_eq!(&open.questions, questions);
        assert_eq!(open.caption, "Which database?");
    }

    #[test]
    fn the_readers_answers_fill_each_part_once() {
        let mut crew = crew();
        crew.apply(1, "root", &two_part_ask(None, &[]));
        // The store appends the answer's text, then the answered ask.
        let delivered = "1. Which database?\nAnswer: Postgres\n\n2. Ship today?\nAnswer: No";
        crew.apply(2, "root", &text(Role::User, delivered));
        let change = crew.apply(
            3,
            "root",
            &two_part_ask(Some(delivered), &["Postgres", "No"]),
        );
        assert_eq!(change.items, vec!["1"]);
        assert!(crew.open_question().is_none());
        let thread = bodies(thread_items(&crew.items, "root"));
        assert_eq!(thread.len(), 2, "the question and one answer: {thread:?}");
        assert!(
            matches!(
                thread[0],
                ItemBody::Question { answer: Some(answer), answers, .. }
                    if answer == delivered && answers == &["Postgres", "No"]
            ),
            "{thread:?}"
        );
        assert!(matches!(thread[1], ItemBody::Answer { .. }));
    }

    #[test]
    fn a_rejection_and_a_clear_are_items() {
        let mut crew = crew();
        crew.apply(1, "root", &text(Role::User, USER_REJECTED_TEXT));
        crew.apply(
            2,
            "child",
            &message(
                Role::User,
                Block::ContextCleared {
                    reason: "fresh start".into(),
                    instructions: String::new(),
                },
            ),
        );
        assert_eq!(
            bodies(crew.items.iter()),
            vec![
                &ItemBody::Rejected,
                &ItemBody::Cleared {
                    reason: "fresh start".into()
                }
            ]
        );
    }

    #[test]
    fn an_error_event_is_an_item_of_its_members_thread() {
        let mut crew = crew();
        let change = crew.apply(
            7,
            "root",
            &Event::Error {
                at_ms: Some(5),
                code: "provider_key_missing".into(),
                text: "This team has no key for anthropic.".into(),
            },
        );

        assert_eq!(change.items, ["7"]);
        let item = crew.item("7").unwrap();
        assert_eq!(item.threads, ["root"]);
        assert_eq!(
            item.body,
            ItemBody::Error {
                code: "provider_key_missing".into(),
                text: "This team has no key for anthropic.".into(),
            }
        );
    }

    fn decision_of(id: i64, session_id: &str, state: crate::decision::DecisionState) -> Decision {
        Decision {
            id,
            root_id: "root".into(),
            session_id: session_id.into(),
            title: "Retry in the sender".into(),
            why: "The receiver cannot tell".into(),
            options_considered: vec!["retry in the receiver".into()],
            files: vec!["node/health.rs".into()],
            made: crate::decision::DecisionMade::Alone,
            state,
            created_at_ms: 5,
            chat_session_id: None,
            moves: crate::decision::DecisionMoves::of(crate::decision::DecisionMade::Alone, state),
        }
    }

    #[test]
    fn a_decision_is_an_item_of_its_author_that_a_later_event_updates() {
        use crate::decision::DecisionState;
        let mut crew = crew();
        let open = decision_of(7, "child", DecisionState::Open);
        let change = crew.apply(
            3,
            "child",
            &Event::Decision {
                at_ms: Some(10),
                decision: open.clone(),
            },
        );
        assert_eq!(change.items, vec!["3".to_string()]);
        let item = crew.item("3").unwrap();
        assert_eq!(item.author, "child");
        assert_eq!(item.threads, vec!["child".to_string()]);
        assert_eq!(item.body, ItemBody::Decision { decision: open });

        let kept = decision_of(7, "child", DecisionState::Kept);
        let change = crew.apply(
            9,
            "child",
            &Event::Decision {
                at_ms: Some(20),
                decision: kept.clone(),
            },
        );
        assert_eq!(
            change.items,
            vec!["3".to_string()],
            "the item is replaced, not added"
        );
        assert_eq!(crew.items.len(), 1);
        assert_eq!(
            crew.item("3").unwrap().body,
            ItemBody::Decision { decision: kept }
        );
    }

    #[test]
    fn a_card_counts_its_trees_open_decisions() {
        let cards = tree_cards(
            &[waiting("a", "a", None, 1), waiting("b", "b", None, 0)],
            None,
            &HashMap::new(),
            &HashMap::from([("a".to_string(), 2)]),
            &HashSet::new(),
            0,
            THREE_DAYS_MS,
        );
        let counts: Vec<(&str, usize)> = cards
            .iter()
            .map(|card| (card.root.id.as_str(), card.open_decisions))
            .collect();
        assert_eq!(counts, vec![("a", 2), ("b", 0)]);
    }

    #[test]
    fn reasoning_and_context_rows_stay_out_of_the_threads() {
        let mut crew = crew();
        crew.apply(
            1,
            "root",
            &message(Role::Assistant, Block::Reasoning { text: "hm".into() }),
        );
        crew.apply(
            2,
            "root",
            &Event::ModelCall {
                at_ms: None,
                model: "m".into(),
                provider: "p".into(),
                kind: "completion".into(),
                input_tokens: None,
                cached_input_tokens: None,
                output_tokens: None,
                cost: None,
            },
        );
        assert!(crew.items.is_empty());
    }

    #[test]
    fn an_edit_shows_its_diff_at_the_call_and_its_counts_at_the_result() {
        let mut crew = crew();
        let change = crew.apply(
            1,
            "child",
            &call(
                "1",
                "edit",
                json!({"path": "src/a.rs", "old": "keep\nold line\nend", "new": "keep\nnew line\nend"}),
            ),
        );
        assert!(change.now);
        assert_eq!(change.items, vec!["1"], "the call starts the card");
        let now = crew.now.clone().expect("the edit is now");
        assert!(!now.finished);
        assert_eq!(now.tail, vec!["new line", "end"]);
        let line = |added, text: &str| DiffLine {
            added,
            text: text.into(),
        };
        let diff = Diff {
            lines: vec![
                line(false, "keep"),
                line(false, "old line"),
                line(false, "end"),
                line(true, "keep"),
                line(true, "new line"),
                line(true, "end"),
            ],
            more: 0,
        };
        let card = |added, removed| ItemBody::Diff {
            path: "src/a.rs".into(),
            added,
            removed,
            failed: false,
            diff: diff.clone(),
        };
        assert_eq!(
            bodies(thread_items(&crew.items, "child")),
            vec![&card(None, None)]
        );
        let change = crew.apply(
            2,
            "child",
            &result(
                "1",
                "edit",
                json!({"replaced": true, "added": 1, "removed": 1}),
            ),
        );
        assert!(change.now);
        assert_eq!(change.items, vec!["1"], "the result changes the card");
        assert!(crew.now.as_ref().unwrap().finished);
        assert_eq!(
            bodies(thread_items(&crew.items, "child")),
            vec![&card(Some(1), Some(1))]
        );
    }

    #[test]
    fn a_write_shows_its_content_as_added_lines() {
        let mut crew = crew();
        crew.apply(
            1,
            "child",
            &call(
                "1",
                "file_write",
                json!({"path": "new.md", "content": "one\ntwo"}),
            ),
        );
        let Some(ItemBody::Diff { diff, .. }) = crew.item("1").map(|item| &item.body) else {
            panic!("a write is a diff item");
        };
        assert_eq!(diff, &edit_diff("", "one\ntwo", MAX_ITEM_DIFF_LINES));
        assert_eq!(diff.lines.len(), 2);
        assert!(diff.lines.iter().all(|line| line.added));
    }

    #[test]
    fn edit_diff_lists_every_old_line_then_every_new_line_within_its_cap() {
        let diff = edit_diff("keep\n\nold\n  ", "keep\nnew", MAX_DIFF_LINES);
        let lines: Vec<(bool, &str)> = diff
            .lines
            .iter()
            .map(|line| (line.added, line.text.as_str()))
            .collect();
        assert_eq!(
            lines,
            vec![
                (false, "keep"),
                (false, "old"),
                (false, "  "),
                (true, "keep"),
                (true, "new")
            ],
            "only empty lines are left out"
        );
        assert_eq!(diff.more, 0);

        const LINES: usize = 70;
        let many = (0..LINES)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let diff = edit_diff(&many, &many, MAX_ITEM_DIFF_LINES);
        assert_eq!(diff.lines.len(), MAX_ITEM_DIFF_LINES);
        assert_eq!(
            diff.more,
            2 * LINES - MAX_ITEM_DIFF_LINES,
            "the rest are counted"
        );
        assert_eq!(edit_diff("", "", MAX_DIFF_LINES), Diff::default());
    }

    #[test]
    fn a_write_with_a_long_line_or_many_lines_keeps_a_bounded_diff() {
        let long = "x".repeat(100_000);
        let diff = call_diff("file_write", &json!({"content": long}), MAX_ITEM_DIFF_LINES);
        assert_eq!(diff.lines.len(), 1);
        assert_eq!(diff.lines[0].text.chars().count(), MAX_DIFF_LINE_CHARS);
        let huge = "a line of text\n".repeat(200_000);
        let diff = call_diff("file_write", &json!({"content": huge}), MAX_DIFF_LINES);
        assert_eq!(diff.lines.len(), MAX_DIFF_LINES);
        assert_eq!(diff.more, 200_000 - MAX_DIFF_LINES);
    }

    #[test]
    fn a_tool_result_names_the_paths_it_changed() {
        let edit = tool_file_changes(
            "child",
            Some(5),
            "edit",
            &json!({"path": "src/a.rs", "old": "keep\nold", "new": "keep\nnew"}),
            false,
            &json!({"replaced": true, "added": 1, "removed": 1}),
        );
        assert_eq!(
            edit,
            vec![FileChange {
                path: "src/a.rs".into(),
                op: FileOp::Edited,
                lines: Some((1, 1)),
                by: "child".into(),
                at_ms: Some(5),
                diff: edit_diff("keep\nold", "keep\nnew", MAX_DIFF_LINES),
            }]
        );
        let write = tool_file_changes(
            "child",
            None,
            "file_write",
            &json!({"path": "new.md", "content": "a"}),
            false,
            &json!({"created": true, "added": 1, "removed": 0}),
        );
        assert_eq!(
            (write[0].op, write[0].lines, write[0].diff.clone()),
            (
                FileOp::Created,
                Some((1, 0)),
                edit_diff("", "a", MAX_DIFF_LINES)
            ),
            "a write's diff adds its whole content"
        );
        assert_eq!(write[0].diff.lines.len(), 1);
        let failed = tool_file_changes(
            "child",
            None,
            "edit",
            &json!({"path": "a", "old": "x", "new": "y"}),
            true,
            &json!({"error": "no match"}),
        );
        assert!(failed.is_empty(), "a failed edit changes nothing");
        let pathless = tool_file_changes(
            "child",
            None,
            "file_write",
            &json!({"content": "a"}),
            false,
            &json!({"added": 1, "removed": 0}),
        );
        assert!(
            pathless.is_empty(),
            "a write that names no path changes none"
        );
        let shell = tool_file_changes(
            "root",
            None,
            "shell",
            &Value::Null,
            true,
            &json!({"files": [
                {"path": "gone.rs", "op": "deleted"},
                {"path": "made.rs", "op": "created"},
                {"op": "edited"}
            ]}),
        );
        let ops: Vec<(&str, FileOp)> = shell
            .iter()
            .map(|file| (file.path.as_str(), file.op))
            .collect();
        assert!(shell.iter().all(|file| file.lines.is_none()));
        assert_eq!(
            ops,
            vec![("gone.rs", FileOp::Deleted), ("made.rs", FileOp::Created)],
            "a failed command still names what it changed"
        );
        assert!(
            tool_file_changes("root", None, "file_read", &Value::Null, false, &json!({}))
                .is_empty()
        );
    }

    #[test]
    fn record_file_sums_a_paths_changes() {
        let change = |op, lines, by: &str, diff: Diff| FileChange {
            path: "new.md".into(),
            op,
            lines,
            by: by.into(),
            at_ms: None,
            diff,
        };
        let diff = edit_diff("a", "c", MAX_DIFF_LINES);
        let written = change(FileOp::Created, Some((2, 0)), "child", Diff::default());
        let edited = record_file(
            written,
            change(FileOp::Edited, Some((1, 1)), "child", diff.clone()),
        );
        assert_eq!(
            edited,
            change(FileOp::Created, Some((3, 1)), "child", diff.clone()),
            "a created file stays created after an edit"
        );
        let shell = record_file(
            edited,
            change(FileOp::Edited, None, "root", Diff::default()),
        );
        assert_eq!(
            shell,
            change(FileOp::Created, Some((3, 1)), "root", diff.clone()),
            "a shell change keeps the counts and the diff"
        );
        let deleted = record_file(
            shell,
            change(FileOp::Deleted, None, "root", Diff::default()),
        );
        assert_eq!(deleted.op, FileOp::Deleted);
    }

    #[test]
    fn the_files_list_comes_from_the_store() {
        let mut crew = crew();
        crew.apply(
            1,
            "child",
            &call("1", "file_write", json!({"path": "new.md", "content": "a"})),
        );
        crew.apply(
            2,
            "child",
            &result("1", "file_write", json!({"added": 1, "removed": 0})),
        );
        assert!(crew.files.is_empty(), "the reducer builds no file list");
        let files = tool_file_changes(
            "child",
            None,
            "file_write",
            &json!({"path": "new.md"}),
            false,
            &json!({"added": 1, "removed": 0}),
        );
        crew.set_files(files.clone());
        assert_eq!(crew.files, files);
    }

    #[test]
    fn a_failed_edit_finishes_and_its_card_keeps_its_lines_and_says_it_failed() {
        let mut crew = crew();
        crew.apply(
            1,
            "child",
            &call("1", "edit", json!({"path": "a", "old": "x", "new": "y"})),
        );
        let change = crew.apply(
            2,
            "child",
            &message(
                Role::User,
                Block::ToolResult {
                    id: "1".into(),
                    name: "edit".into(),
                    is_error: true,
                    content: json!({"error": "no match"}),
                },
            ),
        );
        assert_eq!(change.items, vec!["1"]);
        assert!(crew.files.is_empty());
        assert_eq!(
            bodies(thread_items(&crew.items, "child")),
            vec![&ItemBody::Diff {
                path: "a".into(),
                added: None,
                removed: None,
                failed: true,
                diff: edit_diff("x", "y", MAX_ITEM_DIFF_LINES),
            }]
        );
        assert!(crew.now.unwrap().finished);
    }

    #[test]
    fn tasks_group_by_status() {
        let mut crew = crew();
        let change = crew.apply(
            1,
            "child",
            &Event::Todos {
                at_ms: None,
                items: vec![json!({"id": "x", "content": "child list", "status": "todo"})],
            },
        );
        assert!(!change.tasks);
        assert!(crew.tasks.is_empty(), "only the root's list is the crew's");
        let change = crew.apply(
            2,
            "root",
            &Event::Todos {
                at_ms: None,
                items: vec![
                    json!({"id": "1", "content": "write docs", "status": "done", "kind": "other"}),
                    json!({"id": "2", "content": "build parser", "status": "in_progress", "kind": "build", "owner": "child"}),
                    json!({"id": "3", "content": "test it", "status": "todo"}),
                    json!({"id": "4", "status": "todo"}),
                ],
            },
        );
        assert!(change.tasks);
        let groups: Vec<(&str, Vec<&str>)> = task_groups(&crew.tasks)
            .into_iter()
            .map(|(heading, items)| (heading, items.iter().map(|i| i.content.as_str()).collect()))
            .collect();
        assert_eq!(
            groups,
            vec![
                ("IN PROGRESS", vec!["build parser"]),
                ("TO DO", vec!["test it"]),
                ("DONE", vec!["write docs"]),
            ]
        );
    }

    #[test]
    fn the_items_are_capped_across_the_tree() {
        let mut crew = crew();
        for index in 0..MAX_CHAT_ENTRIES + 3 {
            let thread = if index % 2 == 0 { "root" } else { "child" };
            crew.apply(
                index as i64,
                thread,
                &text(Role::User, &format!("m{index}")),
            );
        }
        assert_eq!(crew.items.len(), MAX_CHAT_ENTRIES);
    }

    #[test]
    fn a_crew_round_trips_through_json() {
        let mut crew = deep_crew();
        crew.apply(
            1,
            "root",
            &call(
                "1",
                "spawn",
                json!({"persona": "builder", "instructions": "go"}),
            ),
        );
        crew.apply(2, "root", &result("1", "spawn", json!({"child_id": "mid"})));
        crew.apply(3, "mid", &call("2", "file_read", json!({"path": "a"})));
        crew.apply(
            4,
            "mid",
            &call("3", "edit", json!({"path": "a", "old": "x", "new": "y"})),
        );
        crew.apply(
            5,
            "mid",
            &result("3", "edit", json!({"added": 1, "removed": 1})),
        );
        crew.apply(
            6,
            "root",
            &child_event("mid", ChildEventKind::Ask, "db?", Some("mid")),
        );
        crew.apply(7, "root", &ask("db?", Some("mid"), "mid", None));
        crew.apply(
            8,
            "root",
            &Event::Todos {
                at_ms: None,
                items: vec![json!({"content": "ship", "status": "todo"})],
            },
        );

        let wire = serde_json::to_value(&crew).unwrap();
        let back: Crew = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(&back).unwrap(), wire);
        assert_eq!(back.items.len(), crew.items.len());
        assert_eq!(back.members, crew.members);
        assert_eq!(
            wire["items"][0]["to"],
            json!({"kind": "member", "id": "mid"})
        );
        assert_eq!(wire["items"][0]["type"], "order");
        assert!(wire["items"][0].get("call_id").is_none(), "{wire}");
        assert_eq!(wire["members"][0]["status"]["word"], "needs you");
        assert_eq!(
            serde_json::to_value(MemberState::NeedsYou).unwrap(),
            "needs_you"
        );
    }

    #[test]
    fn a_crew_view_carries_the_passed_question_and_round_trips() {
        let mut crew = deep_crew();
        crew.apply(
            1,
            "root",
            &ask("which db?\nsee notes", Some("mid"), "leaf", None),
        );
        crew.set_tasks(&[json!({"content": "ship", "status": "in_progress"})]);

        let view = crew.view();
        assert_eq!(
            view.question,
            Some(CrewQuestion {
                item_id: "1".into(),
                origin: "leaf".into(),
                path: vec!["leaf".into(), "mid".into(), "root".into()],
                caption: "which db?".into(),
                questions: vec![Question {
                    message: "which db?\nsee notes".into(),
                    options: vec![],
                }],
            })
        );
        assert_eq!(view.tasks[0].status, TodoStatus::InProgress);
        let wire = serde_json::to_value(&view).unwrap();
        let back: CrewView = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(back, view);
        assert_eq!(wire["question"]["path"], json!(["leaf", "mid", "root"]));
    }

    #[test]
    fn a_roots_own_question_has_a_path_of_the_root_alone() {
        let mut crew = crew();
        crew.apply(1, "root", &ask("ok?", None, "root", None));
        let question = crew.open_question().unwrap();
        assert_eq!(
            (question.origin.as_str(), question.path),
            ("root", vec!["root".to_string()])
        );

        crew.apply(2, "root", &text(Role::User, "yes"));
        assert_eq!(crew.open_question(), None);
    }
}
