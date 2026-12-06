//! The web front end's browser checks. The real control-plane router serves
//! the front end and the client API from a temporary store seeded with
//! sessions, and Playwright Test in `web/` drives the front end in a
//! phone-sized and a laptop-sized Chromium. No loop or node runs: the front
//! end reads everything it draws from the store.
//!
//! The test needs `npm ci` in `web/` and Playwright's Chromium, so it is
//! `#[ignore]`d and runs on demand. See
//! `docs/developer/workflows/running-tests.md`.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;

use bosun_agent::adapters::Models;
use bosun_common::ask::Ask;
use bosun_common::ask::Question;
use bosun_common::ask::QuestionOption;
use bosun_common::config::ModelSlot;
use bosun_common::config::PersonaConfig;
use bosun_common::decision::DecisionMade;
use bosun_common::decision::DecisionState;
use bosun_common::decision::NewDecision;
use bosun_common::session::ActivityPhase;
use bosun_common::session::Block;
use bosun_common::session::ChildEventKind;
use bosun_common::session::Event;
use bosun_common::session::Message;
use bosun_common::session::Permission;
use bosun_common::session::Role;
use bosun_common::session::Session;
use bosun_common::session::SessionState;
use bosun_common::types::UpdateStatus;
use bosun_control::api::AppState;
use bosun_control::api::router;
use bosun_control::commands::CommandQueue;
use bosun_control::loops::AgentRegistry;
use bosun_control::mcp_manager::McpManagers;
use bosun_control::mcp_oauth::McpOAuthContext;
use bosun_control::registry::NodeRegistry;
use bosun_control::skills_repos::GitHubClient;
use bosun_control::tunnel::TunnelRegistry;
use bosun_store::store::RouteAnswer;
use bosun_store::team_store::Directory;
use bosun_store::team_store::TeamStore;
use bosun_store::testing::TEST_TEAM;
use bosun_store::testing::TEST_USER;
use bosun_store::testing::TestStore;
use bosun_store::testing::enrol_test_node;
use bosun_store::testing::signed_in_user;
use bosun_store::testing::test_master_key;
use bosun_store::testing::test_store;
use serde_json::json;

/// The node every seeded session works on.
const NODE: &str = "node-1";
/// The session with a long transcript.
const LONG: &str = "long-session";
/// The long session's child, which the long session spawns.
const CHILD: &str = "child-session";
/// A session whose question and its answered copy sit on either side of the
/// first page boundary.
const ASK: &str = "ask-session";
/// The child whose question the ask session surfaced.
const ASK_CHILD: &str = "ask-child";
/// A running session whose newest event is loop activity.
const RUNNING: &str = "running-session";
/// A session whose last message is a question nobody has answered.
const PENDING_ASK: &str = "pending-ask-session";
/// A session with no messages at all.
const EMPTY: &str = "empty-session";
/// A session whose one reply holds a mermaid diagram.
const DIAGRAM: &str = "diagram-session";
/// A session with one of every block kind the transcript draws, and one of
/// every tool result that may or may not name a child.
const KINDS: &str = "kinds-session";
/// A session whose `message_child` result answers a call id that the kinds
/// session left unanswered, so a result here names no child.
const REUSE: &str = "reuse-session";
/// A session whose last message is a question with no options to tap.
const OPEN_ASK: &str = "open-ask-session";
/// A tree three deep: the lead orders a reviewer and a builder, the builder
/// orders a researcher, and the researcher's question climbs to the reader.
const CHAIN: &str = "chain-session";
const CHAIN_REVIEWER: &str = "chain-reviewer";
const CHAIN_BUILDER: &str = "chain-builder";
const CHAIN_RESEARCHER: &str = "chain-researcher";
/// A session that reads two files, writes one, and fails an edit, so its Chat
/// holds a folded line, a write's card and a failed card, and its Files view
/// holds the written file.
const FILES: &str = "files-session";
/// A session that last did anything six days ago, so Work shows it parked.
const PARKED: &str = "parked-session";
/// A session whose lead asks the reader two questions, each option with its
/// reasons and one recommended.
const QUESTIONS: &str = "questions-session";
/// A session whose agents made decisions: one open, one kept, one with the
/// reader, while the lead asks the reader a question.
const DECISIONS: &str = "decisions-session";
/// How long before the run the reader last left the Work list.
const SEEN_AGO_MS: u64 = 3 * 60 * 60 * 1000;
/// The call id the kinds session leaves unanswered and the reuse session
/// answers.
const UNANSWERED_CALL: &str = "message-child-open";
/// How many turns the long session holds. Each turn is four messages, so the
/// transcript is many pages long.
const TURNS: usize = 300;
/// Root sessions beyond the seeded ones, so the home list scrolls.
const FILLER_SESSIONS: usize = 40;
/// How long the whole Playwright run may take. A hung browser must not hold
/// the test forever.
const PLAYWRIGHT_TIMEOUT: Duration = Duration::from_secs(300);
/// The sign-in token the checks send in the `bosun_session` cookie.
const SESSION_TOKEN: &str = "browser-checks-token";

#[tokio::test]
#[ignore = "needs playwright and its chromium"]
async fn the_front_end_passes_its_browser_checks() {
    let store = test_store().await;
    signed_in_user(&store.database.pool, TEST_USER, TEST_TEAM, SESSION_TOKEN).await;
    // The team lists and chooses only the nodes it has enrolled.
    enrol_test_node(&store.database.pool, TEST_TEAM, NODE).await;
    seed(&store).await;
    let addr = serve(&store).await;

    let web = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web");
    // The pinned binary runs directly, so `kill_on_drop` stops Playwright
    // itself. Windows installs it as a batch file.
    let name = if cfg!(windows) {
        "playwright.cmd"
    } else {
        "playwright"
    };
    let playwright = web.join("node_modules/.bin").join(name);
    let mut checks = tokio::process::Command::new(&playwright)
        .arg("test")
        .current_dir(&web)
        .env("BOSUN_BASE_URL", format!("http://{addr}"))
        .env("BOSUN_SESSION_TOKEN", SESSION_TOKEN)
        .kill_on_drop(true)
        .spawn()
        .expect("web/node_modules should hold Playwright: run `npm ci` in web/, and see docs/developer/workflows/running-tests.md");
    let status = tokio::time::timeout(PLAYWRIGHT_TIMEOUT, checks.wait())
        .await
        .expect("Playwright should finish within its timeout")
        .unwrap();
    assert!(
        status.success(),
        "Playwright reported failed checks; its output is printed above. If Chromium is not installed, see docs/developer/workflows/running-tests.md"
    );
}

/// The real router over `store`, on a free port. The seeded sessions' node is
/// up and two personas are configured, so the start box has choices, but no
/// node answers commands, so the routes that start work never finish.
async fn serve(store: &TestStore) -> SocketAddr {
    let oauth = McpOAuthContext::new(reqwest::Client::new(), None);
    // No heartbeat follows, so the node stays up only for the timeout, which
    // outlasts the whole run.
    let registry = NodeRegistry::new(PLAYWRIGHT_TIMEOUT);
    registry.upsert(
        store.team_id(),
        NODE,
        "test",
        UpdateStatus::default(),
        SystemTime::now(),
    );
    let state = Arc::new(AppState {
        registry: Arc::new(registry),
        commands: Arc::new(CommandQueue::new(Duration::from_secs(30))),
        tunnels: Arc::new(TunnelRegistry::new()),
        directory: Directory::new(store.database.pool.clone()),
        master_key: test_master_key(),
        github: GitHubClient::new("http://127.0.0.1:1", "http://127.0.0.1:1", None),
        loops: Arc::new(AgentRegistry::new(
            Models::new(
                model_slots(),
                reqwest::Client::new(),
                bosun_agent::model_url::TeamHttp::new(&reqwest::Client::new(), false).unwrap(),
            ),
            HashMap::new(),
        )),
        personas: HashMap::from([persona("coder"), persona("reviewer")]),
        default_persona: Some("coder".into()),
        oauth_redirect_uri: None,
        cors_origins: Vec::new(),
        parked_after_days: 3,
        identity_providers: bosun_control::identity::IdentityProviders::default(),
        sign_in: bosun_control::sign_in::SignIn::default(),
        mcp: Arc::new(McpManagers::new(oauth.clone(), reqwest::Client::new())),
        mcp_oauth: oauth,
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router(state)).await.unwrap();
    });
    addr
}

/// One slot with no default for each Playwright project, so the projects,
/// which share this control plane, each map their own.
fn model_slots() -> HashMap<String, ModelSlot> {
    ["phone", "laptop"]
        .into_iter()
        .map(|project| {
            let slot = ModelSlot {
                description: format!("the {project} check's model"),
                default: None,
                max_output_tokens: None,
                thinking_budget_tokens: None,
            };
            (format!("mapped-{project}"), slot)
        })
        .collect()
}

fn persona(name: &str) -> (String, PersonaConfig) {
    let config = PersonaConfig {
        model: "test-model".into(),
        permission: Permission::ReadWrite,
        allowed_tools: "*".into(),
        description: format!("the {name}"),
        system_prompt: None,
    };
    (name.into(), config)
}

async fn seed(store: &TeamStore) {
    seed_long_session(store).await;
    seed_child(store).await;
    seed_ask_session(store).await;
    seed_running_session(store).await;
    seed_pending_ask_session(store).await;
    create(store, EMPTY, None, Some("the empty session"), 1_999_990).await;
    seed_diagram_session(store).await;
    seed_kinds_session(store).await;
    seed_reuse_session(store).await;
    seed_open_ask_session(store).await;
    seed_chain_session(store).await;
    seed_files_session(store).await;
    seed_parked_session(store).await;
    seed_questions_session(store).await;
    seed_decisions_session(store).await;
    store
        .set_reader_seen_at_ms(TEST_USER, now_ms() - SEEN_AGO_MS)
        .await
        .unwrap();
    for i in 0..FILLER_SESSIONS {
        // A summary with no break in it is what a model writes for a path or
        // an identifier, and the list row must still fit the screen.
        let summary = format!("filler {i:02} {}", "unbroken_summary_".repeat(12));
        create(
            store,
            &format!("filler-{i:02}"),
            None,
            Some(&summary),
            1_000 + i as i64,
        )
        .await;
    }
}

/// Every turn has the events a real turn records between its messages: an
/// activity phase, a tool call and its result, a model call. The assistant's
/// reply carries a code line, a table row and a link, each wider than a phone.
async fn seed_long_session(store: &TeamStore) {
    create(store, LONG, None, Some("the long session"), 2_000_000).await;
    let wide = format!(
        "\n\n```\n{}\n```\n\n| a | b |\n|---|---|\n| {} | y |\n\nhttps://example.com/{}",
        "wide_code_line_".repeat(30),
        "cell".repeat(40),
        "a".repeat(150),
    );
    for i in 0..TURNS {
        store
            .append_event(
                LONG,
                &Event::Activity {
                    at_ms: now_ms(),
                    phase: ActivityPhase::WakeStarted,
                },
            )
            .await
            .unwrap();
        text(store, LONG, Role::User, &format!("user message {i}")).await;
        let call = format!("call-{i}");
        let command = format!("ls -la /very/long/path/{}", "x".repeat(200));
        message(
            store,
            LONG,
            Role::Assistant,
            Block::ToolCall {
                id: call.clone(),
                name: "shell".into(),
                args: json!({ "command": command }),
                continues_completion: false,
            },
        )
        .await;
        message(
            store,
            LONG,
            Role::User,
            Block::ToolResult {
                id: call,
                name: "shell".into(),
                is_error: false,
                content: json!("out ".repeat(50)),
            },
        )
        .await;
        store
            .append_event(
                LONG,
                &Event::ModelCall {
                    at_ms: Some(now_ms()),
                    model: "test-model".into(),
                    provider: "test-provider".into(),
                    kind: "completion".into(),
                    input_tokens: Some(10),
                    cached_input_tokens: None,
                    output_tokens: Some(5),
                    cost: None,
                },
            )
            .await
            .unwrap();
        text(store, LONG, Role::Assistant, &format!("reply {i}{wide}")).await;
    }
    // The spawn sits in the newest page of the transcript.
    message(
        store,
        LONG,
        Role::Assistant,
        Block::ToolCall {
            id: "spawn-1".into(),
            name: "spawn".into(),
            args: json!({ "prompt": "look around" }),
            continues_completion: false,
        },
    )
    .await;
    message(
        store,
        LONG,
        Role::User,
        Block::ToolResult {
            id: "spawn-1".into(),
            name: "spawn".into(),
            is_error: false,
            content: json!({ "child_id": CHILD }),
        },
    )
    .await;
}

async fn seed_child(store: &TeamStore) {
    create(store, CHILD, Some(LONG), None, 2_000_001).await;
    for i in 0..5 {
        text(store, CHILD, Role::User, &format!("child message {i}")).await;
        let reply = format!("child reply {i}\n\n```\n{}\n```", "child_code_".repeat(40));
        text(store, CHILD, Role::Assistant, &reply).await;
    }
}

/// A child raises a question, the session surfaces it, and the user's answer
/// is routed back to the child, as the loop and the answer route record it.
/// Routing appends the answered copy of the question as an event, so the
/// question and its copy are two message events. The session is seeded so the
/// first page of its history opens with the copy and the question is the last
/// message of the page before it.
async fn seed_ask_session(store: &TeamStore) {
    create(store, ASK, None, Some("the ask session"), 1_999_999).await;
    create(store, ASK_CHILD, Some(ASK), None, 1_999_998).await;
    for i in 0..100 {
        text(store, ASK, Role::User, &format!("before {i}")).await;
    }
    let question = "Which one?";
    let ask_id = store
        .append_message(
            ASK,
            Role::Assistant,
            &Block::Ask(Ask {
                child_id: Some(ASK_CHILD.into()),
                answer: None,
                origin: Some(ASK_CHILD.into()),
                ..Ask::new(vec![Question::plain(
                    question,
                    vec!["first".into(), "second".into()],
                )])
            }),
        )
        .await
        .unwrap();
    store
        .set_pending_ask(ASK, ASK_CHILD, ASK_CHILD, question, ask_id)
        .await
        .unwrap();
    let routed = store.route_answer(ASK, "first", &[]).await.unwrap();
    assert_eq!(
        routed,
        RouteAnswer::Routed {
            leaf_id: ASK_CHILD.into()
        }
    );
    for i in 0..59 {
        text(store, ASK, Role::User, &format!("after {i}")).await;
    }
}

/// The state change is recorded before the first message, so the stream's tail
/// does not replay it: a client learns the state from the session row only.
async fn seed_running_session(store: &TeamStore) {
    create(store, RUNNING, None, Some("the running session"), 1_999_993).await;
    store
        .set_state(RUNNING, SessionState::Running)
        .await
        .unwrap();
    text(store, RUNNING, Role::User, "start working").await;
    store
        .append_event(
            RUNNING,
            &Event::Activity {
                at_ms: now_ms(),
                phase: ActivityPhase::WakeStarted,
            },
        )
        .await
        .unwrap();
}

async fn seed_parked_session(store: &TeamStore) {
    create(store, PARKED, None, Some("the parked session"), 1_999_994).await;
    store
        .append_event(
            PARKED,
            &Event::Activity {
                at_ms: now_ms() - 6 * 24 * 60 * 60 * 1000,
                phase: ActivityPhase::WakeStarted,
            },
        )
        .await
        .unwrap();
}

async fn seed_pending_ask_session(store: &TeamStore) {
    create(
        store,
        PENDING_ASK,
        None,
        Some("the pending ask session"),
        1_999_992,
    )
    .await;
    text(store, PENDING_ASK, Role::User, "ask me something").await;
    message(
        store,
        PENDING_ASK,
        Role::Assistant,
        // The ask session's question, word for word and from the same child.
        Block::Ask(Ask {
            child_id: Some(ASK_CHILD.into()),
            answer: None,
            origin: None,
            ..Ask::new(vec![Question::plain(
                "Which one?",
                vec!["first".into(), "second".into()],
            )])
        }),
    )
    .await;
}

async fn seed_diagram_session(store: &TeamStore) {
    // The reply is the session's first message, so a session opened after one
    // that was streaming draws it first.
    create(store, DIAGRAM, None, Some("the diagram session"), 1_999_991).await;
    text(
        store,
        DIAGRAM,
        Role::Assistant,
        "Here it is:\n\n```mermaid\ngraph TD\n  A --> B\n```",
    )
    .await;
}

async fn seed_kinds_session(store: &TeamStore) {
    create(store, KINDS, None, Some("the kinds session"), 1_999_989).await;
    text(store, KINDS, Role::User, "kinds start").await;
    // A `message_child` call and its result: the result answers `ok`, so the
    // child it names is the one its call named. The call names the ask
    // session's child, so following it replaces a followed long-session child.
    call(
        store,
        KINDS,
        "message-child-1",
        "message_child",
        json!({ "id": ASK_CHILD, "message": "hi" }),
    )
    .await;
    result(
        store,
        KINDS,
        "message-child-1",
        "message_child",
        false,
        json!({ "ok": true }),
    )
    .await;
    // A spawn that failed names no child, and neither does another tool's
    // result that carries a `child_id`, or another tool's `id` argument.
    call(
        store,
        KINDS,
        "spawn-failed",
        "spawn",
        json!({ "prompt": "x" }),
    )
    .await;
    result(
        store,
        KINDS,
        "spawn-failed",
        "spawn",
        true,
        json!("no node"),
    )
    .await;
    call(
        store,
        KINDS,
        "status-1",
        "session_status",
        json!({ "id": CHILD }),
    )
    .await;
    result(
        store,
        KINDS,
        "status-1",
        "session_status",
        false,
        json!({ "child_id": CHILD, "state": "idle" }),
    )
    .await;
    call(
        store,
        KINDS,
        UNANSWERED_CALL,
        "message_child",
        json!({ "id": CHILD, "message": "hello" }),
    )
    .await;
    message(
        store,
        KINDS,
        Role::Assistant,
        Block::Reasoning {
            text: "thinking hard".into(),
        },
    )
    .await;
    message(
        store,
        KINDS,
        Role::Assistant,
        Block::Summary {
            text: "a summary line".into(),
        },
    )
    .await;
    message(
        store,
        KINDS,
        Role::Assistant,
        Block::ContextSize {
            tokens: 50_000,
            window: 100_000,
            compact_at: 80_000,
        },
    )
    .await;
    message(
        store,
        KINDS,
        Role::User,
        Block::ContextCleared {
            reason: "starting over".into(),
            instructions: "fresh instructions text".into(),
        },
    )
    .await;
    message(
        store,
        KINDS,
        Role::User,
        Block::ChildEvent {
            child_id: CHILD.into(),
            kind: ChildEventKind::Report,
            text: "done".into(),
            origin: None,
        },
    )
    .await;
    message(
        store,
        KINDS,
        Role::Assistant,
        Block::Ask(Ask {
            child_id: None,
            answer: Some("yes".into()),
            origin: None,
            ..Ask::new(vec![Question::plain(
                "Proceed?",
                vec!["yes".into(), "no".into()],
            )])
        }),
    )
    .await;
    store
        .append_event(
            KINDS,
            &Event::ModelCall {
                at_ms: Some(now_ms()),
                model: "test-model".into(),
                provider: "test-provider".into(),
                kind: "completion".into(),
                input_tokens: Some(10),
                cached_input_tokens: Some(3),
                output_tokens: Some(5),
                cost: Some(0.5),
            },
        )
        .await
        .unwrap();
    store
        .append_event(
            KINDS,
            &Event::Warning {
                text: "a server is unavailable".into(),
            },
        )
        .await
        .unwrap();
    // An aligned table, a lone pipe in prose, and a table wider than a phone.
    let tables = format!(
        "tables\n\n| left | centre | right |\n|---|:---:|---:|\n| l | c | r |\n\na | b\n\n| wide | table |\n|---|---|\n| {} | {} |",
        "wide cell ".repeat(20),
        "more ".repeat(20),
    );
    text(store, KINDS, Role::Assistant, &tables).await;
    text(store, KINDS, Role::Assistant, "kinds end").await;
}

async fn seed_reuse_session(store: &TeamStore) {
    create(store, REUSE, None, Some("the reuse session"), 1_999_988).await;
    text(store, REUSE, Role::User, "reuse start").await;
    result(
        store,
        REUSE,
        UNANSWERED_CALL,
        "message_child",
        false,
        json!({ "ok": true }),
    )
    .await;
}

async fn seed_open_ask_session(store: &TeamStore) {
    create(
        store,
        OPEN_ASK,
        None,
        Some("the open ask session"),
        1_999_987,
    )
    .await;
    text(store, OPEN_ASK, Role::User, "ask me anything").await;
    message(
        store,
        OPEN_ASK,
        Role::Assistant,
        Block::Ask(Ask {
            child_id: None,
            answer: None,
            origin: None,
            ..Ask::new(vec![Question::plain("What next?", vec![])])
        }),
    )
    .await;
}

async fn seed_questions_session(store: &TeamStore) {
    create(
        store,
        QUESTIONS,
        None,
        Some("the questions session"),
        1_999_984,
    )
    .await;
    text(store, QUESTIONS, Role::User, "make the heartbeat robust").await;
    let option = |label: &str, detail: &str, recommended: bool| QuestionOption {
        label: label.into(),
        detail: Some(detail.into()),
        recommended,
    };
    message(
        store,
        QUESTIONS,
        Role::Assistant,
        Block::Ask(Ask {
            origin: Some(QUESTIONS.into()),
            ..Ask::new(vec![
                Question {
                    message: "After how many missed beats should a node be marked down?".into(),
                    options: vec![
                        option("3 beats", "Fastest to spot a real failure.", false),
                        option("5 beats", "Rides out most network blips.", true),
                    ],
                },
                Question {
                    message: "When should its miss count reset?".into(),
                    options: vec![option("At the first good beat", "Simplest.", false)],
                },
            ])
        }),
    )
    .await;
}

async fn seed_decisions_session(store: &TeamStore) {
    create(
        store,
        DECISIONS,
        None,
        Some("the decisions session"),
        1_999_983,
    )
    .await;
    text(store, DECISIONS, Role::User, "add retry to the heartbeat").await;
    let decision = |title: &str, why: &str, made: DecisionMade| NewDecision {
        title: title.into(),
        why: why.into(),
        options_considered: Vec::new(),
        files: Vec::new(),
        made,
    };
    store
        .record_decision(
            DECISIONS,
            &decision(
                "Read the miss limit from config",
                "config, so ops can tune it",
                DecisionMade::WithReader,
            ),
            "call-decide",
        )
        .await
        .unwrap();
    let kept = store
        .record_decision(
            DECISIONS,
            &decision(
                "Retry in the sender, not in the receiver",
                "The receiver cannot tell a lost beat from a slow one.",
                DecisionMade::Alone,
            ),
            "call-decide",
        )
        .await
        .unwrap();
    store
        .set_decision_state(kept.id, DecisionState::Kept)
        .await
        .unwrap();
    store
        .record_decision(
            DECISIONS,
            &NewDecision {
                options_considered: vec!["a fixed 5 s delay".into(), "linear backoff".into()],
                files: vec!["node/health.rs".into()],
                ..decision(
                    "Exponential backoff with jitter, from 1 s up to 30 s",
                    "It matches the retry policy in control/client.rs.",
                    DecisionMade::Alone,
                )
            },
            "call-decide",
        )
        .await
        .unwrap();
    message(
        store,
        DECISIONS,
        Role::Assistant,
        Block::Ask(Ask {
            origin: Some(DECISIONS.into()),
            ..Ask::new(vec![Question::plain(
                "Which log level for a missed beat?",
                vec!["warn".into(), "info".into()],
            )])
        }),
    )
    .await;
}

/// The written file has more lines than a card shows before a tap.
async fn seed_files_session(store: &TeamStore) {
    create(store, FILES, None, Some("the files session"), 1_999_985).await;
    text(store, FILES, Role::User, "write the notes").await;
    for (id, path) in [("read-1", "a.md"), ("read-2", "b.md")] {
        call(store, FILES, id, "file_read", json!({ "path": path })).await;
        result(store, FILES, id, "file_read", false, json!("text")).await;
    }
    let content = (1..=8)
        .map(|i| format!("note line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let args = json!({ "path": "notes.md", "content": content });
    call(store, FILES, "write-1", "file_write", args.clone()).await;
    let written = json!({ "created": true, "added": 8, "removed": 0 });
    let files = bosun_common::crew::tool_file_changes(
        FILES,
        Some(now_ms()),
        "file_write",
        &args,
        false,
        &written,
    );
    let message = Message {
        role: Role::User,
        block: Block::ToolResult {
            id: "write-1".into(),
            name: "file_write".into(),
            is_error: false,
            content: written,
        },
    };
    store
        .append_tool_result(FILES, &message, files)
        .await
        .unwrap();
    call(
        store,
        FILES,
        "edit-1",
        "edit",
        json!({ "path": "a.md", "old": "x", "new": "y" }),
    )
    .await;
    result(
        store,
        FILES,
        "edit-1",
        "edit",
        true,
        json!({ "error": "no match" }),
    )
    .await;
}

/// Written in the order a running tree records it, so the tree stream replays
/// each order before the child's first message and each question before the
/// parent passes it on.
async fn seed_chain_session(store: &TeamStore) {
    member(
        store,
        CHAIN,
        None,
        "lead",
        Some("the chain session"),
        1_999_986,
    )
    .await;
    text(store, CHAIN, Role::User, "Build the Windows service").await;
    text(store, CHAIN, Role::Assistant, "I split the work two ways.").await;
    let review = "Review task 2 when it lands";
    call(
        store,
        CHAIN,
        "spawn-reviewer",
        "spawn",
        json!({ "persona": "reviewer", "instructions": review }),
    )
    .await;
    member(
        store,
        CHAIN_REVIEWER,
        Some(CHAIN),
        "reviewer",
        None,
        2_000_101,
    )
    .await;
    text(store, CHAIN_REVIEWER, Role::User, review).await;
    result(
        store,
        CHAIN,
        "spawn-reviewer",
        "spawn",
        false,
        json!({ "child_id": CHAIN_REVIEWER }),
    )
    .await;
    let build = "Tasks 1 to 3. Start with the exit codes.";
    call(
        store,
        CHAIN,
        "spawn-builder",
        "spawn",
        json!({ "persona": "builder", "instructions": build }),
    )
    .await;
    member(
        store,
        CHAIN_BUILDER,
        Some(CHAIN),
        "builder",
        None,
        2_000_102,
    )
    .await;
    text(store, CHAIN_BUILDER, Role::User, build).await;
    result(
        store,
        CHAIN,
        "spawn-builder",
        "spawn",
        false,
        json!({ "child_id": CHAIN_BUILDER }),
    )
    .await;
    let passes = "Task 2 passes. One P2 on the log line.";
    text(store, CHAIN_REVIEWER, Role::Assistant, passes).await;
    child_event(
        store,
        CHAIN,
        CHAIN_REVIEWER,
        ChildEventKind::Report,
        passes,
        None,
    )
    .await;
    text(
        store,
        CHAIN_BUILDER,
        Role::Assistant,
        "builder is mapping the shutdown reason",
    )
    .await;
    let research = "Find out how WinSW 3 stops a service.";
    call(
        store,
        CHAIN_BUILDER,
        "spawn-researcher",
        "spawn",
        json!({ "persona": "researcher", "instructions": research }),
    )
    .await;
    member(
        store,
        CHAIN_RESEARCHER,
        Some(CHAIN_BUILDER),
        "researcher",
        None,
        2_000_103,
    )
    .await;
    text(store, CHAIN_RESEARCHER, Role::User, research).await;
    result(
        store,
        CHAIN_BUILDER,
        "spawn-researcher",
        "spawn",
        false,
        json!({ "child_id": CHAIN_RESEARCHER }),
    )
    .await;
    let question = "Pin WinSW 2.12, or move to 3?";
    ask(store, CHAIN_RESEARCHER, question, None, CHAIN_RESEARCHER).await;
    child_event(
        store,
        CHAIN_BUILDER,
        CHAIN_RESEARCHER,
        ChildEventKind::Ask,
        question,
        Some(CHAIN_RESEARCHER),
    )
    .await;
    ask(
        store,
        CHAIN_BUILDER,
        question,
        Some(CHAIN_RESEARCHER),
        CHAIN_RESEARCHER,
    )
    .await;
    child_event(
        store,
        CHAIN,
        CHAIN_BUILDER,
        ChildEventKind::Ask,
        question,
        Some(CHAIN_RESEARCHER),
    )
    .await;
    let ask_id = ask(
        store,
        CHAIN,
        question,
        Some(CHAIN_BUILDER),
        CHAIN_RESEARCHER,
    )
    .await;
    store
        .set_pending_ask(CHAIN, CHAIN_BUILDER, CHAIN_RESEARCHER, question, ask_id)
        .await
        .unwrap();
}

/// A question `session` asks: its own when `origin` is the session itself,
/// or one `child` passed up from the leaf `origin`.
async fn ask(
    store: &TeamStore,
    session: &str,
    question: &str,
    child: Option<&str>,
    origin: &str,
) -> i64 {
    store
        .append_message(
            session,
            Role::Assistant,
            &Block::Ask(Ask {
                child_id: child.map(str::to_string),
                answer: None,
                origin: Some(origin.into()),
                ..Ask::new(vec![Question::plain(
                    question,
                    vec!["Pin 2.12".into(), "Move to 3".into()],
                )])
            }),
        )
        .await
        .unwrap()
}

async fn child_event(
    store: &TeamStore,
    session: &str,
    child: &str,
    kind: ChildEventKind,
    text: &str,
    origin: Option<&str>,
) {
    let block = Block::ChildEvent {
        child_id: child.into(),
        kind,
        text: text.into(),
        origin: origin.map(str::to_string),
    };
    message(store, session, Role::User, block).await;
}

async fn call(store: &TeamStore, session: &str, id: &str, name: &str, args: serde_json::Value) {
    let block = Block::ToolCall {
        id: id.into(),
        name: name.into(),
        args,
        continues_completion: false,
    };
    message(store, session, Role::Assistant, block).await;
}

async fn result(
    store: &TeamStore,
    session: &str,
    id: &str,
    name: &str,
    is_error: bool,
    content: serde_json::Value,
) {
    let block = Block::ToolResult {
        id: id.into(),
        name: name.into(),
        is_error,
        content,
    };
    message(store, session, Role::User, block).await;
}

/// A session of a tree with its persona: a child belongs to its parent's
/// tree, whose root owns every member.
async fn member(
    store: &TeamStore,
    id: &str,
    parent: Option<&str>,
    persona: &str,
    summary: Option<&str>,
    created_at_secs: i64,
) {
    let owner = match parent {
        Some(parent) => {
            store
                .get_session(parent)
                .await
                .unwrap()
                .expect("a parent is created before its child")
                .owner_id
        }
        None => id.to_string(),
    };
    store
        .create_session(
            &Session {
                id: id.into(),
                node: NODE.into(),
                repo_url: None,
                git_ref: None,
                dir: "/work/repo".into(),
                model: "test-model".into(),
                persona: Some(persona.into()),
                parent_id: parent.map(str::to_string),
                owner_id: owner,
                permission: Permission::ReadWrite,
                allowed_tools: "*".into(),
                mcp_servers: "".into(),
                state: SessionState::WaitingForInput,
                interrupt_cause: None,
                created_at_secs,
                prompt: None,
                summary: summary.map(str::to_string),
            },
            TEST_USER,
        )
        .await
        .unwrap();
}

async fn create(
    store: &TeamStore,
    id: &str,
    parent: Option<&str>,
    summary: Option<&str>,
    created_at_secs: i64,
) {
    store
        .create_session(
            &Session {
                id: id.into(),
                node: NODE.into(),
                repo_url: None,
                git_ref: None,
                dir: "/work/repo".into(),
                model: "test-model".into(),
                persona: None,
                parent_id: parent.map(str::to_string),
                owner_id: parent.unwrap_or(id).into(),
                permission: Permission::ReadWrite,
                allowed_tools: "*".into(),
                mcp_servers: "".into(),
                state: SessionState::WaitingForInput,
                interrupt_cause: None,
                created_at_secs,
                prompt: Some("look around".into()),
                summary: summary.map(str::to_string),
            },
            TEST_USER,
        )
        .await
        .unwrap();
}

async fn text(store: &TeamStore, session: &str, role: Role, text: &str) {
    message(store, session, role, Block::Text { text: text.into() }).await;
}

async fn message(store: &TeamStore, session: &str, role: Role, block: Block) {
    store.append_message(session, role, &block).await.unwrap();
}

fn now_ms() -> u64 {
    bosun_common::time::unix_ms(std::time::SystemTime::now())
}
