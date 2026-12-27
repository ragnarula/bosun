//! Per-session agent loops and their live delta broadcasts. The registry is
//! the control-plane handle on every running loop: it starts and stops loops
//! and forwards events from the session API.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::RwLock;

use bosun_agent::adapters::Models;
use bosun_agent::agent_loop::CONTEXT_WINDOW_TOKENS;
use bosun_agent::agent_loop::ChildSpawner;
use bosun_agent::agent_loop::DeltaSink;
use bosun_agent::agent_loop::LoopDeps;
use bosun_agent::agent_loop::LoopEvent;
use bosun_agent::agent_loop::LoopHandle;
use bosun_agent::agent_loop::LoopMailbox;
use bosun_agent::agent_loop::McpConnections;
use bosun_agent::agent_loop::SUMMARY_IDLE_BEFORE;
use bosun_agent::agent_loop::SandboxProvisioner;
use bosun_agent::agent_loop::spawn_loop;
use bosun_common::config::PersonaConfig;
use bosun_store::team_store::TeamId;
use bosun_store::team_store::TeamStore;
use futures_util::Stream;
use futures_util::stream;
use tokio::sync::broadcast;
use tracing::debug;

use crate::commands::CommandQueue;
use crate::git_state_cache::GitStateCache;
use crate::mcp_manager::McpManagers;
use crate::registry::NodeRegistry;
use crate::sandboxes::TemplateProvisioner;
use crate::spawn::ChildSessionSpawner;
use crate::tools::TunnelToolExecutor;
use crate::tunnel::TunnelRegistry;

/// Subscribers fall this far behind a live delta stream before broadcast
/// drops the oldest deltas instead of blocking the loop.
const LIVE_CHANNEL_CAPACITY: usize = 512;

/// Values kept per session of each team. A session id is unique only within
/// its team, so every lookup names the team.
type PerSession<T> = HashMap<TeamId, HashMap<String, T>>;

fn get<'a, T>(map: &'a PerSession<T>, team: &TeamId, session_id: &str) -> Option<&'a T> {
    map.get(team)?.get(session_id)
}

fn remove<T>(map: &mut PerSession<T>, team: &TeamId, session_id: &str) -> Option<T> {
    let sessions = map.get_mut(team)?;
    let removed = sessions.remove(session_id);
    if sessions.is_empty() {
        map.remove(team);
    }
    removed
}

/// The running loop handle and live-delta broadcast channel per session of
/// each team.
pub struct AgentRegistry {
    loops: RwLock<PerSession<LoopHandle>>,
    live: RwLock<PerSession<broadcast::Sender<String>>>,
    /// The configured models. A loop builds each call's provider from here
    /// with its team's key.
    pub models: Models,
    /// Configured personas, keyed by persona name. The loop resolves the
    /// `spawn` tool's persona from here.
    pub personas: HashMap<String, PersonaConfig>,
    /// The machinery that spawns child sessions for the loops, attached once
    /// the registry exists (it holds a weak reference back to it). None
    /// disables the `spawn` tool.
    spawner: RwLock<Option<Arc<dyn ChildSpawner>>>,
    /// The sandbox provisioner, attached at boot. None disables the
    /// `provision` tool and leaves provisioners without jobs.
    provisioner: RwLock<Option<Arc<TemplateProvisioner>>>,
    /// The control plane's MCP connections of every team. Set at boot; None
    /// leaves every session with the canonical tools only.
    pub mcp: Option<Arc<McpManagers>>,
    /// The control plane's `nudge` setting, handed to every loop this
    /// registry starts. Set from the config at boot; `new` leaves it on, the
    /// default an absent config field gets.
    pub nudge: bool,
    /// The newest `git_state` read of each working copy. The loops' tool
    /// calls mark it stale, and the Edits routes answer from it.
    pub git_states: Arc<GitStateCache>,
}

impl AgentRegistry {
    pub fn new(models: Models, personas: HashMap<String, PersonaConfig>) -> Self {
        Self {
            loops: RwLock::new(HashMap::new()),
            live: RwLock::new(HashMap::new()),
            models,
            personas,
            spawner: RwLock::new(None),
            provisioner: RwLock::new(None),
            mcp: None,
            nudge: true,
            git_states: Arc::default(),
        }
    }

    /// Attaches the child-session spawner: the registry is the only component
    /// that starts loops, so the spawner must reach it, and the registry owns
    /// the spawner, so the link is a weak reference. Called once at startup
    /// before any loop runs.
    pub fn attach_child_spawner(
        self: &Arc<Self>,
        nodes: Arc<NodeRegistry>,
        commands: Arc<CommandQueue>,
        tunnels: Arc<TunnelRegistry>,
    ) {
        *self.spawner.write().unwrap() = Some(Arc::new(ChildSessionSpawner {
            registry: Arc::downgrade(self),
            nodes,
            commands,
            tunnels,
        }));
    }

    /// Attaches the sandbox provisioner. Called once at startup before any
    /// loop runs.
    pub fn attach_provisioner(&self, provisioner: TemplateProvisioner) {
        *self.provisioner.write().unwrap() = Some(Arc::new(provisioner));
    }

    /// The sandbox provisioner, when one is attached.
    pub fn provisioner(&self) -> Option<Arc<TemplateProvisioner>> {
        self.provisioner.read().unwrap().clone()
    }

    /// Starts one loop task for the session of the store's team and
    /// publishes a live-delta channel for it. Replacing an existing loop
    /// drops the old handle. The loop receives this registry as its mailbox
    /// for its own team, so a child session can wake its parent and a parent
    /// can wake a child it messages.
    pub fn start(
        self: &Arc<Self>,
        session_id: &str,
        store: TeamStore,
        tunnels: Arc<TunnelRegistry>,
        model_name: &str,
    ) {
        let team = store.team_id().clone();
        let (sender, _receiver) = broadcast::channel::<String>(LIVE_CHANNEL_CAPACITY);
        self.live
            .write()
            .unwrap()
            .entry(team.clone())
            .or_default()
            .insert(session_id.to_string(), sender.clone());
        let tool_store = store.clone();
        let mcp = self
            .mcp
            .as_ref()
            .map(|mcp| Arc::new(mcp.for_team(&store)) as Arc<dyn McpConnections>);
        let deps = LoopDeps {
            store,
            models: self.models.clone(),
            tools: Arc::new(TunnelToolExecutor {
                tunnels,
                store: tool_store,
                git_states: self.git_states.clone(),
            }),
            delta_sink: Arc::new(LiveSink { tx: sender }),
            compact_at_input_tokens: CONTEXT_WINDOW_TOKENS,
            summary_idle_before: SUMMARY_IDLE_BEFORE,
            personas: self.personas.clone(),
            spawner: self.spawner.read().unwrap().clone(),
            mailbox: Some(self.mailbox(&team)),
            mcp,
            provisioner: self
                .provisioner()
                .map(|provisioner| provisioner as Arc<dyn SandboxProvisioner>),
            nudge: self.nudge,
        };
        let handle = spawn_loop(session_id.to_string(), Arc::new(deps));
        self.loops
            .write()
            .unwrap()
            .entry(team.clone())
            .or_default()
            .insert(session_id.to_string(), handle);
        debug!(
            msg = "agent loop started",
            team_id = %team.as_str(),
            session_id = %session_id,
            model = %model_name
        );
    }

    /// The mailbox of one team's loops.
    pub fn mailbox(self: &Arc<Self>, team: &TeamId) -> Arc<dyn LoopMailbox> {
        Arc::new(TeamMailbox {
            registry: self.clone(),
            team: team.clone(),
        })
    }

    pub fn send(&self, team: &TeamId, session_id: &str, event: LoopEvent) {
        if let Some(handle) = get(&self.loops.read().unwrap(), team, session_id) {
            handle.send(event);
        }
    }

    pub fn interrupt(&self, team: &TeamId, session_id: &str) {
        self.send(team, session_id, LoopEvent::Interrupt);
    }

    pub fn wake(&self, team: &TeamId, session_id: &str) {
        self.send(team, session_id, LoopEvent::Wake);
    }

    /// Resumes a session whose work a control-plane restart cut off: its loop
    /// runs the calls its thread left unanswered before it asks the model
    /// again. The control plane sends this once per session per boot — a
    /// session that crashes the plane is resumed again by the next one — and a
    /// node never sends it: a node waits for the re-issue.
    pub fn resume(&self, team: &TeamId, session_id: &str) {
        self.send(team, session_id, LoopEvent::Resume);
    }

    pub fn subscribe(
        &self,
        team: &TeamId,
        session_id: &str,
    ) -> Option<broadcast::Receiver<String>> {
        get(&self.live.read().unwrap(), team, session_id).map(broadcast::Sender::subscribe)
    }

    pub fn stop(&self, team: &TeamId, session_id: &str) {
        if let Some(handle) = remove(&mut self.loops.write().unwrap(), team, session_id) {
            handle.stop();
        }
        remove(&mut self.live.write().unwrap(), team, session_id);
    }
}

/// The loops of one team, as a loop's mailbox: a loop names sessions of its
/// own team only.
struct TeamMailbox {
    registry: Arc<AgentRegistry>,
    team: TeamId,
}

impl LoopMailbox for TeamMailbox {
    fn send(&self, session_id: &str, event: LoopEvent) {
        self.registry.send(&self.team, session_id, event);
    }
}

/// Forwards the loop's streaming text to a live broadcast channel.
pub struct LiveSink {
    pub tx: broadcast::Sender<String>,
}

impl DeltaSink for LiveSink {
    fn send(&self, text: String) {
        let _ = self.tx.send(text);
    }
}

/// The texts a loop broadcasts to `receiver`, until the loop ends. A lagged
/// receiver skips what it missed.
pub fn live_output(receiver: broadcast::Receiver<String>) -> impl Stream<Item = String> + Send {
    stream::unfold(receiver, |mut receiver| async move {
        loop {
            match receiver.recv().await {
                Ok(text) => return Some((text, receiver)),
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use bosun_agent::provider::Provider;
    use bosun_agent::provider::ProviderCall;
    use bosun_agent::provider::ProviderError;
    use bosun_agent::provider::StopReason;
    use bosun_agent::provider::StreamEvent;
    use bosun_common::session::Permission;
    use bosun_common::session::Session;
    use bosun_common::session::SessionState;
    use bosun_store::testing::TEST_USER;
    use bosun_store::testing::test_master_key;
    use bosun_store::testing::test_store;
    use bosun_test_support::wait_for;
    use futures_util::StreamExt;
    use futures_util::stream;
    use futures_util::stream::BoxStream;

    use super::*;
    use crate::tunnel::TunnelRegistry;

    /// Answers every turn with one text delta and a stop, so a wake completes
    /// a full turn into `WaitingForInput`.
    struct TrivialProvider;

    impl Provider for TrivialProvider {
        fn name(&self) -> &str {
            "mock"
        }

        fn model(&self) -> &str {
            "mock-model"
        }

        fn chat_stream<'a>(
            &'a self,
            _call: ProviderCall<'a>,
        ) -> Result<BoxStream<'static, Result<StreamEvent, ProviderError>>, ProviderError> {
            let items: Vec<Result<StreamEvent, ProviderError>> = vec![
                Ok(StreamEvent::TextDelta("hi".into())),
                Ok(StreamEvent::Stop {
                    input_tokens: 1,
                    cached_input_tokens: None,
                    output_tokens: 1,
                    stop_reason: StopReason::StopResponse,
                }),
            ];
            Ok(stream::iter(items).boxed())
        }
    }

    #[tokio::test]
    async fn live_output_skips_what_a_lagged_receiver_missed_and_ends_with_the_loop() {
        use futures_util::StreamExt;

        let (sender, receiver) = broadcast::channel(2);
        for text in ["a", "b", "c"] {
            sender.send(text.to_string()).unwrap();
        }
        drop(sender);
        let texts: Vec<String> = live_output(receiver).collect().await;
        assert_eq!(texts, ["b", "c"]);
    }

    #[tokio::test]
    async fn start_then_interrupt_and_stop() {
        let store = test_store().await;
        store
            .create_session(
                &Session {
                    id: "s1".into(),
                    node: "node-1".into(),
                    repo_url: None,
                    git_ref: None,
                    dir: "/work".into(),
                    model: "mock-model".into(),
                    persona: None,
                    parent_id: None,
                    owner_id: "s1".into(),
                    permission: Permission::ReadWrite,
                    allowed_tools: "*".into(),
                    mcp_servers: "".into(),
                    state: SessionState::Creating,
                    interrupt_cause: None,
                    created_at_secs: 1_700_000_000,
                    prompt: None,
                    summary: None,
                },
                TEST_USER,
            )
            .await
            .unwrap();

        let registry = Arc::new(AgentRegistry::new(
            Models::fixed(HashMap::new(), Some(Arc::new(TrivialProvider))),
            HashMap::new(),
        ));
        registry.start(
            "s1",
            store.clone(),
            Arc::new(TunnelRegistry::new()),
            "mock-model",
        );

        let receiver = registry
            .subscribe(store.team_id(), "s1")
            .expect("a subscribe channel");
        drop(receiver);

        registry.interrupt(store.team_id(), "s1");
        // Nothing is in flight, so the interrupt is ignored: the session
        // stays creating until a wake starts a turn.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let stored = store.get_session("s1").await.unwrap().unwrap();
        assert_eq!(stored.state, SessionState::Creating);

        registry.wake(store.team_id(), "s1");
        wait_for("the wake to run a turn", || {
            let store = store.clone();
            async move {
                let stored = store.get_session("s1").await.unwrap().unwrap();
                stored.state == SessionState::WaitingForInput
            }
        })
        .await;

        registry.stop(store.team_id(), "s1");

        assert!(registry.subscribe(store.team_id(), "s1").is_none());
        assert!(
            registry.loops.read().unwrap().is_empty(),
            "stop leaves no loop handle"
        );
        assert!(
            registry.live.read().unwrap().is_empty(),
            "stop leaves no live channel"
        );
    }

    fn creating_session(id: &str) -> Session {
        Session {
            id: id.into(),
            node: "node-1".into(),
            repo_url: None,
            git_ref: None,
            dir: "/work".into(),
            model: "mock-model".into(),
            persona: None,
            parent_id: None,
            owner_id: id.into(),
            permission: Permission::ReadWrite,
            allowed_tools: "*".into(),
            mcp_servers: "".into(),
            state: SessionState::Creating,
            interrupt_cause: None,
            created_at_secs: 1_700_000_000,
            prompt: None,
            summary: None,
        }
    }

    #[tokio::test]
    async fn two_teams_sessions_with_one_id_run_separate_loops() {
        let store_a = test_store().await;
        let team_b = TeamId::trusted("team-b".to_string()).unwrap();
        bosun_store::team_store::Directory::new(store_a.database.pool.clone())
            .ensure_team(&team_b, "B")
            .await
            .unwrap();
        let store_b = TeamStore::for_team(
            store_a.database.pool.clone(),
            &test_master_key(),
            team_b.clone(),
        );
        for store in [&store_a.store, &store_b] {
            store
                .create_session(&creating_session("s1"), TEST_USER)
                .await
                .unwrap();
        }
        let registry = Arc::new(AgentRegistry::new(
            Models::fixed(HashMap::new(), Some(Arc::new(TrivialProvider))),
            HashMap::new(),
        ));
        for store in [&store_a.store, &store_b] {
            registry.start(
                "s1",
                store.clone(),
                Arc::new(TunnelRegistry::new()),
                "mock-model",
            );
        }

        registry.wake(store_a.team_id(), "s1");
        wait_for("team A's loop to run a turn", || {
            let store = store_a.store.clone();
            async move {
                store.get_session("s1").await.unwrap().unwrap().state
                    == SessionState::WaitingForInput
            }
        })
        .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            store_b.get_session("s1").await.unwrap().unwrap().state,
            SessionState::Creating,
            "the wake reaches team A's loop only"
        );

        registry.stop(store_a.team_id(), "s1");
        assert!(registry.subscribe(store_a.team_id(), "s1").is_none());
        assert!(
            registry.subscribe(&team_b, "s1").is_some(),
            "team B's loop keeps running"
        );
        registry.stop(&team_b, "s1");
    }

    /// Answers every turn with the prose the nudge exists for: a sentence that
    /// announces the work and makes no tool call.
    struct AnnouncingProvider;

    impl Provider for AnnouncingProvider {
        fn name(&self) -> &str {
            "mock"
        }

        fn model(&self) -> &str {
            "mock-model"
        }

        fn chat_stream<'a>(
            &'a self,
            _call: ProviderCall<'a>,
        ) -> Result<BoxStream<'static, Result<StreamEvent, ProviderError>>, ProviderError> {
            let items: Vec<Result<StreamEvent, ProviderError>> = vec![
                Ok(StreamEvent::TextDelta(
                    "I will run the failing test.".into(),
                )),
                Ok(StreamEvent::Stop {
                    input_tokens: 1,
                    cached_input_tokens: None,
                    output_tokens: 1,
                    stop_reason: StopReason::StopResponse,
                }),
            ];
            Ok(stream::iter(items).boxed())
        }
    }

    #[tokio::test]
    async fn nudge_off_starts_loops_that_leave_an_announcing_reply_alone() {
        let store = test_store().await;
        store
            .create_session(
                &Session {
                    id: "s1".into(),
                    node: "node-1".into(),
                    repo_url: None,
                    git_ref: None,
                    dir: "/work".into(),
                    model: "mock-model".into(),
                    persona: None,
                    parent_id: None,
                    owner_id: "s1".into(),
                    permission: Permission::ReadWrite,
                    allowed_tools: "*".into(),
                    mcp_servers: "".into(),
                    state: SessionState::Creating,
                    interrupt_cause: None,
                    created_at_secs: 1_700_000_000,
                    prompt: None,
                    summary: None,
                },
                TEST_USER,
            )
            .await
            .unwrap();

        let mut registry = AgentRegistry::new(
            Models::fixed(HashMap::new(), Some(Arc::new(AnnouncingProvider))),
            HashMap::new(),
        );
        registry.nudge = false;
        let registry = Arc::new(registry);
        registry.start(
            "s1",
            store.clone(),
            Arc::new(TunnelRegistry::new()),
            "mock-model",
        );

        registry.wake(store.team_id(), "s1");
        wait_for("the wake to wait for input", || {
            let store = store.clone();
            async move {
                store.get_session("s1").await.unwrap().unwrap().state
                    == SessionState::WaitingForInput
            }
        })
        .await;

        let calls = store.model_calls("s1").await.unwrap();
        assert_eq!(calls.len(), 1, "no nudge buys a second turn");
        let messages = store.messages("s1", false).await.unwrap();
        assert_eq!(
            messages.len(),
            1,
            "the announcing reply is the wake's only message: {:#?}",
            messages
        );

        registry.stop(store.team_id(), "s1");
    }

    #[tokio::test]
    async fn start_without_a_configured_price_defaults_to_zero() {
        let store = test_store().await;
        store
            .create_session(
                &Session {
                    id: "s1".into(),
                    node: "node-1".into(),
                    repo_url: None,
                    git_ref: None,
                    dir: "/work".into(),
                    model: "mock-model".into(),
                    persona: None,
                    parent_id: None,
                    owner_id: "s1".into(),
                    permission: Permission::ReadWrite,
                    allowed_tools: "*".into(),
                    mcp_servers: "".into(),
                    state: SessionState::Creating,
                    interrupt_cause: None,
                    created_at_secs: 1_700_000_000,
                    prompt: None,
                    summary: None,
                },
                TEST_USER,
            )
            .await
            .unwrap();

        let registry = Arc::new(AgentRegistry::new(
            Models::fixed(HashMap::new(), Some(Arc::new(TrivialProvider))),
            HashMap::new(),
        ));
        registry.start(
            "s1",
            store.clone(),
            Arc::new(TunnelRegistry::new()),
            "mock-model",
        );

        registry.wake(store.team_id(), "s1");
        wait_for("the wake to run a turn", || {
            let store = store.clone();
            async move {
                let stored = store.get_session("s1").await.unwrap().unwrap();
                stored.state == SessionState::WaitingForInput
            }
        })
        .await;

        let calls = store.model_calls("s1").await.unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].cost, Some(0.0), "an absent price costs nothing");

        registry.stop(store.team_id(), "s1");
    }
}
