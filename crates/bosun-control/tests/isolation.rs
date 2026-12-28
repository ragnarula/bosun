//! One team's data stays in that team. Two users each have a personal team,
//! A and B, with one of everything a team keeps. Every client route is
//! called with no sign-in, as user B in team A, and as user B in team B with
//! team A's ids, and no answer carries team A's data. User B, made a member
//! of team A who is not an admin, is refused every route that needs an
//! admin, and reads team A's model setup without its keys.
//!
//! Two more checks of the plan live next to the code they test, because they
//! need its private test helpers:
//! - a node of team B gets none of team A's work, even under the same name:
//!   `a_node_of_another_team_takes_none_of_the_commands_of_a_node_of_the_same_name`
//!   (poll) and `a_tool_call_reaches_the_node_of_its_sessions_team` (tunnel)
//!   in `src/api.rs`;
//! - a turn in each team carries its own connection's key:
//!   `two_teams_reach_the_provider_with_their_own_keys` in
//!   `bosun-agent/src/agent_loop.rs`.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use bosun_agent::adapters::Models;
use bosun_common::config::ModelSlot;
use bosun_common::config::PersonaConfig;
use bosun_common::decision::DecisionMade;
use bosun_common::decision::NewDecision;
use bosun_common::mcp::McpAuth;
use bosun_common::mcp::McpServerSecret;
use bosun_common::session::Block;
use bosun_common::session::Event;
use bosun_common::session::Permission;
use bosun_common::session::Role;
use bosun_common::session::Session;
use bosun_common::session::SessionState;
use bosun_control::api::AppState;
use bosun_control::api::client_routes;
use bosun_control::api::router;
use bosun_control::commands::CommandQueue;
use bosun_control::loops::AgentRegistry;
use bosun_control::registry::NodeRegistry;
use bosun_control::sign_in::SESSION_COOKIE;
use bosun_control::skills_repos::GitHubClient;
use bosun_control::tunnel::TunnelRegistry;
use bosun_store::api_tokens::CreatedApiToken;
use bosun_store::sandboxes::Isolation;
use bosun_store::sandboxes::TemplateFields;
use bosun_store::store::PushSubscription;
use bosun_store::team_models::ConnectionFields;
use bosun_store::team_models::TeamModel;
use bosun_store::team_store::Directory;
use bosun_store::team_store::TeamId;
use bosun_store::team_store::TeamStore;
use bosun_store::testing::TEST_TEAM;
use bosun_store::testing::TEST_USER;
use bosun_store::testing::TestStore;
use bosun_store::testing::enrol_test_node;
use bosun_store::testing::signed_in_user;
use bosun_store::testing::test_master_key;
use bosun_store::testing::test_store;
use bosun_test_support::wait_for;
use reqwest::Method;
use reqwest::StatusCode;
use serde_json::Value;
use serde_json::json;

/// What a client route answers a request with no sign-in.
#[derive(Clone, Copy, PartialEq)]
enum SignedOut {
    /// `unauthenticated`.
    Refused,
    /// The route needs no sign-in, such as the start of a sign-in.
    Served,
}

/// One client route: its method, its path template as the router names it,
/// a query string, the body the test sends, and its answer to no sign-in.
/// `body` takes the team whose ids the request names.
struct Route {
    method: &'static str,
    path: &'static str,
    query: &'static str,
    body: fn(&Team) -> Value,
    signed_out: SignedOut,
}

const fn route(method: &'static str, path: &'static str) -> Route {
    Route {
        method,
        path,
        query: "",
        body: |_| Value::Null,
        signed_out: SignedOut::Refused,
    }
}

const fn with_body(method: &'static str, path: &'static str, body: fn(&Team) -> Value) -> Route {
    Route {
        method,
        path,
        query: "",
        body,
        signed_out: SignedOut::Refused,
    }
}

/// Every client route `router` serves. `every_route_the_router_serves_is_listed`
/// fails when this and the router differ.
///
/// The team routes come first, and `POST /auth/signout` last: it signs the
/// caller out.
const ROUTES: &[Route] = &[
    with_body("POST", "/teams/{team}/push/subscriptions", |_| {
        json!({
            "endpoint": "https://push.example/new",
            "keys": { "p256dh": "x", "auth": "y" },
        })
    }),
    with_body(
        "DELETE",
        "/teams/{team}/push/subscriptions",
        |team| json!({ "endpoint": team.push_endpoint }),
    ),
    route("GET", "/teams/{team}/nodes"),
    route("POST", "/teams/{team}/nodes/enrolment"),
    route("DELETE", "/teams/{team}/nodes/{name}"),
    route("GET", "/teams/{team}/nodes/{name}/dirs"),
    with_body(
        "POST",
        "/teams/{team}/nodes/{name}/update",
        |_| json!({ "force": true }),
    ),
    route("GET", "/teams/{team}/sessions"),
    with_body("POST", "/teams/{team}/sessions", |team| {
        json!({
            "node": team.node,
            "source": { "dir": { "path": "/work" } },
            "mcp_servers": [team.mcp_name],
        })
    }),
    route("GET", "/teams/{team}/sessions/{id}"),
    with_body(
        "PATCH",
        "/teams/{team}/sessions/{id}",
        |_| json!({ "permission": "read_only" }),
    ),
    route("DELETE", "/teams/{team}/sessions/{id}"),
    with_body(
        "POST",
        "/teams/{team}/sessions/{id}/messages",
        |_| json!({ "content": "hello" }),
    ),
    route("POST", "/teams/{team}/sessions/{id}/reject"),
    route("POST", "/teams/{team}/sessions/{id}/fork"),
    route("POST", "/teams/{team}/sessions/{id}/clear"),
    route("POST", "/teams/{team}/sessions/{id}/interrupt"),
    route("GET", "/teams/{team}/sessions/{id}/model-calls"),
    route("GET", "/teams/{team}/sessions/{id}/events"),
    Route {
        query: "?before=1000",
        ..route("GET", "/teams/{team}/sessions/{id}/events/history")
    },
    route("GET", "/teams/{team}/sessions/{id}/crew"),
    route("GET", "/teams/{team}/sessions/{id}/crew/stream"),
    route("GET", "/teams/{team}/trees"),
    route("PUT", "/teams/{team}/reader"),
    route("GET", "/teams/{team}/reader/since"),
    route("GET", "/teams/{team}/sessions/{id}/decisions"),
    with_body(
        "PATCH",
        "/teams/{team}/decisions/{id}",
        |_| json!({ "state": "kept" }),
    ),
    with_body(
        "POST",
        "/teams/{team}/decisions/{id}/change",
        |_| json!({ "instruction": "change it" }),
    ),
    with_body(
        "POST",
        "/teams/{team}/decisions/{id}/messages",
        |_| json!({ "content": "why?" }),
    ),
    route("GET", "/teams/{team}/sessions/{id}/changes"),
    Route {
        query: "?path=a.txt",
        ..route("GET", "/teams/{team}/sessions/{id}/changes/diff")
    },
    with_body(
        "POST",
        "/teams/{team}/sessions/{id}/changes/messages",
        |_| json!({ "path": "a.txt", "content": "look here" }),
    ),
    route("GET", "/teams/{team}/sessions/{id}/pull-request"),
    with_body(
        "POST",
        "/teams/{team}/sessions/{id}/pull-request",
        |_| json!({ "title": "t", "body": "b" }),
    ),
    route("POST", "/teams/{team}/sessions/{id}/push"),
    route("GET", "/teams/{team}/skills/repos"),
    with_body(
        "POST",
        "/teams/{team}/skills/repos",
        |_| json!({ "repo": "new-owner/new-skills" }),
    ),
    with_body(
        "PATCH",
        "/teams/{team}/skills/repos/{repo}",
        |_| json!({ "enabled": false }),
    ),
    route("DELETE", "/teams/{team}/skills/repos/{repo}"),
    route("POST", "/teams/{team}/skills/repos/{repo}/update"),
    route("GET", "/teams/{team}/mcp/servers"),
    with_body(
        "POST",
        "/teams/{team}/mcp/servers",
        |_| json!({ "name": "new-mcp", "url": "http://127.0.0.1:1/mcp", "auth": "none" }),
    ),
    with_body(
        "PATCH",
        "/teams/{team}/mcp/servers/{name}",
        |_| json!({ "enabled": false }),
    ),
    route("DELETE", "/teams/{team}/mcp/servers/{name}"),
    route("POST", "/teams/{team}/mcp/servers/{name}/authorize"),
    route("POST", "/teams/{team}/mcp/servers/{name}/retry"),
    route("GET", "/teams/{team}/secrets"),
    with_body(
        "PUT",
        "/teams/{team}/secrets/{name}",
        |_| json!({ "value": "a-new-secret-value-of-some-length" }),
    ),
    route("DELETE", "/teams/{team}/secrets/{name}"),
    route("GET", "/teams/{team}/connections"),
    with_body(
        "PUT",
        "/teams/{team}/connections/{name}",
        |_| json!({ "kind": "openai", "base_url": "", "label": "New", "key": "sk-a-new-key-of-some-length" }),
    ),
    route("DELETE", "/teams/{team}/connections/{name}"),
    route("GET", "/teams/{team}/models"),
    with_body(
        "PUT",
        "/teams/{team}/models/{slot}",
        |team| json!({ "connection": team.connection_name, "model_name": "gpt-new" }),
    ),
    route("DELETE", "/teams/{team}/models/{slot}"),
    route("GET", "/teams/{team}/personas"),
    route("GET", "/teams/{team}/templates"),
    route("GET", "/teams/{team}/templates/{name}"),
    with_body(
        "PUT",
        "/teams/{team}/templates/{name}",
        |_| json!({ "description": "New", "isolation": "container", "main_tf": "# new" }),
    ),
    route("DELETE", "/teams/{team}/templates/{name}"),
    route("POST", "/teams/{team}/templates/{name}/trials"),
    route("GET", "/teams/{team}/templates/{name}/trials"),
    route("GET", "/teams/{team}/sessions/{id}/sandboxes"),
    route("DELETE", "/teams/{team}/sessions/{id}/sandboxes/{sandbox}"),
    route("GET", "/teams/{team}/sessions/{id}/place"),
    route("GET", "/teams/{team}/api-tokens"),
    with_body(
        "POST",
        "/teams/{team}/api-tokens",
        |_| json!({ "name": "New" }),
    ),
    route("DELETE", "/teams/{team}/api-tokens/{id}"),
    route("GET", "/push/key"),
    route("GET", "/me"),
    Route {
        signed_out: SignedOut::Served,
        ..route("GET", "/auth/providers")
    },
    Route {
        signed_out: SignedOut::Served,
        ..route("GET", "/auth/start/{provider}")
    },
    Route {
        query: "?code=c&state=s",
        signed_out: SignedOut::Served,
        ..route("GET", "/auth/callback/{provider}")
    },
    Route {
        signed_out: SignedOut::Served,
        ..route("GET", "/invitations/{code}")
    },
    Route {
        signed_out: SignedOut::Served,
        ..route("GET", "/schema.json")
    },
    Route {
        signed_out: SignedOut::Served,
        ..route("POST", "/auth/signout")
    },
];

/// One user's personal team and one of everything it keeps. Every value
/// carries the team's `tag`, so a value of one team never occurs inside a
/// value of the other.
struct Team {
    id: &'static str,
    user: &'static str,
    token: &'static str,
    session: String,
    node: String,
    secret_name: String,
    secret_value: String,
    connection_name: String,
    connection_key: String,
    model_name: String,
    template_name: String,
    api_token_name: String,
    api_token_id: String,
    decision_id: i64,
    decision_title: String,
    mcp_name: String,
    mcp_url: String,
    mcp_token: String,
    skill_repo: String,
    push_endpoint: String,
    message: String,
    event_text: String,
}

impl Team {
    fn new(id: &'static str, user: &'static str, token: &'static str, tag: &str) -> Self {
        Self {
            id,
            user,
            token,
            session: format!("session-{tag}"),
            node: format!("node-{tag}"),
            secret_name: format!("SECRET_{}", tag.to_uppercase()),
            secret_value: format!("secret-value-of-{tag}-0123456789"),
            connection_name: format!("connection-{tag}"),
            connection_key: format!("sk-connection-key-of-{tag}-0123456789"),
            model_name: format!("model-name-of-{tag}"),
            template_name: format!("template-{tag}"),
            api_token_name: format!("api-token-of-{tag}"),
            api_token_id: String::new(),
            decision_id: 0,
            decision_title: format!("Decision of {tag}"),
            mcp_name: format!("mcp-{tag}"),
            mcp_url: format!("http://127.0.0.1:1/mcp-{tag}"),
            mcp_token: format!("mcp-token-of-{tag}-0123456789"),
            skill_repo: format!("owner-{tag}/skills-{tag}"),
            push_endpoint: format!("https://push.example/endpoint-{tag}"),
            message: format!("message of {tag}"),
            event_text: format!("event of {tag}"),
        }
    }

    fn cookie(&self) -> String {
        format!("{SESSION_COOKIE}={}", self.token)
    }

    /// The ids and values no other team may read.
    fn values(&self) -> Vec<String> {
        vec![
            self.id.to_string(),
            self.user.to_string(),
            self.session.clone(),
            self.node.clone(),
            self.secret_name.clone(),
            self.secret_value.clone(),
            self.connection_name.clone(),
            self.connection_key.clone(),
            self.model_name.clone(),
            self.template_name.clone(),
            self.api_token_name.clone(),
            self.decision_title.clone(),
            self.mcp_name.clone(),
            self.mcp_url.clone(),
            self.mcp_token.clone(),
            self.skill_repo.clone(),
            self.push_endpoint.clone(),
            self.message.clone(),
            self.event_text.clone(),
        ]
    }

    /// Writes one of everything through the team's store, and enrols the
    /// team's node.
    async fn write(&mut self, store: &TeamStore, directory: &Directory) {
        store
            .create_session(&session(&self.session, &self.node), self.user)
            .await
            .unwrap();
        store
            .append_message(
                &self.session,
                Role::User,
                &Block::Text {
                    text: self.message.clone(),
                },
            )
            .await
            .unwrap();
        store
            .append_event(
                &self.session,
                &Event::Error {
                    at_ms: None,
                    code: "test".into(),
                    text: self.event_text.clone(),
                },
            )
            .await
            .unwrap();
        self.decision_id = store
            .record_decision(
                &self.session,
                &NewDecision {
                    title: self.decision_title.clone(),
                    why: "because".into(),
                    options_considered: Vec::new(),
                    files: Vec::new(),
                    made: DecisionMade::Alone,
                },
                "no-call",
            )
            .await
            .unwrap()
            .id;
        store
            .set_secret(&self.secret_name, &self.secret_value, 0)
            .await
            .unwrap();
        store
            .set_connection(
                &self.connection_name,
                &ConnectionFields {
                    kind: "openai",
                    base_url: "",
                    label: "Main",
                    key: Some(&self.connection_key),
                },
                self.user,
                0,
            )
            .await
            .unwrap();
        store
            .set_team_model(&TeamModel {
                slot: "test-model".into(),
                connection: self.connection_name.clone(),
                model_name: self.model_name.clone(),
                price_input_per_mtok: None,
                price_output_per_mtok: None,
                max_output_tokens: None,
                thinking_budget_tokens: None,
                reasoning_effort: None,
                updated_by: self.user.to_string(),
                updated_at_secs: 0,
            })
            .await
            .unwrap();
        store
            .save_template(
                &self.template_name,
                &TemplateFields {
                    description: "A container",
                    isolation: Isolation::Container,
                    labels: &[],
                    main_tf: "# module",
                },
                self.user,
                0,
            )
            .await
            .unwrap();
        let CreatedApiToken::Created { info, .. } = directory
            .create_api_token(
                &TeamId::trusted(self.id.to_string()).unwrap(),
                self.user,
                &self.api_token_name,
                0,
                i64::MAX,
            )
            .await
            .unwrap()
        else {
            panic!("the team's API token must be made");
        };
        self.api_token_id = info.id;
        store
            .insert_skill_repo(&self.skill_repo, "github.com", None)
            .await
            .unwrap();
        store
            .insert_mcp_server(&McpServerSecret {
                name: self.mcp_name.clone(),
                url: self.mcp_url.clone(),
                enabled: true,
                auth: McpAuth::Bearer,
                bearer_token: Some(self.mcp_token.clone()),
                oauth_client_id: None,
                oauth_client_secret: None,
                oauth_access_token: None,
                oauth_refresh_token: None,
                oauth_expires_at_secs: None,
                oauth_scope: None,
                added_at_secs: 0,
                updated_at_secs: None,
                last_error: None,
            })
            .await
            .unwrap();
        store
            .add_push_subscription(
                self.user,
                &PushSubscription {
                    endpoint: self.push_endpoint.clone(),
                    p256dh: "p256dh".into(),
                    auth: "auth".into(),
                    origin: "https://bosun.example".into(),
                },
            )
            .await
            .unwrap();
        store.set_reader_seen_at_ms(self.user, 1_000).await.unwrap();
        enrol_test_node(directory.pool(), self.id, &self.node).await;
    }
}

fn test_model() -> ModelSlot {
    ModelSlot {
        description: String::new(),
        max_output_tokens: None,
        thinking_budget_tokens: None,
    }
}

fn coder() -> PersonaConfig {
    PersonaConfig {
        model: "test-model".into(),
        permission: Permission::ReadWrite,
        allowed_tools: "*".into(),
        description: String::new(),
        system_prompt: None,
    }
}

fn session(id: &str, node: &str) -> Session {
    Session {
        id: id.to_string(),
        node: node.to_string(),
        repo_url: None,
        git_ref: None,
        dir: "/work".into(),
        model: "test-model".into(),
        persona: None,
        parent_id: None,
        owner_id: id.to_string(),
        permission: Permission::ReadWrite,
        allowed_tools: "*".into(),
        mcp_servers: String::new(),
        state: SessionState::WaitingForInput,
        interrupt_cause: None,
        created_at_secs: 1_700_000_000,
        prompt: None,
        summary: None,
    }
}

/// `path` below `/api/v1`, in the team `path_team`, naming the resources of
/// `ids`.
fn fill(path: &str, path_team: &Team, ids: &Team) -> String {
    let repo = ids.skill_repo.replace('/', "%2F");
    let filled = path
        .replace("{team}", path_team.id)
        .replace("/sessions/{id}", &format!("/sessions/{}", ids.session))
        .replace(
            "/decisions/{id}",
            &format!("/decisions/{}", ids.decision_id),
        )
        .replace("/nodes/{name}", &format!("/nodes/{}", ids.node))
        .replace(
            "/mcp/servers/{name}",
            &format!("/mcp/servers/{}", ids.mcp_name),
        )
        .replace("/secrets/{name}", &format!("/secrets/{}", ids.secret_name))
        .replace("/skills/repos/{repo}", &format!("/skills/repos/{repo}"))
        .replace(
            "/connections/{name}",
            &format!("/connections/{}", ids.connection_name),
        )
        .replace("/models/{slot}", "/models/test-model")
        .replace(
            "/api-tokens/{id}",
            &format!("/api-tokens/{}", ids.api_token_id),
        )
        .replace(
            "/templates/{name}",
            &format!("/templates/{}", ids.template_name),
        )
        .replace("{sandbox}", "sb-none")
        .replace("/auth/start/{provider}", "/auth/start/corp")
        .replace("/auth/callback/{provider}", "/auth/callback/corp")
        .replace("/invitations/{code}", "/invitations/no-such-code");
    assert!(
        !filled.contains('{'),
        "{path} has a parameter fill does not know"
    );
    filled
}

/// The status and body of a request. A stream is read for a short time
/// only, which is enough to see its first frames.
async fn call(
    addr: SocketAddr,
    route: &Route,
    path: &str,
    cookie: Option<&str>,
    body: &Value,
) -> (StatusCode, String) {
    let url = format!("http://{addr}/api/v1{path}{}", route.query);
    let method: Method = route.method.parse().unwrap();
    let mut request = reqwest::Client::new().request(method, url);
    if let Some(cookie) = cookie {
        request = request.header(reqwest::header::COOKIE, cookie);
    }
    if !body.is_null() {
        request = request.json(body);
    }
    let mut response = request.send().await.unwrap();
    let status = response.status();
    let mut text = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(300);
    while let Ok(Ok(Some(chunk))) = tokio::time::timeout_at(deadline, response.chunk()).await {
        text.extend_from_slice(&chunk);
    }
    (status, String::from_utf8_lossy(&text).into_owned())
}

fn error_code(body: &str) -> Option<String> {
    let body: Value = serde_json::from_str(body).ok()?;
    body["error"]["code"].as_str().map(str::to_string)
}

/// Team A's values in `answer` that the request did not send itself. An
/// answer may repeat what its request sent, such as a path in an error.
fn leaks(team_a: &Team, sent: &str, answer: &str) -> Vec<String> {
    team_a
        .values()
        .into_iter()
        .filter(|value| answer.contains(value.as_str()) && !sent.contains(value.as_str()))
        .collect()
}

/// Everything team A keeps, to compare before and after team B's calls.
async fn snapshot(store: &TeamStore, directory: &Directory, team: &Team) -> String {
    format!(
        "{:?}\n{:?}\n{:?}\n{:?}\n{:?}\n{:?}\n{:?}\n{:?}\n{:?}\n{:?}\n{:?}\n{:?}\n{:?}\n{:?}",
        store.list_sessions().await.unwrap(),
        store.messages(&team.session, true).await.unwrap(),
        store.events_after(&team.session, 0).await.unwrap(),
        store.reader_seen_at_ms(team.user).await.unwrap(),
        store.get_decision(team.decision_id).await.unwrap(),
        store.list_secrets().await.unwrap(),
        store.secret_value(&team.secret_name).await.unwrap(),
        store.list_connections().await.unwrap(),
        store
            .connection(&team.connection_name)
            .await
            .unwrap()
            .map(|connection| connection.key),
        store.list_team_models().await.unwrap(),
        store.list_skill_repos().await.unwrap(),
        store.list_mcp_servers().await.unwrap(),
        store.push_subscriptions().await.unwrap(),
        directory.team_nodes(store.team_id()).await.unwrap(),
    )
}

/// A control plane on a fresh database, with two signed-in users whose
/// personal teams each keep one of everything, and each team's node polling.
struct TwoTeams {
    addr: SocketAddr,
    state: Arc<AppState>,
    store_a: TeamStore,
    store_b: TeamStore,
    a: Team,
    b: Team,
    /// What each node was sent, by team id.
    commands: Arc<Mutex<HashMap<&'static str, Vec<Value>>>>,
    _database: TestStore,
}

impl TwoTeams {
    async fn new() -> Self {
        let database = test_store().await;
        let pool = database.database.pool.clone();
        let directory = Directory::new(pool.clone());
        let mut a = Team::new(TEST_TEAM, TEST_USER, "token-a", "alpha");
        let mut b = Team::new("team-b", "user-2", "token-b", "bravo");
        let store_b = TeamStore::for_team(
            pool.clone(),
            &test_master_key(),
            TeamId::trusted(b.id.to_string()).unwrap(),
        );
        for team in [&a, &b] {
            signed_in_user(&pool, team.user, team.id, team.token).await;
        }
        a.write(&database.store, &directory).await;
        b.write(&store_b, &directory).await;

        let state = Arc::new(AppState {
            registry: Arc::new(NodeRegistry::new(Duration::from_secs(30))),
            commands: Arc::new(CommandQueue::new(Duration::from_secs(30))),
            tunnels: Arc::new(TunnelRegistry::new()),
            directory,
            master_key: test_master_key(),
            github: GitHubClient::new("http://127.0.0.1:1", "http://127.0.0.1:1", None),
            loops: Arc::new(AgentRegistry::new(
                Models::new(
                    HashMap::from([("test-model".to_string(), test_model())]),
                    bosun_agent::model_url::TeamHttp::new(false).unwrap(),
                ),
                HashMap::new(),
            )),
            personas: HashMap::from([("coder".to_string(), coder())]),
            default_persona: Some("coder".to_string()),
            oauth_redirect_uri: None,
            cors_origins: Vec::new(),
            parked_after_days: 3,
            identity_providers: bosun_control::identity::IdentityProviders::default(),
            sign_in: bosun_control::sign_in::SignIn::default(),
            mcp: Arc::new(bosun_control::mcp_manager::McpManagers::new(
                bosun_control::mcp_oauth::McpOAuthContext::new(reqwest::Client::new(), None),
                reqwest::Client::new(),
            )),
            mcp_oauth: bosun_control::mcp_oauth::McpOAuthContext::new(reqwest::Client::new(), None),
        });
        let app = router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let two = Self {
            addr,
            state,
            store_a: database.store.clone(),
            store_b,
            a,
            b,
            commands: Arc::new(Mutex::new(HashMap::new())),
            _database: database,
        };
        for team in [&two.a, &two.b] {
            two.poll_as_node(team);
        }
        for team in [&two.a, &two.b] {
            let team_id = TeamId::trusted(team.id.to_string()).unwrap();
            let node = team.node.clone();
            let registry = two.state.registry.clone();
            wait_for("the node to poll", || {
                let registry = registry.clone();
                let team_id = team_id.clone();
                let node = node.clone();
                async move {
                    registry
                        .node(&team_id, &node, std::time::SystemTime::now())
                        .is_some()
                }
            })
            .await;
        }
        two
    }

    /// Polls as `team`'s node until the test ends, and keeps each command
    /// it is sent.
    fn poll_as_node(&self, team: &Team) {
        let addr = self.addr;
        let id = team.id;
        let node = team.node.clone();
        let token = format!("node-token-{id}-{node}");
        let commands = self.commands.clone();
        tokio::spawn(async move {
            let client = reqwest::Client::new();
            loop {
                let Ok(response) = client
                    .post(format!("http://{addr}/node/v1/poll"))
                    .bearer_auth(&token)
                    .json(&json!({ "node_name": node, "status": "up", "result": null }))
                    .send()
                    .await
                else {
                    return;
                };
                let Ok(body) = response.json::<Value>().await else {
                    return;
                };
                if !body["command"].is_null() {
                    commands
                        .lock()
                        .unwrap()
                        .entry(id)
                        .or_default()
                        .push(body["command"].clone());
                }
            }
        });
    }
}

/// What a team route answers when it names team A's resources in team B,
/// or None when its path names none of them.
fn answer_on_other_teams_ids(route: &Route) -> Option<(StatusCode, Option<&'static str>)> {
    let not_found = |code| Some((StatusCode::NOT_FOUND, Some(code)));
    let path = route.path;
    match (route.method, path) {
        // A stop answers a session the team does not have as one already
        // stopped.
        ("DELETE", "/teams/{team}/sessions/{id}") => Some((StatusCode::NO_CONTENT, None)),
        // These routes ask the registry, which cannot tell a node the team
        // does not have from one that is down.
        ("GET", "/teams/{team}/nodes/{name}/dirs")
        | ("POST", "/teams/{team}/nodes/{name}/update") => {
            Some((StatusCode::BAD_REQUEST, Some("node_not_up")))
        }
        // A secret is set and removed by name: the PUT creates team B's own
        // secret of that name, and the DELETE removes it again. The snapshot
        // shows team A's secret is unchanged.
        ("PUT", "/teams/{team}/secrets/{name}") => Some((StatusCode::OK, None)),
        ("DELETE", "/teams/{team}/secrets/{name}") => Some((StatusCode::NO_CONTENT, None)),
        // A connection is set and removed by name in the same way: team B
        // makes and removes its own connection of that name, with its own key.
        ("PUT", "/teams/{team}/connections/{name}") => Some((StatusCode::OK, None)),
        ("DELETE", "/teams/{team}/connections/{name}") => Some((StatusCode::NO_CONTENT, None)),
        // A slot is the operator's, not one team's id. The body names team
        // A's connection, which team B does not have; the DELETE removes
        // team B's own team model for the slot.
        ("PUT", "/teams/{team}/models/{slot}") => not_found("connection_not_found"),
        ("DELETE", "/teams/{team}/models/{slot}") => Some((StatusCode::NO_CONTENT, None)),
        // The caller's own subscription with that endpoint is removed, if it
        // has one. The snapshot shows team A's subscription stays.
        ("DELETE", "/teams/{team}/push/subscriptions") => Some((StatusCode::NO_CONTENT, None)),
        // The body names team A's node.
        ("POST", "/teams/{team}/sessions") => not_found("node_not_found"),
        _ if path.contains("/sessions/{id}") => not_found("session_not_found"),
        _ if path.contains("/decisions/{id}") => not_found("decision_not_found"),
        _ if path.contains("/nodes/{name}") => not_found("node_not_found"),
        _ if path.contains("/mcp/servers/{name}") => not_found("mcp_server_not_found"),
        _ if path.contains("/skills/repos/{repo}") => not_found("repo_not_found"),
        // The other routes name nothing of team A's in their paths. Their
        // answers are checked for team A's values only.
        _ => None,
    }
}

/// The routes that need the `Admin` extractor. A member who is not an admin
/// is refused each one with `forbidden`. Add every route whose handler takes
/// `Admin`.
const ADMIN_ROUTES: &[(&str, &str)] = &[
    ("POST", "/teams/{team}/nodes/enrolment"),
    ("DELETE", "/teams/{team}/nodes/{name}"),
    ("PUT", "/teams/{team}/connections/{name}"),
    ("DELETE", "/teams/{team}/connections/{name}"),
    ("PUT", "/teams/{team}/models/{slot}"),
    ("DELETE", "/teams/{team}/models/{slot}"),
    ("PUT", "/teams/{team}/templates/{name}"),
    ("DELETE", "/teams/{team}/templates/{name}"),
    ("POST", "/teams/{team}/templates/{name}/trials"),
];

/// The routes that read a team's model setup. Every member may call them,
/// and no answer carries a key.
const MODEL_SETUP_READS: &[&str] = &[
    "/teams/{team}/connections",
    "/teams/{team}/models",
    "/teams/{team}/personas",
];

fn listed_route(method: &str, path: &str) -> &'static Route {
    ROUTES
        .iter()
        .find(|route| route.method == method && route.path == path)
        .unwrap_or_else(|| panic!("{method} {path} is not in ROUTES"))
}

#[test]
fn every_route_the_router_serves_is_listed() {
    let served: BTreeSet<(String, String)> = client_routes()
        .into_iter()
        .map(|(method, path)| (method.to_string(), path))
        .collect();
    let listed: BTreeSet<(String, String)> = ROUTES
        .iter()
        .map(|route| (route.method.to_string(), route.path.to_string()))
        .collect();
    assert_eq!(listed.len(), ROUTES.len(), "a route is listed twice");
    let missing: Vec<_> = served.difference(&listed).collect();
    let stale: Vec<_> = listed.difference(&served).collect();
    assert!(
        missing.is_empty(),
        "add these routes to ROUTES: {missing:?}"
    );
    assert!(stale.is_empty(), "the router serves none of: {stale:?}");
}

#[tokio::test]
async fn no_route_gives_one_team_another_teams_data() {
    let two = TwoTeams::new().await;
    let (a, b) = (&two.a, &two.b);
    let directory = &two.state.directory;
    let before = snapshot(&two.store_a, directory, a).await;
    let cookie_b = b.cookie();

    // Team B names team A's MCP server with its own node: the server is
    // checked before the node is sent anything.
    let response = reqwest::Client::new()
        .post(format!(
            "http://{}/api/v1/teams/{}/sessions",
            two.addr, b.id
        ))
        .header(reqwest::header::COOKIE, &cookie_b)
        .json(&json!({
            "node": b.node,
            "source": { "dir": { "path": "/work" } },
            "mcp_servers": [a.mcp_name],
        }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let answer = response.text().await.unwrap();
    assert_eq!(
        (status, error_code(&answer).as_deref()),
        (StatusCode::BAD_REQUEST, Some("mcp_server_unavailable")),
        "{answer}"
    );

    for route in ROUTES {
        let name = format!("{} {}", route.method, route.path);
        let team_route = route.path.starts_with("/teams/");

        // No sign-in.
        let path = fill(route.path, a, a);
        let body = (route.body)(a);
        let (status, answer) = call(two.addr, route, &path, None, &body).await;
        let code = error_code(&answer);
        assert!(
            !matches!(code.as_deref(), Some("not_found" | "method_not_allowed")),
            "{name}: the router does not serve it"
        );
        if route.signed_out == SignedOut::Refused {
            assert_eq!(
                (status, code.as_deref()),
                (StatusCode::UNAUTHORIZED, Some("unauthenticated")),
                "{name} with no sign-in"
            );
        }
        let sent = format!("{} {body}", path.replace("%2F", "/"));
        assert_eq!(
            leaks(a, &sent, &answer),
            Vec::<String>::new(),
            "{name} with no sign-in"
        );

        // User B, in team A, on team A's ids.
        let (status, answer) = call(two.addr, route, &path, Some(&cookie_b), &body).await;
        if team_route {
            assert_eq!(
                (status, error_code(&answer).as_deref()),
                (StatusCode::NOT_FOUND, Some("team_not_found")),
                "{name} as user B in team A"
            );
        }
        assert_eq!(
            leaks(a, &sent, &answer),
            Vec::<String>::new(),
            "{name} as user B in team A"
        );
        if !team_route {
            continue;
        }

        // User B, in team B, on team A's ids.
        let path = fill(route.path, b, a);
        let (status, answer) = call(two.addr, route, &path, Some(&cookie_b), &body).await;
        let sent = format!("{} {body}", path.replace("%2F", "/"));
        if let Some(expected) = answer_on_other_teams_ids(route) {
            assert_eq!(
                (status, error_code(&answer).as_deref()),
                expected,
                "{name} as user B in team B on team A's ids"
            );
        }
        assert_eq!(
            leaks(a, &sent, &answer),
            Vec::<String>::new(),
            "{name} as user B in team B on team A's ids: {status} {answer}"
        );
    }

    assert_eq!(
        snapshot(&two.store_a, directory, a).await,
        before,
        "team B's calls changed nothing of team A's"
    );
    let sessions_b = format!("{:?}", two.store_b.list_sessions().await.unwrap());
    assert_eq!(
        leaks(a, "", &sessions_b),
        Vec::<String>::new(),
        "team B made no session that names team A's values"
    );
    let commands = two.commands.lock().unwrap();
    assert_eq!(
        commands.get(a.id),
        None,
        "team B's calls sent team A's node nothing"
    );
    for command in commands.get(b.id).into_iter().flatten() {
        assert_eq!(
            leaks(a, "", &command.to_string()),
            Vec::<String>::new(),
            "team B's node got team A's work: {command}"
        );
    }
}

#[tokio::test]
async fn a_member_who_is_not_an_admin_reads_the_model_setup_but_changes_nothing() {
    let two = TwoTeams::new().await;
    let (a, b) = (&two.a, &two.b);
    let directory = &two.state.directory;
    directory
        .pool()
        .get()
        .await
        .unwrap()
        .execute(
            "INSERT INTO members (team_id, user_id, role) VALUES ($1, $2, 'member')",
            &[&a.id, &b.user],
        )
        .await
        .unwrap();
    let before = snapshot(&two.store_a, directory, a).await;
    let cookie_b = b.cookie();

    for (method, path) in ADMIN_ROUTES {
        let route = listed_route(method, path);
        let path = fill(route.path, a, a);
        let body = (route.body)(a);
        let (status, answer) = call(two.addr, route, &path, Some(&cookie_b), &body).await;
        assert_eq!(
            (status, error_code(&answer).as_deref()),
            (StatusCode::FORBIDDEN, Some("forbidden")),
            "{method} {} as a member of team A who is not an admin",
            route.path
        );
    }

    for path in MODEL_SETUP_READS {
        let route = listed_route("GET", path);
        let path = fill(route.path, a, a);
        let (status, answer) = call(two.addr, route, &path, Some(&cookie_b), &Value::Null).await;
        assert_eq!(status, StatusCode::OK, "GET {path}: {answer}");
        assert!(
            !answer.contains(a.connection_key.as_str()),
            "GET {path} answered a key: {answer}"
        );
    }
    let (_, connections) = call(
        two.addr,
        listed_route("GET", "/teams/{team}/connections"),
        &fill("/teams/{team}/connections", a, a),
        Some(&cookie_b),
        &Value::Null,
    )
    .await;
    assert!(
        connections.contains(&a.connection_name),
        "a member reads the team's connections: {connections}"
    );

    assert_eq!(
        snapshot(&two.store_a, directory, a).await,
        before,
        "a member who is not an admin changed nothing of team A's"
    );
}
