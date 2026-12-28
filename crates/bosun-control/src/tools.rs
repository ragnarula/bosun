//! Tool calls over the node tunnels. A call names the machine it runs on: one
//! of its conversation's sandboxes, or a machine where the conversation has a
//! workspace. It opens a fresh logical connection on that machine's tunnel,
//! addressed with the session id, and sends one typed operation frame the
//! node relay dispatches to the session's in-process executor there.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::SystemTime;

use anyhow::Context;
use bosun_agent::agent_loop::ToolError;
use bosun_agent::agent_loop::ToolExecutor;
use bosun_agent::agent_loop::ToolOutcome;
use bosun_common::secrets::SecretEnv;
use bosun_common::session::Permission;
use bosun_common::tool::ToolDelta;
use bosun_common::tool::ToolMsg;
use bosun_common::tool::ToolOp;
use bosun_common::tool::read_tool_frame;
use bosun_common::tool::write_tool_frame;
use bosun_common::tunnel::LogicalStream;
use bosun_store::sandboxes::SandboxStatus;
use bosun_store::store::StoreError;
use bosun_store::team_store::TeamId;
use bosun_store::team_store::TeamStore;
use bosun_store::workspaces::ConversationPlace;
use serde_json::Value;
use serde_json::json;
use tokio::sync::mpsc;
use tracing::debug;
use tracing::warn;

use crate::git_state_cache::GitStateCache;
use crate::git_state_cache::WorkingCopy;
use crate::tunnel::TunnelError;
use crate::tunnel::TunnelRegistry;

/// Dispatches a session's tool calls to its executor on the machine each
/// call names.
pub struct TunnelToolExecutor {
    pub tunnels: Arc<TunnelRegistry>,
    pub store: TeamStore,
    /// Marked stale when a call may have changed a clone.
    pub git_states: Arc<GitStateCache>,
    /// The machine of each call in flight, keyed by session and run id, so a
    /// cancel reaches the machine its call runs on.
    pub runs: Arc<Mutex<HashMap<(String, String), String>>>,
}

impl TunnelToolExecutor {
    pub fn new(
        tunnels: Arc<TunnelRegistry>,
        store: TeamStore,
        git_states: Arc<GitStateCache>,
    ) -> Self {
        Self {
            tunnels,
            store,
            git_states,
            runs: Arc::default(),
        }
    }
}

impl ToolExecutor for TunnelToolExecutor {
    fn call(
        &self,
        session_id: String,
        run_id: String,
        name: String,
        args: Value,
        delta: mpsc::UnboundedSender<ToolDelta>,
    ) -> Pin<Box<dyn Future<Output = Result<ToolOutcome, ToolError>> + Send>> {
        let tunnels = self.tunnels.clone();
        let store = self.store.clone();
        let git_states = self.git_states.clone();
        let runs = self.runs.clone();
        Box::pin(async move {
            let session = store
                .get_session(&session_id)
                .await
                .with_context(|| format!("failed to look up session {session_id}"))?
                .with_context(|| format!("session {session_id} was not found"))?;
            let place = store
                .conversation_place(session.conversation_id())
                .await
                .context("failed to read the conversation's machines")?;
            let machine = args.get("machine").and_then(Value::as_str).unwrap_or("");
            if let Err(refusal) = check_machine(&tunnels, store.team_id(), &place, machine) {
                return Ok(ToolOutcome {
                    content: json!({ "error": refusal }),
                    is_error: true,
                });
            }
            let machine = machine.to_string();
            // The guards mark the clones on the machine when the call ends,
            // fails, or is dropped by an interrupt, since each may have
            // changed files.
            let _changed: Vec<_> = if WORKING_COPY_TOOLS.contains(&name.as_str()) {
                clone_copies(store.team_id(), &place, &machine)
                    .into_iter()
                    .map(|copy| git_states.agent_change_guard(copy))
                    .collect()
            } else {
                Vec::new()
            };
            let key = (session_id.clone(), run_id.clone());
            runs.lock().unwrap().insert(key.clone(), machine.clone());
            let outcome = call_tool(
                &tunnels,
                &store,
                &session_id,
                &machine,
                session.permission,
                &run_id,
                &name,
                &args,
                &delta,
                MODEL_SECRET_TOOLS,
            )
            .await;
            runs.lock().unwrap().remove(&key);
            Ok(outcome?)
        })
    }

    fn cancel(
        &self,
        session_id: String,
        run_id: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), ToolError>> + Send>> {
        let tunnels = self.tunnels.clone();
        let team = self.store.team_id().clone();
        let machine = self
            .runs
            .lock()
            .unwrap()
            .get(&(session_id.clone(), run_id.clone()))
            .cloned();
        Box::pin(async move {
            let Some(machine) = machine else {
                return Ok(());
            };
            if let Err(error) = cancel_tool(&tunnels, &team, &machine, &session_id, &run_id).await {
                debug!(
                    msg = "tool cancel failed; the tool dies with the tunnel",
                    session_id = %session_id,
                    run_id = %run_id,
                    error = %error
                );
            }
            Ok(())
        })
    }
}

/// The working copies of the conversation's clones on `machine`, for the
/// Edits view's cache. A workspace with no clone is a working copy of its
/// own, as a folder a session was started in is.
pub fn clone_copies(team: &TeamId, place: &ConversationPlace, machine: &str) -> Vec<WorkingCopy> {
    let mut copies = Vec::new();
    for workspace in place.workspaces.iter().filter(|w| w.machine == machine) {
        let mut clones = place.clones_of(&workspace.id).peekable();
        if clones.peek().is_none() {
            copies.push(WorkingCopy::at(team, machine, &workspace.path));
        }
        for clone in clones {
            copies.push(WorkingCopy::at(
                team,
                machine,
                &clone.path_in(&workspace.path),
            ));
        }
    }
    copies
}

/// The machines a call of the conversation may name: its sandboxes that are
/// ready, and the machines it has a workspace on.
pub fn usable_machines(place: &ConversationPlace) -> Vec<String> {
    let mut machines: Vec<String> = place
        .sandboxes
        .iter()
        .filter(|sandbox| sandbox.status == SandboxStatus::Ready)
        .map(|sandbox| sandbox.node_name.clone())
        .collect();
    for workspace in &place.workspaces {
        if !machines.contains(&workspace.machine) {
            machines.push(workspace.machine.clone());
        }
    }
    machines
}

/// Whether a call of the conversation may run on `machine`, or the reason it
/// may not, which names the machines it may use.
pub fn check_machine(
    tunnels: &TunnelRegistry,
    team: &TeamId,
    place: &ConversationPlace,
    machine: &str,
) -> Result<(), String> {
    let usable = usable_machines(place);
    let choices = if usable.is_empty() {
        "This conversation has no machines yet: make a sandbox with `provision`, or make a workspace on a persistent machine the person named.".to_string()
    } else {
        format!(
            "The machines of this conversation are: {}.",
            usable.join(", ")
        )
    };
    if machine.is_empty() {
        return Err(format!("the call names no machine. {choices}"));
    }
    if let Some(sandbox) = place.sandboxes.iter().find(|s| s.node_name == machine) {
        let state = match sandbox.status {
            SandboxStatus::Ready => None,
            SandboxStatus::Provisioning => Some("is still provisioning"),
            SandboxStatus::Failed => Some("failed"),
            SandboxStatus::Destroying | SandboxStatus::Destroyed => Some("is being destroyed"),
        };
        if let Some(state) = state {
            return Err(format!("sandbox {machine} {state}. {choices}"));
        }
    } else if !place.workspaces.iter().any(|w| w.machine == machine) {
        return Err(format!(
            "{machine} is not a machine of this conversation. {choices}"
        ));
    }
    if !tunnels.has_tunnel(team, machine) {
        return Err(format!(
            "machine {machine} is lost: its node is not up. {choices}"
        ));
    }
    Ok(())
}

/// Runs one executor operation for a session outside its loop, such as
/// `git_state` or `make_workspace`, on `machine`. A shell run's output is
/// dropped.
pub async fn call_executor(
    tunnels: &TunnelRegistry,
    store: &TeamStore,
    session_id: &str,
    permission: Permission,
    machine: &str,
    name: &str,
    args: &Value,
) -> anyhow::Result<ToolOutcome> {
    let (delta, _) = mpsc::unbounded_channel();
    let run_id = uuid::Uuid::new_v4().to_string();
    call_tool(
        tunnels,
        store,
        session_id,
        machine,
        permission,
        &run_id,
        name,
        args,
        &delta,
        CONTROL_PLANE_SECRET_TOOLS,
    )
    .await
}

/// The model's tools that can change files in a clone.
const WORKING_COPY_TOOLS: &[&str] = &["shell", "file_write", "edit"];

/// The tools whose `secrets` argument a model's call may use.
const MODEL_SECRET_TOOLS: &[&str] = &["shell"];
/// The same for the control plane's own calls, such as the reader's push and
/// a clone on a sandbox. `git_push` and `clone` are not here for a model:
/// the loop never forwards a name that is not a canonical tool, and the
/// model's `clone` runs on the control plane.
const CONTROL_PLANE_SECRET_TOOLS: &[&str] = &["shell", "git_push", "clone"];

#[allow(clippy::too_many_arguments)] // `secret_tools` says which caller this is
async fn call_tool(
    tunnels: &TunnelRegistry,
    store: &TeamStore,
    session_id: &str,
    machine: &str,
    permission: Permission,
    run_id: &str,
    name: &str,
    args: &Value,
    delta: &mpsc::UnboundedSender<ToolDelta>,
    secret_tools: &[&str],
) -> anyhow::Result<ToolOutcome> {
    debug!(
        msg = "dispatching tool call to the executor",
        session_id = %session_id,
        machine = %machine,
        tool = %name,
        run_id = %run_id
    );
    let env = if secret_tools.contains(&name) {
        match resolve_secrets(store, args).await? {
            Ok(env) => env,
            Err(refusal) => {
                warn!(
                    msg = "call refused: its secrets argument does not resolve",
                    session_id = %session_id,
                    run_id = %run_id,
                    error = %refusal
                );
                return Ok(ToolOutcome {
                    content: json!({ "error": refusal }),
                    is_error: true,
                });
            }
        }
    } else {
        SecretEnv::default()
    };
    let mut conn = open_connection(tunnels, store.team_id(), machine, session_id).await?;
    write_tool_frame(
        &mut conn,
        &ToolOp::Call {
            run_id: run_id.to_string(),
            tool: name.to_string(),
            args: args.clone(),
            env,
            permission,
        },
    )
    .await
    .with_context(|| format!("failed to send the {name} tool call"))?;

    let mut output = String::new();
    let mut is_shell = false;
    loop {
        let message = read_tool_frame::<_, ToolMsg>(&mut conn)
            .await
            .with_context(|| format!("failed to read the {name} tool response"))?
            .with_context(|| format!("the node closed the connection while {name} was running"))?;
        match message {
            ToolMsg::Error { message } => {
                // The store redacts the stored result; the log line is
                // written before that, so it is redacted here.
                let message = store.redactor().await?.redact_text(&message);
                warn!(
                    msg = "executor refused the tool call",
                    session_id = %session_id,
                    tool = %name,
                    run_id = %run_id,
                    error = %message
                );
                return Ok(ToolOutcome {
                    content: json!({ "error": message }),
                    is_error: true,
                });
            }
            ToolMsg::Result { content } => {
                return Ok(ToolOutcome {
                    content,
                    is_error: false,
                });
            }
            ToolMsg::Event { text } => {
                is_shell = true;
                output.push_str(&text);
                let _ = delta.send(ToolDelta { text });
            }
            ToolMsg::Done { exit_code } => {
                if !is_shell {
                    warn!(
                        msg = "executor sent a done frame outside a shell run",
                        session_id = %session_id,
                        tool = %name
                    );
                }
                return Ok(ToolOutcome {
                    content: json!({ "output": output, "exit_code": exit_code }),
                    is_error: exit_code != 0,
                });
            }
            ToolMsg::Spilled {
                file,
                preview,
                exit_code,
            } => {
                // The node spilled a large result to a file on the machine;
                // the model reads the whole thing with
                // `file_read`. The result carries the file name and a short
                // preview so the model knows what happened without loading
                // the file first. A spilled shell run keeps its exit code.
                return Ok(match exit_code {
                    Some(exit_code) => ToolOutcome {
                        content: json!({
                            "file": file,
                            "preview": preview,
                            "exit_code": exit_code,
                        }),
                        is_error: exit_code != 0,
                    },
                    None => ToolOutcome {
                        content: json!({ "file": file, "preview": preview }),
                        is_error: false,
                    },
                });
            }
            ToolMsg::Ack => {
                warn!(
                    msg = "executor answered a tool call with an ack",
                    session_id = %session_id,
                    tool = %name
                );
            }
        }
    }
}

/// The values of the secrets a call names in `secrets`, each use
/// counted, or the reason the call is refused: the argument is not a list of
/// names, or a name has no stored secret.
async fn resolve_secrets(
    store: &TeamStore,
    args: &Value,
) -> anyhow::Result<Result<SecretEnv, String>> {
    let names: Vec<String> = match args.get("secrets") {
        None | Some(Value::Null) => return Ok(Ok(SecretEnv::default())),
        Some(Value::Array(items)) => {
            match items
                .iter()
                .map(|item| item.as_str().map(str::to_string))
                .collect()
            {
                Some(names) => names,
                None => return Ok(Err("secrets must be a list of secret names".to_string())),
            }
        }
        Some(_) => return Ok(Err("secrets must be a list of secret names".to_string())),
    };
    if names.is_empty() {
        return Ok(Ok(SecretEnv::default()));
    }
    let now_secs = bosun_common::time::unix_secs(SystemTime::now());
    match store.use_secrets(&names, now_secs).await {
        Ok(env) => Ok(Ok(env)),
        Err(StoreError::SecretNotFound { name }) => Ok(Err(format!(
            "no secret is named {name}; the reader adds secrets in Setup"
        ))),
        Err(error) => Err(anyhow::Error::new(error).context("failed to read the call's secrets")),
    }
}

async fn cancel_tool(
    tunnels: &TunnelRegistry,
    team: &TeamId,
    machine: &str,
    session_id: &str,
    run_id: &str,
) -> anyhow::Result<()> {
    let mut conn = open_connection(tunnels, team, machine, session_id).await?;
    write_tool_frame(
        &mut conn,
        &ToolOp::Cancel {
            run_id: run_id.to_string(),
        },
    )
    .await
    .context("failed to send the cancel request")?;
    // The node answers with an ack once the run is told to die. An error or a
    // lost connection is left to the caller's best-effort handling.
    let _ = read_tool_frame::<_, ToolMsg>(&mut conn)
        .await
        .context("failed to read the cancel response")?;
    Ok(())
}

/// Opens a logical connection on the machine's tunnel. `team_id` is the
/// session's team: a node of another team with the same name is never used.
async fn open_connection(
    tunnels: &TunnelRegistry,
    team_id: &TeamId,
    node: &str,
    session_id: &str,
) -> anyhow::Result<LogicalStream> {
    match tunnels.open(team_id, node, session_id).await {
        Ok(stream) => Ok(stream),
        Err(TunnelError::NoTunnel { .. }) | Err(TunnelError::TunnelClosed { .. }) => {
            debug!(
                msg = "the machine has no live tunnel",
                session_id = %session_id,
                node = %node
            );
            anyhow::bail!("machine {node} has no live tunnel");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use bosun_common::session::Session;
    use bosun_common::session::SessionState;
    use bosun_common::tunnel::Tunnel;
    use bosun_store::testing::TEST_USER;
    use bosun_store::testing::TestStore;
    use bosun_store::testing::test_store;
    use tokio::sync::mpsc;

    use super::*;
    use crate::git_state_cache::Freshness;
    use crate::git_state_cache::MIN_READ_INTERVAL;
    use crate::git_state_cache::tests::git_read;

    /// A node side that speaks the typed tool protocol. It reads each opened
    /// connection's operation and answers with canned frames, recording
    /// cancels and permission changes like the real relay would dispatch
    /// them.
    async fn stub_node() -> (
        TunnelToolExecutor,
        String,
        String,
        Arc<Mutex<Vec<String>>>,
        Arc<Mutex<Vec<Permission>>>,
        TestStore,
    ) {
        let (cp_side, node_side) = tokio::io::duplex(1 << 20);
        let (cp_tunnel, _) = Tunnel::new(cp_side);
        let (node_tunnel, mut opens) = Tunnel::new(node_side);

        let session_id = uuid::Uuid::new_v4().to_string();
        let node = "node-1".to_string();
        let store = test_store().await;
        store
            .create_session(
                &Session {
                    id: session_id.clone(),
                    node: node.clone(),
                    repo_url: None,
                    git_ref: None,
                    dir: "/work".into(),
                    model: "mock".into(),
                    persona: None,
                    parent_id: None,
                    owner_id: session_id.clone(),
                    permission: Permission::ReadWrite,
                    allowed_tools: "*".into(),
                    mcp_servers: "".into(),
                    state: SessionState::WaitingForInput,
                    interrupt_cause: None,
                    created_at_secs: 1_700_000_000,
                    prompt: None,
                    summary: None,
                },
                TEST_USER,
            )
            .await
            .unwrap();
        let tunnels = TunnelRegistry::new();
        tunnels.register(store.team_id(), &node, cp_tunnel);

        let cancels: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let permissions: Arc<Mutex<Vec<Permission>>> = Arc::new(Mutex::new(Vec::new()));
        let cancels_for_task = cancels.clone();
        let permissions_for_task = permissions.clone();
        tokio::spawn(async move {
            while let Some(event) = opens.recv().await {
                let tunnel = node_tunnel.clone();
                let cancels = cancels_for_task.clone();
                let permissions = permissions_for_task.clone();
                tokio::spawn(async move {
                    let Some(mut conn) = tunnel.attach(event.conn_id, event.rx) else {
                        return;
                    };
                    let op = match read_tool_frame::<_, ToolOp>(&mut conn).await {
                        Ok(Some(op)) => op,
                        _ => return,
                    };
                    if let ToolOp::Call { permission, .. } = &op {
                        permissions.lock().unwrap().push(*permission);
                    }
                    let reply = match op {
                        ToolOp::Call {
                            tool, args, env, ..
                        } => match tool.as_str() {
                            "echo" => Some(ToolMsg::Result {
                                content: json!({ "echo": "hi" }),
                            }),
                            "forbidden" => Some(ToolMsg::Error {
                                message: "read-only tool refused".into(),
                            }),
                            "shell" => {
                                let exit_code = args["exit_code"].as_i64().unwrap_or(0) as i32;
                                if !env.is_empty() {
                                    let _ = write_tool_frame(
                                        &mut conn,
                                        &ToolMsg::Event {
                                            text: serde_json::to_string(&env).unwrap(),
                                        },
                                    )
                                    .await;
                                }
                                let _ = write_tool_frame(
                                    &mut conn,
                                    &ToolMsg::Event {
                                        text: "building...".into(),
                                    },
                                )
                                .await;
                                let _ = write_tool_frame(
                                    &mut conn,
                                    &ToolMsg::Event {
                                        text: "finished".into(),
                                    },
                                )
                                .await;
                                Some(ToolMsg::Done { exit_code })
                            }
                            "edit" if args["hang"] == true => {
                                std::future::pending::<()>().await;
                                None
                            }
                            "git_push" => Some(ToolMsg::Result {
                                content: json!({ "env": env.0.keys().collect::<Vec<_>>() }),
                            }),
                            "spill" => Some(ToolMsg::Spilled {
                                file: "tool-output/run-big-file-read.txt".into(),
                                preview: "head".into(),
                                exit_code: args["exit_code"]
                                    .as_i64()
                                    .and_then(|code| i32::try_from(code).ok()),
                            }),
                            other => Some(ToolMsg::Error {
                                message: format!("unknown tool {other}"),
                            }),
                        },
                        ToolOp::Cancel { run_id } => {
                            cancels.lock().unwrap().push(run_id);
                            Some(ToolMsg::Ack)
                        }
                    };
                    if let Some(reply) = reply {
                        let _ = write_tool_frame(&mut conn, &reply).await;
                    }
                });
            }
        });

        // The conversation works at /work on the stub node.
        store
            .create_workspace(&bosun_store::workspaces::Workspace {
                id: "w1".into(),
                conversation_id: session_id.clone(),
                machine: node.clone(),
                path: "/work".into(),
                note: String::new(),
                made_dir: false,
                created_by: session_id.clone(),
                created_at_secs: 0,
            })
            .await
            .unwrap();
        (
            TunnelToolExecutor::new(Arc::new(tunnels), store.clone(), Arc::default()),
            session_id,
            node,
            cancels,
            permissions,
            store,
        )
    }

    /// Whether the cached git state of the stub node's working copy is read
    /// again once the interval has passed after a call to `tool` with
    /// `args`, which is dropped if it has not answered within 200 ms.
    async fn a_call_marks_the_git_state_stale(tool: &str, args: Value) -> bool {
        let (executor, session_id, node, _cancels, _permissions, store) = stub_node().await;
        let copy = WorkingCopy {
            team: store.team_id().clone(),
            node,
            dir: "/work".into(),
        };
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let read = || async {
            reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok::<_, ()>(git_read(0))
        };
        let t0 = std::time::Instant::now();
        let cached = Freshness::Cached;
        let git_states = executor.git_states.clone();
        git_states
            .read(copy.clone(), t0, cached, read())
            .await
            .unwrap();

        let (delta_tx, _delta_rx) = mpsc::unbounded_channel();
        let call = executor.call(session_id, "run-1".into(), tool.into(), args, delta_tx);
        let _ = tokio::time::timeout(std::time::Duration::from_millis(200), call).await;
        let due = t0 + MIN_READ_INTERVAL;
        git_states.read(copy, due, cached, read()).await.unwrap();
        reads.load(std::sync::atomic::Ordering::SeqCst) == 2
    }

    #[tokio::test]
    async fn a_writing_call_marks_the_working_copys_git_state_stale() {
        for tool in ["shell", "file_write", "edit"] {
            assert!(
                a_call_marks_the_git_state_stale(tool, json!({ "machine": "node-1" })).await,
                "{tool}"
            );
        }
    }

    #[tokio::test]
    async fn an_interrupted_writing_call_marks_the_working_copys_git_state_stale() {
        let hangs = json!({ "machine": "node-1", "hang": true });
        assert!(a_call_marks_the_git_state_stale("edit", hangs).await);
    }

    #[tokio::test]
    async fn a_reading_call_leaves_the_working_copys_git_state_current() {
        for tool in ["file_read", "grep", "glob", "history_read", "echo"] {
            assert!(
                !a_call_marks_the_git_state_stale(tool, json!({ "machine": "node-1" })).await,
                "{tool}"
            );
        }
    }

    #[tokio::test]
    async fn call_dispatches_json_tools() {
        let (executor, session_id, _node, _cancels, _permissions, _store) = stub_node().await;
        let (delta_tx, _delta_rx) = mpsc::unbounded_channel();

        let outcome = executor
            .call(
                session_id,
                "run-1".into(),
                "echo".into(),
                json!({ "machine": "node-1", "text": "hi" }),
                delta_tx,
            )
            .await
            .unwrap();

        assert_eq!(outcome.content, json!({ "echo": "hi" }));
        assert!(!outcome.is_error);
    }

    #[tokio::test]
    async fn call_streams_shell_output() {
        let (executor, session_id, _node, _cancels, _permissions, _store) = stub_node().await;
        let (delta_tx, mut delta_rx) = mpsc::unbounded_channel();

        let outcome = executor
            .call(
                session_id,
                "run-2".into(),
                "shell".into(),
                json!({ "machine": "node-1", "command": "cargo build" }),
                delta_tx,
            )
            .await
            .unwrap();

        let mut deltas = Vec::new();
        while let Ok(delta) = delta_rx.try_recv() {
            deltas.push(delta.text);
        }
        assert_eq!(deltas, ["building...", "finished"]);
        assert_eq!(
            outcome.content,
            json!({ "output": "building...finished", "exit_code": 0 })
        );
        assert!(!outcome.is_error);
    }

    #[tokio::test]
    async fn a_shell_call_sends_the_values_of_the_secrets_it_names() {
        let (executor, session_id, _node, _cancels, _permissions, _store) = stub_node().await;
        executor
            .store
            .set_secret("GITHUB_TOKEN", "ghp_value123", 100)
            .await
            .unwrap();
        let (delta_tx, _delta_rx) = mpsc::unbounded_channel();

        let outcome = executor
            .call(
                session_id,
                "run-s".into(),
                "shell".into(),
                json!({ "machine": "node-1", "command": "git push", "secrets": ["GITHUB_TOKEN"] }),
                delta_tx,
            )
            .await
            .unwrap();

        assert!(!outcome.is_error);
        let output = outcome.content["output"].as_str().unwrap();
        assert!(
            output.starts_with(r#"{"GITHUB_TOKEN":"ghp_value123"}"#),
            "the node never received the value: {output}"
        );
        assert_eq!(executor.store.list_secrets().await.unwrap()[0].uses, 1);
    }

    #[tokio::test]
    async fn only_the_control_planes_push_gets_the_secrets_it_names() {
        let (executor, session_id, _node, _cancels, _permissions, _store) = stub_node().await;
        executor
            .store
            .set_secret("GITHUB_TOKEN", "ghp_value123", 100)
            .await
            .unwrap();
        let args = json!({ "machine": "node-1", "secrets": ["GITHUB_TOKEN"] });
        let (delta_tx, _delta_rx) = mpsc::unbounded_channel();

        let from_model = executor
            .call(
                session_id.clone(),
                "run-p".into(),
                "git_push".into(),
                args.clone(),
                delta_tx,
            )
            .await
            .unwrap();
        let from_reader = call_executor(
            &executor.tunnels,
            &executor.store,
            &session_id,
            Permission::ReadWrite,
            "node-1",
            "git_push",
            &args,
        )
        .await
        .unwrap();

        assert_eq!(from_model.content["env"], json!([]));
        assert_eq!(from_reader.content["env"], json!(["GITHUB_TOKEN"]));
    }

    #[tokio::test]
    async fn an_unknown_secret_fails_the_call_before_it_reaches_the_node() {
        let (executor, session_id, _node, _cancels, _permissions, _store) = stub_node().await;
        let (delta_tx, _delta_rx) = mpsc::unbounded_channel();

        let outcome = executor
            .call(
                session_id,
                "run-u".into(),
                "shell".into(),
                json!({ "machine": "node-1", "command": "git push", "secrets": ["GHOST_TOKEN"] }),
                delta_tx,
            )
            .await
            .unwrap();

        assert!(outcome.is_error);
        assert!(
            outcome.content.get("output").is_none(),
            "the node ran the call"
        );
        assert!(
            outcome.content["error"]
                .as_str()
                .unwrap()
                .contains("GHOST_TOKEN"),
            "the error names the secret: {}",
            outcome.content
        );
    }

    #[tokio::test]
    async fn a_secrets_argument_that_is_not_a_list_of_names_fails_the_call() {
        let (executor, session_id, _node, _cancels, _permissions, _store) = stub_node().await;
        let (delta_tx, _delta_rx) = mpsc::unbounded_channel();

        for secrets in [json!("GITHUB_TOKEN"), json!([1])] {
            let outcome = executor
                .call(
                    session_id.clone(),
                    "run-b".into(),
                    "shell".into(),
                    json!({ "machine": "node-1", "command": "git push", "secrets": secrets }),
                    delta_tx.clone(),
                )
                .await
                .unwrap();

            assert!(outcome.is_error);
            assert!(
                outcome.content.get("output").is_none(),
                "the node ran the call"
            );
        }
    }

    #[tokio::test]
    async fn call_reports_an_error_reply_as_a_tool_error_outcome() {
        let (executor, session_id, _node, _cancels, _permissions, _store) = stub_node().await;
        let (delta_tx, _delta_rx) = mpsc::unbounded_channel();

        let outcome = executor
            .call(
                session_id.clone(),
                "run-3".into(),
                "forbidden".into(),
                json!({ "machine": "node-1" }),
                delta_tx.clone(),
            )
            .await
            .unwrap();

        assert!(outcome.is_error);
        assert_eq!(
            outcome.content,
            json!({ "error": "read-only tool refused" })
        );
    }

    #[tokio::test]
    async fn a_spilled_reply_becomes_a_file_and_preview_result() {
        let (executor, session_id, _node, _cancels, _permissions, _store) = stub_node().await;
        let (delta_tx, _delta_rx) = mpsc::unbounded_channel();

        let outcome = executor
            .call(
                session_id.clone(),
                "run-big".into(),
                "spill".into(),
                json!({ "machine": "node-1" }),
                delta_tx.clone(),
            )
            .await
            .unwrap();

        assert_eq!(
            outcome.content,
            json!({ "file": "tool-output/run-big-file-read.txt", "preview": "head" })
        );
        assert!(!outcome.is_error);

        let spilled = executor
            .call(
                session_id.clone(),
                "run-big-shell".into(),
                "spill".into(),
                json!({ "machine": "node-1", "exit_code": 3 }),
                delta_tx.clone(),
            )
            .await
            .unwrap();
        assert_eq!(
            spilled.content,
            json!({ "file": "tool-output/run-big-file-read.txt", "preview": "head", "exit_code": 3 })
        );
        assert!(spilled.is_error);
    }

    #[tokio::test]
    async fn a_nonzero_exit_code_marks_the_outcome_as_error() {
        let (executor, session_id, _node, _cancels, _permissions, _store) = stub_node().await;
        let (delta_tx, _delta_rx) = mpsc::unbounded_channel();

        let outcome = executor
            .call(
                session_id,
                "run-4".into(),
                "shell".into(),
                json!({ "machine": "node-1", "command": "exit 3", "exit_code": 3 }),
                delta_tx,
            )
            .await
            .unwrap();

        assert!(outcome.is_error);
        assert_eq!(
            outcome.content,
            json!({ "output": "building...finished", "exit_code": 3 })
        );
    }

    #[tokio::test]
    async fn cancel_sends_a_cancel_operation() {
        let (executor, session_id, node, cancels, _permissions, _store) = stub_node().await;
        executor
            .runs
            .lock()
            .unwrap()
            .insert((session_id.clone(), "run-9".into()), node);

        executor.cancel(session_id, "run-9".into()).await.unwrap();

        assert!(
            cancels.lock().unwrap().iter().any(|id| id == "run-9"),
            "the executor never received the cancel operation"
        );
    }

    #[tokio::test]
    async fn each_call_carries_the_sessions_permission() {
        let (executor, session_id, _node, _cancels, permissions, store) = stub_node().await;
        store
            .set_permission(&session_id, Permission::ReadOnly)
            .await
            .unwrap();
        let (delta_tx, _delta_rx) = mpsc::unbounded_channel();
        executor
            .call(
                session_id,
                "run-1".into(),
                "echo".into(),
                json!({ "machine": "node-1" }),
                delta_tx,
            )
            .await
            .unwrap();
        assert_eq!(*permissions.lock().unwrap(), vec![Permission::ReadOnly]);
    }

    #[tokio::test]
    async fn a_call_to_a_machine_the_conversation_does_not_use_is_refused_with_its_machines() {
        let (executor, session_id, _node, _cancels, permissions, _store) = stub_node().await;
        for machine in [json!(null), json!("other")] {
            let (delta_tx, _delta_rx) = mpsc::unbounded_channel();
            let outcome = executor
                .call(
                    session_id.clone(),
                    "run-1".into(),
                    "echo".into(),
                    json!({ "machine": machine }),
                    delta_tx,
                )
                .await
                .unwrap();
            assert!(outcome.is_error);
            assert!(
                outcome.content["error"]
                    .as_str()
                    .unwrap()
                    .contains("node-1"),
                "the refusal lists the machines: {}",
                outcome.content
            );
        }
        assert!(
            permissions.lock().unwrap().is_empty(),
            "nothing reached the node"
        );
    }

    #[tokio::test]
    async fn a_call_to_a_machine_with_no_tunnel_says_it_is_lost() {
        let store = test_store().await;
        let session_id = uuid::Uuid::new_v4().to_string();
        store
            .create_session(
                &Session {
                    id: session_id.clone(),
                    node: "node-down".into(),
                    repo_url: None,
                    git_ref: None,
                    dir: "/work".into(),
                    model: "mock".into(),
                    persona: None,
                    parent_id: None,
                    owner_id: session_id.clone(),
                    permission: Permission::ReadWrite,
                    allowed_tools: "*".into(),
                    mcp_servers: "".into(),
                    state: SessionState::WaitingForInput,
                    interrupt_cause: None,
                    created_at_secs: 1_700_000_000,
                    prompt: None,
                    summary: None,
                },
                TEST_USER,
            )
            .await
            .unwrap();
        store
            .create_workspace(&bosun_store::workspaces::Workspace {
                id: "w1".into(),
                conversation_id: session_id.clone(),
                machine: "node-down".into(),
                path: "/work".into(),
                note: String::new(),
                made_dir: false,
                created_by: session_id.clone(),
                created_at_secs: 0,
            })
            .await
            .unwrap();
        let executor = TunnelToolExecutor::new(
            Arc::new(TunnelRegistry::new()),
            store.clone(),
            Arc::default(),
        );
        let (delta_tx, _delta_rx) = mpsc::unbounded_channel();

        let outcome = executor
            .call(
                session_id.clone(),
                "run-5".into(),
                "echo".into(),
                json!({ "machine": "node-down" }),
                delta_tx,
            )
            .await
            .unwrap();
        assert!(outcome.is_error, "a machine with no tunnel is lost");
    }
}
