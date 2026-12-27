//! Tool calls over the node tunnel. Each call resolves the session's node
//! from the store, opens a fresh logical connection on that node's tunnel
//! addressed with the session id, and sends one typed operation frame the
//! node relay dispatches to the session's in-process executor.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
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
use bosun_store::store::StoreError;
use bosun_store::team_store::TeamId;
use bosun_store::team_store::TeamStore;
use serde_json::Value;
use serde_json::json;
use tokio::sync::mpsc;
use tracing::debug;
use tracing::warn;

use crate::git_state_cache::GitStateCache;
use crate::git_state_cache::WorkingCopy;
use crate::tunnel::TunnelError;
use crate::tunnel::TunnelRegistry;

/// Dispatches tool calls to the session's executor on its node. The session
/// row names its node; a logical connection opened on that node's tunnel
/// carries the session id, and the node relay dispatches the operation to the
/// session's in-process executor.
pub struct TunnelToolExecutor {
    pub tunnels: Arc<TunnelRegistry>,
    pub store: TeamStore,
    /// Marked stale when a call may have changed the session's working copy.
    pub git_states: Arc<GitStateCache>,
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
        Box::pin(async move {
            // The guard marks the working copy when the call ends, fails, or
            // is dropped by an interrupt, since each may have changed files.
            let _changed = if WORKING_COPY_TOOLS.contains(&name.as_str()) {
                store
                    .get_session(&session_id)
                    .await
                    .ok()
                    .flatten()
                    .map(|session| {
                        git_states.agent_change_guard(WorkingCopy::of(store.team_id(), &session))
                    })
            } else {
                None
            };
            Ok(call_tool(
                &tunnels,
                &store,
                &session_id,
                &run_id,
                &name,
                &args,
                &delta,
                MODEL_SECRET_TOOLS,
            )
            .await?)
        })
    }

    fn cancel(
        &self,
        session_id: String,
        run_id: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), ToolError>> + Send>> {
        let tunnels = self.tunnels.clone();
        let store = self.store.clone();
        Box::pin(async move {
            if let Err(error) = cancel_tool(&tunnels, &store, &session_id, &run_id).await {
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

/// Runs one executor operation for a session outside its loop, such as
/// `git_state`. A shell run's output is dropped.
pub async fn call_executor(
    tunnels: &TunnelRegistry,
    store: &TeamStore,
    session_id: &str,
    name: &str,
    args: &Value,
) -> anyhow::Result<ToolOutcome> {
    let (delta, _) = mpsc::unbounded_channel();
    let run_id = uuid::Uuid::new_v4().to_string();
    call_tool(
        tunnels,
        store,
        session_id,
        &run_id,
        name,
        args,
        &delta,
        CONTROL_PLANE_SECRET_TOOLS,
    )
    .await
}

/// The model's tools that can change files in the working copy.
const WORKING_COPY_TOOLS: &[&str] = &["shell", "file_write", "edit"];

/// The tools whose `secrets` argument a model's call may use.
const MODEL_SECRET_TOOLS: &[&str] = &["shell"];
/// The same for the control plane's own calls, such as the reader's push.
/// `git_push` is not here for a model: the loop never forwards a name that is
/// not a canonical tool, and this list keeps a secret off it if one came.
const CONTROL_PLANE_SECRET_TOOLS: &[&str] = &["shell", "git_push"];

/// What a tool that needs compute answers in a session that has none yet.
/// It names no tool to call: the system prompt says whether the session can
/// get a machine, because only the loop knows the session's tools.
pub const NO_COMPUTE: &str = "this session has not been provisioned, so it has no machine and this tool cannot run; every tool that runs on the session's machine fails the same way until it is provisioned";

#[allow(clippy::too_many_arguments)] // `secret_tools` says which caller this is
async fn call_tool(
    tunnels: &TunnelRegistry,
    store: &TeamStore,
    session_id: &str,
    run_id: &str,
    name: &str,
    args: &Value,
    delta: &mpsc::UnboundedSender<ToolDelta>,
    secret_tools: &[&str],
) -> anyhow::Result<ToolOutcome> {
    debug!(
        msg = "dispatching tool call to the executor",
        session_id = %session_id,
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
    let node = resolve_session_node(store, session_id).await?;
    if node.is_empty() {
        return Ok(ToolOutcome {
            content: json!({ "error": NO_COMPUTE }),
            is_error: true,
        });
    }
    let mut conn = open_connection(tunnels, store.team_id(), &node, session_id).await?;
    write_tool_frame(
        &mut conn,
        &ToolOp::Call {
            run_id: run_id.to_string(),
            tool: name.to_string(),
            args: args.clone(),
            env,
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
                // The node spilled a large result to a file in the session's
                // working copy; the model reads the whole thing with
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
    store: &TeamStore,
    session_id: &str,
    run_id: &str,
) -> anyhow::Result<()> {
    let node = resolve_session_node(store, session_id).await?;
    let mut conn = open_connection(tunnels, store.team_id(), &node, session_id).await?;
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

/// Forwards a permission change to the session's executor. The caller treats
/// transport errors as best-effort: the loop's tool schema gates the
/// permission too.
pub async fn set_executor_permission(
    tunnels: &TunnelRegistry,
    team_id: &TeamId,
    node: &str,
    session_id: &str,
    permission: Permission,
) -> anyhow::Result<()> {
    let mut conn = open_connection(tunnels, team_id, node, session_id).await?;
    write_tool_frame(&mut conn, &ToolOp::SetPermission { permission })
        .await
        .context("failed to send the permission request")?;
    let message = read_tool_frame::<_, ToolMsg>(&mut conn)
        .await
        .context("failed to read the permission response")?
        .context("the node closed the connection while applying the permission")?;
    match message {
        ToolMsg::Ack => Ok(()),
        ToolMsg::Error { message } => {
            anyhow::bail!("executor refused the permission change: {message}")
        }
        other => anyhow::bail!("executor answered the permission change with {other:?}"),
    }
}

/// Resolves the node a session runs on from the store. The session row is the
/// control plane's record of where the session's executor lives.
async fn resolve_session_node(store: &TeamStore, session_id: &str) -> anyhow::Result<String> {
    let session = store
        .get_session(session_id)
        .await
        .with_context(|| format!("failed to look up session {session_id}"))?
        .with_context(|| format!("session {session_id} was not found"))?;
    Ok(session.node)
}

/// Opens a logical connection on the session's node tunnel. `team_id` is the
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
                msg = "the session's node has no live tunnel",
                session_id = %session_id,
                node = %node
            );
            anyhow::bail!("session {session_id} has no live tunnel");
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
    use crate::api::tests::test_team;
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
                        ToolOp::SetPermission { permission } => {
                            permissions.lock().unwrap().push(permission);
                            Some(ToolMsg::Ack)
                        }
                    };
                    if let Some(reply) = reply {
                        let _ = write_tool_frame(&mut conn, &reply).await;
                    }
                });
            }
        });

        (
            TunnelToolExecutor {
                tunnels: Arc::new(tunnels),
                store: store.clone(),
                git_states: Arc::default(),
            },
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
                a_call_marks_the_git_state_stale(tool, json!({})).await,
                "{tool}"
            );
        }
    }

    #[tokio::test]
    async fn an_interrupted_writing_call_marks_the_working_copys_git_state_stale() {
        let hangs = json!({ "hang": true });
        assert!(a_call_marks_the_git_state_stale("edit", hangs).await);
    }

    #[tokio::test]
    async fn a_reading_call_leaves_the_working_copys_git_state_current() {
        for tool in ["file_read", "grep", "glob", "history_read", "echo"] {
            assert!(
                !a_call_marks_the_git_state_stale(tool, json!({})).await,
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
                json!({ "text": "hi" }),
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
                json!({ "command": "cargo build" }),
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
                json!({ "command": "git push", "secrets": ["GITHUB_TOKEN"] }),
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
        let args = json!({ "secrets": ["GITHUB_TOKEN"] });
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
                json!({ "command": "git push", "secrets": ["GHOST_TOKEN"] }),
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
                    json!({ "command": "git push", "secrets": secrets }),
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
                json!({}),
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
                json!({}),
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
                json!({ "exit_code": 3 }),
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
                json!({ "command": "exit 3", "exit_code": 3 }),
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
        let (executor, session_id, _node, cancels, _permissions, _store) = stub_node().await;

        executor.cancel(session_id, "run-9".into()).await.unwrap();

        assert!(
            cancels.lock().unwrap().iter().any(|id| id == "run-9"),
            "the executor never received the cancel operation"
        );
    }

    #[tokio::test]
    async fn set_executor_permission_sends_the_permission_operation() {
        let (executor, session_id, node, _cancels, permissions, _store) = stub_node().await;

        set_executor_permission(
            &executor.tunnels,
            executor.store.team_id(),
            &node,
            &session_id,
            Permission::ReadOnly,
        )
        .await
        .unwrap();

        assert_eq!(
            *permissions.lock().unwrap(),
            vec![Permission::ReadOnly],
            "the executor never received the permission operation"
        );
    }

    #[tokio::test]
    async fn set_executor_permission_fails_on_an_error_reply() {
        let (cp_side, node_side) = tokio::io::duplex(1 << 20);
        let (cp_tunnel, _) = Tunnel::new(cp_side);
        let (node_tunnel, mut opens) = Tunnel::new(node_side);
        let tunnels = TunnelRegistry::new();
        tunnels.register(&test_team(), "node-1", cp_tunnel);
        tokio::spawn(async move {
            while let Some(event) = opens.recv().await {
                let tunnel = node_tunnel.clone();
                tokio::spawn(async move {
                    let Some(mut conn) = tunnel.attach(event.conn_id, event.rx) else {
                        return;
                    };
                    let _ = read_tool_frame::<_, ToolOp>(&mut conn).await;
                    let _ = write_tool_frame(
                        &mut conn,
                        &ToolMsg::Error {
                            message: "no such session".into(),
                        },
                    )
                    .await;
                });
            }
        });

        let error = set_executor_permission(
            &tunnels,
            &test_team(),
            "node-1",
            "ghost",
            Permission::ReadOnly,
        )
        .await
        .expect_err("an error reply must fail the permission change");
        assert!(
            error.to_string().contains("no such session"),
            "the error names the executor's reason: {error}"
        );
    }

    #[tokio::test]
    async fn call_reports_a_missing_node_tunnel_as_no_live_tunnel() {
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
        let executor = TunnelToolExecutor {
            tunnels: Arc::new(TunnelRegistry::new()),
            store: store.clone(),
            git_states: Arc::default(),
        };
        let (delta_tx, _delta_rx) = mpsc::unbounded_channel();

        let error = match executor
            .call(
                session_id.clone(),
                "run-5".into(),
                "echo".into(),
                json!({}),
                delta_tx,
            )
            .await
        {
            Err(bosun_agent::agent_loop::ToolError::Internal(error)) => error,
            Ok(_) => panic!("no tunnel means the call fails"),
        };

        let chain = format!("{error:?}");
        // No error variant distinguishes no-live-tunnel, so the message text is the only handle.
        assert!(
            chain.contains(&format!("session {session_id} has no live tunnel")),
            "the error chain must name the session like a node that is down: {chain}"
        );
    }
}
