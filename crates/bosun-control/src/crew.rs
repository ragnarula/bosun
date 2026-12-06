//! A session tree's crew as one resource, and one stream of its changes. Each
//! connection builds its own crew from the store, so no state is shared
//! between connections.

use std::borrow::Cow;
use std::collections::HashSet;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::State;
use axum::response::sse::Event as SseEvent;
use axum::response::sse::KeepAlive;
use axum::response::sse::Sse;
use bosun_common::crew::Crew;
use bosun_common::crew::CrewDelta;
use bosun_common::crew::CrewEnded;
use bosun_common::crew::CrewFrame;
use bosun_common::crew::CrewView;
use bosun_common::crew::ItemBody;
use bosun_common::crew::Member;
use bosun_common::crew::open_question;
use bosun_common::crew::tree_cost;
use bosun_common::error::ErrorExt;
use bosun_common::session::Block;
use bosun_common::session::Event;
use bosun_common::session::SessionView;
use bosun_store::store::EventScope;
use bosun_store::team_store::TeamStore;
use futures_util::Stream;
use futures_util::StreamExt;
use futures_util::stream;
use futures_util::stream::BoxStream;
use futures_util::stream::SelectAll;
use tokio::sync::broadcast;
use tokio::time::Instant;
use tokio::time::Interval;
use tokio::time::MissedTickBehavior;
use tracing::instrument;
use tracing::warn;

use crate::api::ApiError;
use crate::api::AppState;
use crate::api::EVENTS_POLL_INTERVAL;
use crate::api::HISTORY_PAGE_MAX;
use crate::api::IdPath;
use crate::api::session_view;
use crate::extract::ApiPath;
use crate::extract::Caller;
use crate::loops::live_output;

/// How often a crew stream reads the tree's events, and its session rows.
#[derive(Debug, Clone, Copy)]
struct CrewPolls {
    events: Duration,
    sessions: Duration,
}

const CREW_POLLS: CrewPolls = CrewPolls {
    events: EVENTS_POLL_INTERVAL,
    sessions: Duration::from_secs(2),
};

/// The crew of the tree session `id` belongs to.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, session_id = %id))]
pub async fn crew(
    State(state): State<Arc<AppState>>,
    caller: Caller,
    ApiPath(IdPath { id }): ApiPath<IdPath<String>>,
) -> Result<Json<CrewView>, ApiError> {
    let root = tree_root(&caller.store, &id).await?;
    let (crew, _) = build_crew(&state, &caller.store, &id, &root).await?;
    Ok(Json(crew.view()))
}

/// The crew of the tree session `id` belongs to, as a `snapshot` frame, then
/// one frame for each change. Every frame holds the complete current value
/// of what it names. Frames carry no SSE id: each connection starts with a
/// snapshot.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, session_id = %id))]
pub async fn crew_stream(
    State(state): State<Arc<AppState>>,
    caller: Caller,
    ApiPath(IdPath { id }): ApiPath<IdPath<String>>,
) -> Result<Sse<impl Stream<Item = Result<SseEvent, Infallible>>>, ApiError> {
    follow_crew(state, caller.store, &id, CREW_POLLS).await
}

async fn follow_crew(
    state: Arc<AppState>,
    store: TeamStore,
    id: &str,
    polls: CrewPolls,
) -> Result<Sse<impl Stream<Item = Result<SseEvent, Infallible>> + use<>>, ApiError> {
    let root = tree_root(&store, id).await?;
    let (crew, last_seq) = build_crew(&state, &store, id, &root).await?;
    let snapshot = frame(CrewFrame::Snapshot(Cow::Owned(crew.view())));
    let follower = CrewFollower::new(state, store, crew, last_seq, polls);
    let changes = stream::unfold(follower, |mut follower| async move {
        let frames = follower.next_frames().await?;
        Some((stream::iter(frames), follower))
    })
    .flatten();
    let frames = stream::once(async { snapshot }).chain(changes).map(Ok);
    Ok(Sse::new(frames).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))))
}

async fn tree_root(store: &TeamStore, id: &str) -> Result<String, ApiError> {
    match store.get_session(id).await? {
        Some(session) => Ok(session.owner_id),
        None => Err(ApiError::SessionNotFound { id: id.to_string() }),
    }
}

/// The sessions of tree `root` with their overviews.
async fn tree_views(store: &TeamStore, root: &str) -> Result<Vec<SessionView>, ApiError> {
    let mut views = Vec::new();
    for session in store.tree_sessions(root).await? {
        views.push(session_view(store, session).await?);
    }
    Ok(views)
}

/// Reads the tree's session rows into the crew's members. Returns false, and
/// leaves the crew as it was, when the root's row is gone.
async fn refresh_sessions(
    state: &AppState,
    store: &TeamStore,
    crew: &mut Crew,
) -> Result<bool, ApiError> {
    let views = tree_views(store, &crew.root_id).await?;
    if !views.iter().any(|view| view.session.id == crew.root_id) {
        return Ok(false);
    }
    crew.set_sessions(&views, state.default_persona.as_deref());
    Ok(true)
}

/// The crew of tree `root`, which session `id` belongs to, built from its
/// session rows, then the newest `HISTORY_PAGE_MAX` messages of its events,
/// its task list and its files. Returns the crew and the seq of the newest
/// event read. The rows are read before the events, so each event read
/// applies on top of a row at least as old.
async fn build_crew(
    state: &AppState,
    store: &TeamStore,
    id: &str,
    root: &str,
) -> Result<(Crew, i64), ApiError> {
    let mut crew = Crew::new(root);
    if !refresh_sessions(state, store, &mut crew).await? {
        return Err(ApiError::SessionNotFound { id: id.to_string() });
    }
    let page = store
        .scoped_events_page(EventScope::Tree(root.to_string()), None, HISTORY_PAGE_MAX)
        .await?;
    // The root's open question is its newest message, and the rest of the
    // tree can write a whole page after it.
    if let Some(newest) = store.newest_message_event(root).await?
        && open_question(&newest.event, root).is_some()
        && page
            .events
            .first()
            .is_none_or(|first| newest.seq < first.seq)
    {
        crew.apply(newest.seq, root, &newest.event);
    }
    for event in &page.events {
        crew.apply(event.seq, &event.session_id, &event.event);
    }
    crew.set_tasks(&store.todos(root).await?);
    crew.set_files(store.tree_files(root).await?);
    crew.set_decisions(store.tree_decisions(root).await?);
    Ok((crew, page.last_seq.unwrap_or(0)))
}

/// One SSE frame: its type in the `event:` field, and its body as JSON.
fn frame(frame: CrewFrame) -> SseEvent {
    let event = SseEvent::default().event(frame.name());
    match &frame {
        CrewFrame::Snapshot(body) => event.json_data(body),
        CrewFrame::Members(body) => event.json_data(body),
        CrewFrame::Cost(body) => event.json_data(body),
        CrewFrame::Item(body) => event.json_data(body),
        CrewFrame::Tasks(body) => event.json_data(body),
        CrewFrame::File(body) => event.json_data(body),
        CrewFrame::Now(body) => event.json_data(body),
        CrewFrame::Question(body) => event.json_data(body),
        CrewFrame::Decisions(body) => event.json_data(body),
        CrewFrame::Delta(body) => event.json_data(body),
        CrewFrame::Ended(body) => event.json_data(body),
    }
    .expect("a crew frame serializes")
}

fn ticks(period: Duration) -> Interval {
    let mut ticks = tokio::time::interval_at(Instant::now() + period, period);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    ticks
}

/// Whether the event is a tool result whose paths the store keeps in the
/// tree's files.
fn changes_files(event: &Event) -> bool {
    matches!(
        event,
        Event::Message { message, .. }
            if matches!(
                &message.block,
                Block::ToolResult { name, .. } if matches!(name.as_str(), "edit" | "file_write" | "shell")
            )
    )
}

/// What one member's loop broadcast.
enum Live {
    Delta {
        member: String,
        text: String,
    },
    /// The loop ended, so the member has no receiver.
    Closed {
        member: String,
    },
}

/// The live output of `member`'s loop, then `Closed` when the loop ends.
fn member_output(
    member: String,
    receiver: broadcast::Receiver<String>,
) -> BoxStream<'static, Live> {
    let closed = Live::Closed {
        member: member.clone(),
    };
    live_output(receiver)
        .map(move |text| Live::Delta {
            member: member.clone(),
            text,
        })
        .chain(stream::once(async { closed }))
        .boxed()
}

/// What woke the follower.
enum Wake {
    Events,
    Sessions,
    Live(Live),
}

/// One connection's crew, and what it has sent of it.
struct CrewFollower {
    state: Arc<AppState>,
    store: TeamStore,
    crew: Crew,
    last_seq: i64,
    /// The member list as the last `members` frame sent it.
    sent_members: Vec<Member>,
    live: SelectAll<BoxStream<'static, Live>>,
    /// The members `live` holds a receiver for.
    live_members: HashSet<String>,
    events_tick: Interval,
    sessions_tick: Interval,
    ended: bool,
}

impl CrewFollower {
    /// Follows `crew` from the event after `last_seq`, subscribed to every
    /// member's live output.
    fn new(
        state: Arc<AppState>,
        store: TeamStore,
        crew: Crew,
        last_seq: i64,
        polls: CrewPolls,
    ) -> Self {
        let mut follower = CrewFollower {
            sent_members: crew.members.clone(),
            crew,
            last_seq,
            live: SelectAll::new(),
            live_members: HashSet::new(),
            events_tick: ticks(polls.events),
            sessions_tick: ticks(polls.sessions),
            ended: false,
            state,
            store,
        };
        follower.subscribe_missing(Vec::new());
        follower
    }

    /// The frames of the next change, or None once the stream has ended.
    async fn next_frames(&mut self) -> Option<Vec<SseEvent>> {
        if self.ended {
            return None;
        }
        let wake = tokio::select! {
            _ = self.events_tick.tick() => Wake::Events,
            _ = self.sessions_tick.tick() => Wake::Sessions,
            Some(live) = self.live.next(), if !self.live.is_empty() => Wake::Live(live),
        };
        Some(match wake {
            Wake::Events => self.poll_events().await,
            Wake::Sessions => self.poll_sessions().await,
            Wake::Live(Live::Delta { member, text }) => {
                vec![frame(CrewFrame::Delta(CrewDelta { member, text }))]
            }
            Wake::Live(Live::Closed { member }) => {
                self.live_members.remove(&member);
                Vec::new()
            }
        })
    }

    async fn poll_events(&mut self) -> Vec<SseEvent> {
        let root = self.crew.root_id.clone();
        let read = match self
            .store
            .scoped_events_after(EventScope::Tree(root.clone()), self.last_seq)
            .await
        {
            Ok(read) => read,
            Err(error) => {
                warn!(root_id = %root, error = %error.display_chain(), "failed to read the crew's events");
                return Vec::new();
            }
        };
        self.last_seq = read.last_seq.unwrap_or(self.last_seq);
        if read.events.is_empty() {
            self.subscribe_missing(Vec::new());
            return Vec::new();
        }
        let mut frames = Vec::new();
        let mut files_changed = false;
        let mut writers = Vec::new();
        for event in read.events {
            let change = self.crew.apply(event.seq, &event.session_id, &event.event);
            files_changed |= changes_files(&event.event);
            let mut sent = HashSet::new();
            for id in change.items {
                if !sent.insert(id.clone()) {
                    continue;
                }
                let Some(item) = self.crew.item(&id) else {
                    continue;
                };
                if let ItemBody::Order(order) = &item.body
                    && let Some(child) = &order.child
                {
                    writers.push(child.clone());
                }
                frames.push(frame(CrewFrame::Item(Cow::Borrowed(item))));
            }
            if change.tasks {
                frames.push(frame(CrewFrame::Tasks(Cow::Borrowed(&self.crew.tasks))));
            }
            if change.now {
                frames.push(frame(CrewFrame::Now(Cow::Borrowed(&self.crew.now))));
            }
            if change.question {
                frames.push(frame(CrewFrame::Question(self.crew.open_question())));
            }
            if change.decisions {
                frames.push(frame(CrewFrame::Decisions(Cow::Borrowed(
                    &self.crew.decisions,
                ))));
            }
            writers.push(event.session_id);
        }
        if files_changed {
            frames.extend(self.file_frames().await);
        }
        self.subscribe_missing(writers);
        frames.extend(self.members_frames());
        frames
    }

    /// One `file` frame for each path whose entry differs from the one held,
    /// oldest change first.
    async fn file_frames(&mut self) -> Vec<SseEvent> {
        let files = match self.store.tree_files(&self.crew.root_id).await {
            Ok(files) => files,
            Err(error) => {
                warn!(root_id = %self.crew.root_id, error = %error.display_chain(), "failed to read the crew's files");
                return Vec::new();
            }
        };
        let frames = files
            .iter()
            .rev()
            .filter(|file| !self.crew.files.contains(file))
            .map(|file| frame(CrewFrame::File(Cow::Borrowed(file))))
            .collect();
        self.crew.set_files(files);
        frames
    }

    async fn poll_sessions(&mut self) -> Vec<SseEvent> {
        let root = self.crew.root_id.clone();
        match refresh_sessions(&self.state, &self.store, &mut self.crew).await {
            Ok(true) => {}
            Ok(false) => {
                self.ended = true;
                return vec![frame(CrewFrame::Ended(CrewEnded {}))];
            }
            Err(error) => {
                warn!(root_id = %root, error = %error.display_chain(), "failed to read the crew's sessions");
                return Vec::new();
            }
        }
        self.subscribe_missing(Vec::new());
        self.members_frames()
    }

    /// A `members` frame when the member list differs from the last one sent,
    /// and a `cost` frame after it when the tree's cost changed with it.
    fn members_frames(&mut self) -> Vec<SseEvent> {
        if self.crew.members == self.sent_members {
            return Vec::new();
        }
        let cost_before = tree_cost(&self.sent_members);
        self.sent_members = self.crew.members.clone();
        let mut frames = vec![frame(CrewFrame::Members(Cow::Borrowed(&self.sent_members)))];
        let cost = tree_cost(&self.sent_members);
        if cost != cost_before {
            frames.push(frame(CrewFrame::Cost(cost)));
        }
        frames
    }

    /// Subscribes to the live output of every member, and of each session in
    /// `others`, that has no receiver. A loop that has not started yet has no
    /// output to subscribe to, so the next poll tries again.
    fn subscribe_missing(&mut self, others: Vec<String>) {
        let ids: Vec<String> = self
            .crew
            .members
            .iter()
            .map(|member| member.id.clone())
            .chain(others)
            .collect();
        for id in ids {
            if self.live_members.contains(&id) {
                continue;
            }
            if let Some(receiver) = self.state.loops.subscribe(self.store.team_id(), &id) {
                self.live.push(member_output(id.clone(), receiver));
                self.live_members.insert(id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::collections::VecDeque;
    use std::net::SocketAddr;
    use std::sync::Mutex;

    use bosun_agent::adapters::Models;
    use bosun_common::ask::Ask;
    use bosun_common::ask::Question;
    use bosun_common::crew::FileChange;
    use bosun_common::crew::FileOp;
    use bosun_common::session::ActivityPhase;
    use bosun_common::session::ChildEventKind;
    use bosun_common::session::Message;
    use bosun_common::session::Role;
    use bosun_common::session::Session;
    use bosun_store::team_store::TeamStore;
    use bosun_store::testing::TEST_USER;
    use bytes::Bytes;
    use reqwest::StatusCode;
    use serde_json::Value;
    use serde_json::json;

    use super::*;
    use crate::api::tests::TestState;
    use crate::api::tests::child_session;
    use crate::api::tests::client;
    use crate::api::tests::delayed_scripted_provider;
    use crate::api::tests::openai_provider;
    use crate::api::tests::serve;
    use crate::api::tests::session;
    use crate::api::tests::signed_get;
    use crate::api::tests::test_state;
    use crate::api::tests::test_state_with_models;
    use crate::api::tests::text_chunk;

    /// One crew stream frame: its `event:` type and its JSON body.
    #[derive(Debug)]
    struct Frame {
        kind: String,
        has_id: bool,
        data: Value,
    }

    /// An open crew stream, read a frame at a time.
    struct Frames {
        body: BoxStream<'static, reqwest::Result<Bytes>>,
        buffer: String,
    }

    impl Frames {
        async fn open(addr: SocketAddr, id: &str) -> Frames {
            let response = client()
                .get(format!(
                    "http://{addr}/api/v1/teams/team-a/sessions/{id}/crew/stream"
                ))
                .header("last-event-id", "999")
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            Frames {
                body: response.bytes_stream().boxed(),
                buffer: String::new(),
            }
        }

        /// The next frame, or None when the stream ends or `deadline` passes.
        async fn next(&mut self, deadline: Instant) -> Option<Frame> {
            loop {
                while let Some(end) = self.buffer.find("\n\n") {
                    let text = self.buffer[..end].to_string();
                    self.buffer.drain(..end + 2);
                    let field = |name: &str| {
                        text.lines()
                            .find_map(|line| line.strip_prefix(name))
                            .map(|value| value.trim().to_string())
                    };
                    let Some(kind) = field("event:") else {
                        continue;
                    };
                    return Some(Frame {
                        kind,
                        has_id: field("id:").is_some(),
                        data: serde_json::from_str(&field("data:").unwrap_or_default()).unwrap(),
                    });
                }
                match tokio::time::timeout_at(deadline, self.body.next()).await {
                    Ok(Some(chunk)) => self
                        .buffer
                        .push_str(&String::from_utf8_lossy(&chunk.unwrap())),
                    Ok(None) | Err(_) => return None,
                }
            }
        }

        /// The frames that arrive until `done` holds of them.
        async fn until(&mut self, done: impl Fn(&[Frame]) -> bool) -> Vec<Frame> {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut frames = Vec::new();
            while !done(&frames) {
                match self.next(deadline).await {
                    Some(frame) => frames.push(frame),
                    None => panic!("the stream gave {frames:?}"),
                }
            }
            frames
        }

        /// The frames that arrive within `window`.
        async fn during(&mut self, window: Duration) -> Vec<Frame> {
            let deadline = Instant::now() + window;
            let mut frames = Vec::new();
            while let Some(frame) = self.next(deadline).await {
                frames.push(frame);
            }
            frames
        }
    }

    /// Polls that never read the session rows while a test runs, so only the
    /// event poll sends frames.
    const EVENTS_ONLY: CrewPolls = CrewPolls {
        events: EVENTS_POLL_INTERVAL,
        sessions: Duration::from_secs(3600),
    };

    /// Serves the crew stream with `polls`.
    async fn serve_polls(state: &TestState, polls: CrewPolls) -> SocketAddr {
        let store = state.store.clone();
        let state: Arc<AppState> = (*state).clone();
        let app = axum::Router::new()
            .route(
                "/api/v1/teams/team-a/sessions/{id}/crew/stream",
                axum::routing::get(
                    move |State(state): State<Arc<AppState>>,
                          ApiPath(IdPath { id }): ApiPath<IdPath<String>>| {
                        let store = store.clone();
                        async move { follow_crew(state, store, &id, polls).await }
                    },
                ),
            )
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        addr
    }

    fn kinds(frames: &[Frame]) -> Vec<&str> {
        frames.iter().map(|frame| frame.kind.as_str()).collect()
    }

    fn ids(members: &Value) -> Vec<&str> {
        members
            .as_array()
            .unwrap()
            .iter()
            .map(|member| member["id"].as_str().unwrap())
            .collect()
    }

    /// Writes `payloads` to the events table in one transaction, so one poll
    /// reads all of them or none.
    async fn write_events(state: &TestState, session_id: &str, payloads: &[String]) {
        state
            .test_store
            .execute(
                "INSERT INTO events (team_id, session_id, payload)
                 SELECT current_setting('app.team_id'), $1, payload
                 FROM unnest($2::text[]) WITH ORDINALITY AS rows (payload, n)
                 ORDER BY n",
                &[&session_id, &payloads],
            )
            .await;
    }

    async fn say(store: &TeamStore, id: &str, role: Role, block: Block) {
        store.append_message(id, role, &block).await.unwrap();
    }

    fn text(text: &str) -> Block {
        Block::Text { text: text.into() }
    }

    fn edit_change(by: &str) -> FileChange {
        FileChange {
            path: "src/a.rs".into(),
            op: FileOp::Edited,
            lines: Some((1, 1)),
            by: by.into(),
            at_ms: Some(1),
            diff: Default::default(),
        }
    }

    fn edit_result(call: &str) -> Message {
        Message {
            role: Role::User,
            block: Block::ToolResult {
                id: call.into(),
                name: "edit".into(),
                is_error: false,
                content: json!({ "replaced": true, "added": 1, "removed": 1 }),
            },
        }
    }

    /// A lead `root`, its reviewer `kid`, and the kid's reviewer `grandkid`.
    async fn three_deep(store: &TeamStore) {
        store
            .create_session(&session("root"), TEST_USER)
            .await
            .unwrap();
        store
            .create_session(&child_session("kid", "root"), TEST_USER)
            .await
            .unwrap();
        let mut grandkid: Session = child_session("grandkid", "root");
        grandkid.parent_id = Some("kid".into());
        grandkid.created_at_secs += 1;
        store.create_session(&grandkid, TEST_USER).await.unwrap();
    }

    #[tokio::test]
    async fn the_crew_holds_its_members_items_question_tasks_and_files() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        three_deep(&store).await;
        let spawn = Block::ToolCall {
            id: "c1".into(),
            name: "spawn".into(),
            args: json!({ "persona": "reviewer", "instructions": "check" }),
            continues_completion: false,
        };
        say(&store, "root", Role::Assistant, spawn).await;
        let spawned = Block::ToolResult {
            id: "c1".into(),
            name: "spawn".into(),
            is_error: false,
            content: json!({ "child_id": "kid" }),
        };
        say(&store, "root", Role::User, spawned).await;
        let report = Block::ChildEvent {
            child_id: "kid".into(),
            kind: ChildEventKind::Report,
            text: "checked".into(),
            origin: None,
        };
        say(&store, "root", Role::Assistant, report).await;
        let ask = Block::Ask(Ask {
            child_id: Some("kid".into()),
            answer: None,
            origin: Some("grandkid".into()),
            ..Ask::new(vec![Question::plain("which db?", vec![])])
        });
        say(&store, "root", Role::Assistant, ask).await;
        store
            .set_todos(
                "root",
                &[json!({ "id": "1", "content": "ship", "status": "in_progress" })],
            )
            .await
            .unwrap();
        store
            .append_tool_result("kid", &edit_result("e1"), vec![edit_change("kid")])
            .await
            .unwrap();

        // Asked for from the grandchild, the crew is still the whole tree's.
        let crew: Value = signed_get(format!(
            "http://{addr}/api/v1/teams/team-a/sessions/grandkid/crew"
        ))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
        assert_eq!(crew["root_id"], "root");
        assert_eq!(ids(&crew["members"]), ["root", "kid", "grandkid"]);
        let words: Vec<&str> = crew["members"]
            .as_array()
            .unwrap()
            .iter()
            .map(|member| member["status"]["word"].as_str().unwrap())
            .collect();
        assert_eq!(words, ["needs you", "waiting", "asks you"]);
        let items = crew["items"].as_array().unwrap();
        let types: Vec<&str> = items
            .iter()
            .map(|item| item["type"].as_str().unwrap())
            .collect();
        assert_eq!(types, ["order", "report", "question"]);
        assert_eq!(
            (&items[0]["child"], &items[0]["outcome"]),
            (&json!("kid"), &json!("done"))
        );
        assert_eq!(
            crew["question"],
            json!({
                "item_id": items[2]["id"],
                "origin": "grandkid",
                "path": ["grandkid", "kid", "root"],
                "caption": "which db?",
                "questions": [{"message": "which db?", "options": []}],
            })
        );
        assert_eq!(crew["tasks"][0]["content"], "ship");
        assert_eq!(crew["files"][0]["path"], "src/a.rs");
        let typed: CrewView = serde_json::from_value(crew).unwrap();
        assert_eq!(typed.members.len(), 3);
    }

    #[tokio::test]
    async fn a_decision_and_its_new_state_are_one_item_of_the_member_that_made_it() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        three_deep(&store).await;
        let decision = store
            .record_decision(
                "kid",
                &bosun_common::decision::NewDecision {
                    title: "Retry in the sender".into(),
                    why: "because".into(),
                    options_considered: Vec::new(),
                    files: Vec::new(),
                    made: bosun_common::decision::DecisionMade::Alone,
                },
                "call-decide",
            )
            .await
            .unwrap();
        store
            .set_decision_state(decision.id, bosun_common::decision::DecisionState::Kept)
            .await
            .unwrap();

        let crew: Value = signed_get(format!(
            "http://{addr}/api/v1/teams/team-a/sessions/root/crew"
        ))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
        let items = crew["items"].as_array().unwrap();
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0]["type"], "decision");
        assert_eq!(items[0]["author"], "kid");
        assert_eq!(items[0]["decision"]["title"], "Retry in the sender");
        assert_eq!(items[0]["decision"]["made"], "alone");
        assert_eq!(items[0]["decision"]["state"], "kept");
        assert_eq!(crew["decisions"]["decisions"][0]["state"], "kept");
        assert_eq!(crew["decisions"]["need_you"], 0);
        assert_eq!(crew["decisions"]["settled"], 1);
        assert_eq!(crew["decisions"]["made_alone"], 1);
    }

    #[tokio::test]
    async fn a_loop_error_is_an_item_in_the_crew_and_its_stream() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve_polls(&state, EVENTS_ONLY).await;
        store
            .create_session(&session("root"), TEST_USER)
            .await
            .unwrap();
        let mut frames = Frames::open(addr, "root").await;
        frames.until(|f| !f.is_empty()).await;
        let error = Event::Error {
            at_ms: Some(1),
            code: "provider_key_missing".into(),
            text: "This team has no key for openai.".into(),
        };

        store.append_event("root", &error).await.unwrap();

        let read = frames.until(|f| !f.is_empty()).await;
        assert_eq!(kinds(&read), ["item"]);
        assert_eq!(read[0].data["type"], "error");
        assert_eq!(read[0].data["code"], "provider_key_missing");
        let routes = serve(state.clone()).await;
        let crew: Value = signed_get(format!(
            "http://{routes}/api/v1/teams/team-a/sessions/root/crew"
        ))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
        assert_eq!(crew["items"][0]["type"], "error");
        assert_eq!(crew["items"][0]["author"], "root");
    }

    #[tokio::test]
    async fn an_unknown_session_has_no_crew() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        for path in ["crew", "crew/stream"] {
            let response = signed_get(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/nope/{path}"
            ))
            .await
            .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        }
    }

    #[tokio::test]
    async fn each_change_gives_one_frame() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve_polls(&state, EVENTS_ONLY).await;
        store
            .create_session(&session("root"), TEST_USER)
            .await
            .unwrap();
        let mut frames = Frames::open(addr, "root").await;
        assert_eq!(kinds(&frames.until(|f| !f.is_empty()).await), ["snapshot"]);

        say(&store, "root", Role::Assistant, text("hi")).await;
        let read = frames.until(|f| !f.is_empty()).await;
        assert_eq!(kinds(&read), ["item"]);
        assert_eq!(read[0].data["text"], "hi");

        store
            .set_todos("root", &[json!({ "content": "ship", "status": "todo" })])
            .await
            .unwrap();
        let read = frames.until(|f| !f.is_empty()).await;
        assert_eq!(kinds(&read), ["tasks"]);
        assert_eq!(read[0].data[0]["content"], "ship");

        let edit = Block::ToolCall {
            id: "e1".into(),
            name: "edit".into(),
            args: json!({ "path": "src/a.rs", "old": "x", "new": "y" }),
            continues_completion: false,
        };
        say(&store, "root", Role::Assistant, edit).await;
        store
            .append_tool_result("root", &edit_result("e1"), vec![edit_change("root")])
            .await
            .unwrap();
        let read = frames.until(|f| f.len() >= 5).await;
        assert_eq!(kinds(&read), ["item", "now", "item", "now", "file"]);
        assert_eq!(read[0].data["type"], "diff", "the call starts the card");
        assert_eq!(read[0].data["added"], serde_json::Value::Null);
        assert_eq!(
            (read[2].data["id"].clone(), read[2].data["added"].clone()),
            (read[0].data["id"].clone(), json!(1)),
            "the result replaces the card with its counts"
        );
        assert_eq!(read[3].data["finished"], true);
        assert_eq!(read[4].data["path"], "src/a.rs");

        let ask = Block::Ask(Ask {
            child_id: None,
            answer: None,
            origin: Some("root".into()),
            ..Ask::new(vec![Question::plain("ok?", vec![])])
        });
        say(&store, "root", Role::Assistant, ask).await;
        let read = frames.until(|f| f.len() >= 3).await;
        assert_eq!(kinds(&read), ["item", "question", "members"]);
        assert_eq!(read[1].data["origin"], "root");
        assert_eq!(read[2].data[0]["status"]["word"], "needs you");

        assert!(frames.during(Duration::from_millis(700)).await.is_empty());
    }

    #[tokio::test]
    async fn activity_reaches_the_members_before_the_session_poll_in_one_frame() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        store
            .create_session(&session("root"), TEST_USER)
            .await
            .unwrap();
        let mut frames = Frames::open(addr, "root").await;
        frames.until(|f| !f.is_empty()).await;
        let opened = Instant::now();

        let activity = |at_ms, file: &str| {
            serde_json::to_string(&Event::Activity {
                at_ms,
                phase: ActivityPhase::ToolStarted {
                    name: "edit".into(),
                    target: Some(format!("src/{file}")),
                },
            })
            .unwrap()
        };
        write_events(
            &state,
            "root",
            &[
                activity(1, "a.rs"),
                activity(2, "b.rs"),
                activity(3, "c.rs"),
            ],
        )
        .await;

        let read = frames.until(|f| !f.is_empty()).await;
        assert!(opened.elapsed() < CREW_POLLS.sessions);
        assert_eq!(kinds(&read), ["members"]);
        assert_eq!(read[0].data[0]["status"]["caption"], "editing c.rs");
        assert!(
            frames.during(Duration::from_millis(2500)).await.is_empty(),
            "the session poll keeps the newer activity"
        );
    }

    #[tokio::test]
    async fn a_reconnect_starts_with_a_new_snapshot() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        store
            .create_session(&session("root"), TEST_USER)
            .await
            .unwrap();
        say(&store, "root", Role::User, text("go")).await;

        let mut first = Frames::open(addr, "root").await;
        let snapshot = first.until(|f| !f.is_empty()).await.remove(0);
        let crew: Value = signed_get(format!(
            "http://{addr}/api/v1/teams/team-a/sessions/root/crew"
        ))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
        assert_eq!(snapshot.data, crew);
        drop(first);

        say(&store, "root", Role::Assistant, text("later")).await;
        let mut second = Frames::open(addr, "root").await;
        let snapshot = second.until(|f| !f.is_empty()).await.remove(0);
        assert_eq!(snapshot.kind, "snapshot");
        assert!(!snapshot.has_id);
        assert_eq!(snapshot.data["items"][1]["text"], "later");
    }

    #[tokio::test]
    async fn a_spawned_childs_live_output_arrives_from_its_first_delta() {
        let scripts = Arc::new(Mutex::new(VecDeque::from([vec![
            text_chunk("one"),
            text_chunk("two"),
        ]])));
        let (provider, _, _) = delayed_scripted_provider(scripts, Duration::ZERO).await;
        let state = test_state_with_models(Models::fixed(
            HashMap::from([("test".to_string(), openai_provider(provider))]),
            None,
        ))
        .await;
        let store = state.store.clone();
        let addr = serve_polls(&state, EVENTS_ONLY).await;
        store
            .create_session(&session("root"), TEST_USER)
            .await
            .unwrap();
        let mut frames = Frames::open(addr, "root").await;
        frames.until(|f| !f.is_empty()).await;

        store
            .create_session(&child_session("kid", "root"), TEST_USER)
            .await
            .unwrap();
        state
            .loops
            .start("kid", store.clone(), state.tunnels.clone(), "test");
        let spawn = Block::ToolCall {
            id: "c1".into(),
            name: "spawn".into(),
            args: json!({ "persona": "reviewer", "instructions": "check" }),
            continues_completion: false,
        };
        say(&store, "root", Role::Assistant, spawn).await;
        let spawned = Block::ToolResult {
            id: "c1".into(),
            name: "spawn".into(),
            is_error: false,
            content: json!({ "child_id": "kid" }),
        };
        say(&store, "root", Role::User, spawned).await;
        frames
            .until(|f| {
                f.iter()
                    .any(|frame| frame.kind == "item" && frame.data["child"] == "kid")
            })
            .await;
        say(&store, "kid", Role::User, text("check")).await;
        state.loops.wake(&state.team, "kid");

        let deltas = |frames: &[Frame]| -> String {
            frames
                .iter()
                .filter(|frame| frame.kind == "delta" && frame.data["member"] == "kid")
                .map(|frame| frame.data["text"].as_str().unwrap().to_string())
                .collect()
        };
        let read = frames.until(|f| deltas(f) == "onetwo").await;
        assert_eq!(deltas(&read), "onetwo");
        state.loops.stop(&state.team, "kid");
    }

    #[tokio::test]
    async fn a_members_new_cost_sends_the_trees_cost_after_the_members() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        three_deep(&store).await;
        let mut frames = Frames::open(addr, "root").await;
        let snapshot = frames.until(|f| !f.is_empty()).await.remove(0);
        assert_eq!(snapshot.data["cost"], 0.0);

        store
            .append_model_call(
                "kid",
                "m",
                "model-name",
                "p",
                None,
                "completion",
                None,
                None,
                None,
                Some(0.5),
            )
            .await
            .unwrap();

        let read = frames
            .until(|f| f.iter().any(|frame| frame.kind == "cost"))
            .await;
        let kinds = kinds(&read);
        let at = kinds.iter().position(|kind| *kind == "cost").unwrap();
        assert_eq!(kinds[at - 1], "members");
        assert_eq!(read[at].data, 0.5);
    }

    #[tokio::test]
    async fn a_stopped_subtree_leaves_the_members_and_a_stopped_root_ends_the_stream() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        three_deep(&store).await;
        let mut frames = Frames::open(addr, "kid").await;
        let snapshot = frames.until(|f| !f.is_empty()).await.remove(0);
        assert_eq!(ids(&snapshot.data["members"]).len(), 3);

        store.remove_session("grandkid").await.unwrap();
        store.remove_session("kid").await.unwrap();
        let read = frames.until(|f| !f.is_empty()).await;
        assert_eq!(kinds(&read), ["members"]);
        assert_eq!(ids(&read[0].data), ["root"]);

        store.remove_session("root").await.unwrap();
        let read = frames.until(|f| !f.is_empty()).await;
        assert_eq!(kinds(&read), ["ended"]);
        let deadline = Instant::now() + Duration::from_secs(1);
        assert!(frames.next(deadline).await.is_none());
        assert!(
            frames.body.next().await.is_none(),
            "the server closed the stream"
        );
    }

    #[tokio::test]
    async fn an_event_that_does_not_parse_is_skipped() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        store
            .create_session(&session("root"), TEST_USER)
            .await
            .unwrap();
        let bad = r#"{"kind":"nope"}"#.to_string();
        let bad_activity = r#"{"kind":"activity","at_ms":"x"}"#.to_string();
        write_events(&state, "root", &[bad.clone(), bad_activity]).await;
        let response = signed_get(format!(
            "http://{addr}/api/v1/teams/team-a/sessions/root/crew"
        ))
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let mut frames = Frames::open(addr, "root").await;
        frames.until(|f| !f.is_empty()).await;
        write_events(&state, "root", &[bad]).await;
        say(&store, "root", Role::Assistant, text("after")).await;
        let read = frames.until(|f| !f.is_empty()).await;
        assert_eq!(kinds(&read), ["item"]);
        assert_eq!(read[0].data["text"], "after");
    }

    #[tokio::test]
    async fn the_roots_open_question_is_complete_behind_a_full_page() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        store
            .create_session(&session("root"), TEST_USER)
            .await
            .unwrap();
        store
            .create_session(&child_session("kid", "root"), TEST_USER)
            .await
            .unwrap();
        let ask = Block::Ask(Ask {
            child_id: None,
            answer: None,
            origin: Some("root".into()),
            ..Ask::new(vec![Question::plain("which db?\nsee the notes", vec![])])
        });
        say(&store, "root", Role::Assistant, ask).await;
        for index in 0..HISTORY_PAGE_MAX + 1 {
            say(&store, "kid", Role::Assistant, text(&format!("m{index}"))).await;
        }

        let crew: Value = signed_get(format!(
            "http://{addr}/api/v1/teams/team-a/sessions/root/crew"
        ))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
        assert_eq!(
            (&crew["question"]["item_id"], &crew["question"]["caption"]),
            (&json!("1"), &json!("which db?"))
        );
        assert_eq!(crew["question"]["path"], json!(["root"]));
        assert_eq!(crew["members"][0]["status"]["word"], "needs you");
        let mut frames = Frames::open(addr, "root").await;
        let snapshot = frames.until(|f| !f.is_empty()).await.remove(0);
        assert_eq!(snapshot.data["question"], crew["question"]);
    }

    #[tokio::test]
    async fn a_spawn_result_subscribes_to_the_child_it_names() {
        let scripts = Arc::new(Mutex::new(VecDeque::new()));
        let (provider, _, _) = delayed_scripted_provider(scripts, Duration::ZERO).await;
        let state = test_state_with_models(Models::fixed(
            HashMap::from([("test".to_string(), openai_provider(provider))]),
            None,
        ))
        .await;
        let store = state.store.clone();
        store
            .create_session(&session("root"), TEST_USER)
            .await
            .unwrap();
        let (crew, last_seq) = build_crew(&state, &store, "root", "root").await.unwrap();
        let mut follower =
            CrewFollower::new((*state).clone(), store.clone(), crew, last_seq, EVENTS_ONLY);

        // The kid is no member of the crew and writes no event: only the
        // spawn result names it.
        store
            .create_session(&child_session("kid", "root"), TEST_USER)
            .await
            .unwrap();
        state
            .loops
            .start("kid", store.clone(), state.tunnels.clone(), "test");
        let spawn = Block::ToolCall {
            id: "c1".into(),
            name: "spawn".into(),
            args: json!({ "persona": "reviewer", "instructions": "check" }),
            continues_completion: false,
        };
        say(&store, "root", Role::Assistant, spawn).await;
        let spawned = Block::ToolResult {
            id: "c1".into(),
            name: "spawn".into(),
            is_error: false,
            content: json!({ "child_id": "kid" }),
        };
        say(&store, "root", Role::User, spawned).await;
        follower.poll_events().await;
        assert!(follower.live_members.contains("kid"));
        state.loops.stop(&state.team, "kid");
    }
}
