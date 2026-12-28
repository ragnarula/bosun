//! Executes tool calls against a session's working copy. One `ExecutorState`
//! lives in the node process per session; tool calls arrive as typed
//! dispatches instead of over HTTP, and the shell runs inside the node's
//! runtime.

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::anyhow;
use bosun_common::crew::MAX_DIFF_LINES;
use bosun_common::secrets::SecretEnv;
use bosun_common::session::Permission;
use bosun_common::tool::SPILL_BYTE_LIMIT;
use futures_util::stream::BoxStream;
use futures_util::stream::unfold;
use serde_json::Value;
use serde_json::json;
use thiserror::Error;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::sync::Notify;
use tokio::sync::RwLock;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::time::Instant;

pub mod git_push;
pub mod git_state;
pub mod tools;

use tools::ToolError;

/// Cap on the total bytes streamed as `Out` events for one shell run. Output
/// past the cap is still drained from the pipes but not forwarded.
const MAX_SHELL_OUTPUT_BYTES: usize = 1 << 20;

/// How long a shell run may take before the executor kills it. A run that
/// blocks forever otherwise parks its session indefinitely with no signal:
/// the turn cannot end while a tool call is outstanding, so the session sits
/// in `running` and looks identical to healthy work. The cap is generous
/// because real builds and test suites are slow, and `timeout_secs` raises it
/// per call up to MAX_SHELL_TIMEOUT_SECS.
const DEFAULT_SHELL_TIMEOUT_SECS: u64 = 600;
const MAX_SHELL_TIMEOUT_SECS: u64 = 3600;
/// The exit code a timed-out run reports, matching GNU `timeout`.
const SHELL_TIMEOUT_EXIT_CODE: i32 = 124;
/// How long a shutting-down node waits for its killed shells to be reaped and
/// for their entries to drop, before it stops waiting and exits anyway.
const SHELL_KILL_WAIT: Duration = Duration::from_secs(5);

/// After the shell exits, keep forwarding buffered output for this long even
/// if a backgrounded grandchild still holds the pipes open.
const DRAIN_GRACE: Duration = Duration::from_millis(500);

/// A session's executor on one machine: every shell run in flight, keyed by
/// its run id. The node owns one state per session, in process. Where a call
/// may work and with what permission come with each call, in a [`Scope`].
pub struct ExecutorState {
    pub running: RwLock<HashMap<String, RunningShell>>,
    /// Set when the node starts shutting down. Nothing new runs after it: the
    /// process that would reap a shell is going away. Its call is not re-issued
    /// by the node coming back — the control plane records the failure it never
    /// saw an answer to, and only a boot that resumes the session runs the call
    /// again.
    shutting_down: AtomicBool,
}

impl std::fmt::Debug for ExecutorState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecutorState").finish_non_exhaustive()
    }
}

/// What one call may reach: the directories on the machine its paths must be
/// under, and the session's permission. On a sandbox the one root is `/`; on
/// a persistent machine they are its browse roots.
#[derive(Debug, Clone)]
pub struct Scope {
    pub roots: Vec<PathBuf>,
    pub permission: Permission,
}

impl Scope {
    /// The root that the absolute `path` is under. The path is normalized
    /// first, so `..` cannot climb out of the root it names; the tool then
    /// resolves it inside that root, which also catches a symlink out.
    pub fn root_for(&self, path: &str) -> Result<&Path, ToolError> {
        let candidate = Path::new(path);
        if !candidate.is_absolute() {
            return Err(ToolError::NotAbsolute {
                path: path.to_string(),
            });
        }
        let normalized = tools::normalize_lexical(candidate);
        self.roots
            .iter()
            .filter(|root| normalized.starts_with(root))
            .max_by_key(|root| root.as_os_str().len())
            .map(PathBuf::as_path)
            .ok_or_else(|| ToolError::OutsideRoots {
                path: path.to_string(),
                roots: self.roots_text(),
            })
    }

    /// The roots as an error names them.
    pub fn roots_text(&self) -> String {
        if self.roots.is_empty() {
            return "none: this machine has no browse roots".to_string();
        }
        self.roots
            .iter()
            .map(|root| root.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The directory `path` names, resolved inside its root.
    fn dir(&self, path: &str) -> Result<PathBuf, ToolError> {
        let root = self.root_for(path)?;
        let dir = tools::resolve_path(root, path)?;
        if !dir.exists() {
            return Err(ToolError::NotFound {
                path: path.to_string(),
            });
        }
        if !dir.is_dir() {
            return Err(ToolError::NotADirectory {
                path: path.to_string(),
            });
        }
        Ok(dir)
    }
}

/// One running shell. The map entry is what a cancel and a session stop look
/// up; the kill signal answers through the shell's owner task, which owns the
/// child, publishes its pid, and reaps it. The entry exists before the child
/// is spawned, so a kill that lands while the shell is starting is not lost;
/// `pid` stays 0 until the owner task publishes the real one.
pub struct RunningShell {
    pub pid: u32,
    kill: Arc<Notify>,
}

impl Default for ExecutorState {
    fn default() -> Self {
        Self::new()
    }
}

impl ExecutorState {
    pub fn new() -> Self {
        Self {
            running: RwLock::new(HashMap::new()),
            shutting_down: AtomicBool::new(false),
        }
    }

    /// Asks a running shell's owner task to kill it. Unknown run ids are a
    /// no-op, so cancelling a finished or never-started run succeeds.
    pub async fn cancel(&self, run_id: &str) {
        let kill = {
            let running = self.running.read().await;
            running.get(run_id).map(|shell| shell.kill.clone())
        };
        if let Some(kill) = kill {
            kill.notify_one();
        }
    }

    /// Stops the executor taking new calls and signals every running shell.
    /// The kills are answered by each shell's owner task, so this returns
    /// before the process groups are gone: a caller that is going down waits
    /// with [`ExecutorState::wait_for_shells`], and a caller that stops one
    /// session uses [`ExecutorState::kill_all_shells`], which does both.
    pub async fn begin_shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        let kills: Vec<Arc<Notify>> = {
            let running = self.running.read().await;
            running.values().map(|shell| shell.kill.clone()).collect()
        };
        for kill in kills {
            kill.notify_one();
        }
    }

    /// The runs still in flight: what a caller waiting for the killed shells to
    /// be reaped has left to look at.
    pub async fn shells_in_flight(&self) -> Vec<String> {
        self.running.read().await.keys().cloned().collect()
    }

    /// Waits, up to `bound`, for the runs to be reaped, and returns the runs
    /// still in flight when it runs out. The caller owns the bound: the node
    /// gives all of its sessions one between them, and a single session stop
    /// gives this one session its own.
    pub async fn wait_for_shells(&self, bound: Duration) -> Vec<String> {
        let deadline = Instant::now() + bound;
        loop {
            let left = self.shells_in_flight().await;
            if left.is_empty() || Instant::now() >= deadline {
                return left;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Kills every running shell. The node calls this when a session stops, so
    /// in-flight shells die with the session instead of outliving it, and on
    /// the way down, where a shell that outlived its node would have nothing
    /// left to report its exit to.
    ///
    /// A shell is killed by its owner task and its entry drops when the run's
    /// stream ends, so this waits for the map to empty: signalling and
    /// returning would leave the process groups alive if the runtime stops
    /// before those tasks run. The wait is bounded, because a run whose stream
    /// nothing is consuming cannot finish its guard. Returns the runs still in
    /// flight when the wait ran out, so the caller can log them: an entry that
    /// is still there is a process group the node is leaving behind.
    pub async fn kill_all_shells(&self) -> Vec<String> {
        self.begin_shutdown().await;
        self.wait_for_shells(SHELL_KILL_WAIT).await
    }
}

/// A terminal answer to one tool call: a JSON result, or the shell's streamed
/// output. Refusals and failures are returned as `ExecutorError` instead.
pub enum CallOutcome {
    Result { content: Value },
    Shell(ShellStream),
}

impl std::fmt::Debug for CallOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CallOutcome::Result { content } => {
                f.debug_struct("Result").field("content", content).finish()
            }
            CallOutcome::Shell(_) => f.debug_struct("Shell").finish_non_exhaustive(),
        }
    }
}

pub type ShellStream = BoxStream<'static, ShellEvent>;

/// One item of a streaming shell run.
#[derive(Debug)]
pub enum ShellEvent {
    Out(String),
    Done(i32),
}

#[derive(Debug, Error)]
pub enum ExecutorError {
    #[error("the node is shutting down")]
    ShuttingDown,
    #[error("unknown tool {tool}")]
    UnknownTool { tool: String },
    #[error("missing or invalid argument {key}")]
    BadArgument { key: &'static str },
    #[error(transparent)]
    Tool(#[from] ToolError),
}

/// A `file_read` range argument: a positive integer, or absent. Zero and
/// non-integers are refused so a model cannot silently read an unintended
/// window.
fn parse_read_arg(args: &Value, key: &'static str) -> Result<Option<usize>, ExecutorError> {
    let Some(value) = args.get(key) else {
        return Ok(None);
    };
    let Some(parsed) = value.as_u64().and_then(|n| usize::try_from(n).ok()) else {
        return Err(ExecutorError::BadArgument { key });
    };
    if parsed < 1 {
        return Err(ExecutorError::BadArgument { key });
    }
    Ok(Some(parsed))
}

/// A string argument, or `BadArgument` naming it.
fn str_arg<'a>(args: &'a Value, key: &'static str) -> Result<&'a str, ExecutorError> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or(ExecutorError::BadArgument { key })
}

/// Runs one tool call within `scope`. Blocking file, directory, and clone
/// tools run on the blocking pool; `git`, `webfetch`, and `shell` are already
/// async over child processes. `env` is set for a `shell` command, a push and
/// a clone only.
pub async fn run_call(
    state: &Arc<ExecutorState>,
    scope: &Scope,
    run_id: &str,
    tool: &str,
    args: &Value,
    env: &SecretEnv,
) -> Result<CallOutcome, ExecutorError> {
    // The node is going down: the process that would reap a shell is leaving.
    // The call is refused rather than started and orphaned; the control plane
    // records the failure, and only a boot that resumes the session re-runs it.
    if state.shutting_down.load(Ordering::SeqCst) {
        return Err(ExecutorError::ShuttingDown);
    }
    let permission = scope.permission;
    if tool == "shell" {
        if permission != Permission::ReadWrite {
            return Err(ToolError::ReadOnly { tool: "shell" }.into());
        }
        let command = str_arg(args, "command")?;
        let dir = scope.dir(str_arg(args, "dir")?)?;
        // Absent, out of range, or the wrong type all fall back to the
        // default: a malformed limit must not mean no limit.
        let timeout_secs = args
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .filter(|secs| (1..=MAX_SHELL_TIMEOUT_SECS).contains(secs))
            .unwrap_or(DEFAULT_SHELL_TIMEOUT_SECS);
        let stream = start_shell(
            state.clone(),
            run_id,
            command,
            &dir,
            env,
            Duration::from_secs(timeout_secs),
        )
        .await?;
        return Ok(CallOutcome::Shell(stream));
    }

    let result = match tool {
        "file_read" => {
            let path = str_arg(args, "path")?.to_string();
            let root = scope.root_for(&path)?.to_path_buf();
            let offset = parse_read_arg(args, "offset")?.unwrap_or(1);
            let limit = parse_read_arg(args, "limit")?;
            let read_path = path.clone();
            // A read at a ref reads history rather than the working copy, so
            // it goes through git and the line window does not apply: the
            // caller asked for the file as that commit has it.
            let content = match args.get("ref").and_then(Value::as_str) {
                Some(git_ref) => tools::read_file_at_ref(&root, &read_path, git_ref).await?,
                None => {
                    run_blocking(&root, move |root| {
                        tools::read_file(root, &read_path, offset, limit)
                    })
                    .await?
                }
            };
            let value = json!({ "content": content });
            // The node judges a result against the spill budget on its
            // serialized text, so a file_read window is capped on that same
            // form: a window that serializes over the budget is refused here
            // rather than ever spilling to a file.
            let serialized = serde_json::to_string(&value).expect("a content value serializes");
            if serialized.len() > SPILL_BYTE_LIMIT {
                return Err(ToolError::ReadTooLarge { path }.into());
            }
            Ok(value)
        }
        "file_write" => {
            if permission != Permission::ReadWrite {
                return Err(ToolError::ReadOnly { tool: "file_write" }.into());
            }
            let path = str_arg(args, "path")?.to_string();
            let Some(content) = args.get("content").and_then(Value::as_str) else {
                return Err(ExecutorError::BadArgument { key: "content" });
            };
            let content = content.to_string();
            let root = scope.root_for(&path)?.to_path_buf();
            run_blocking(&root, move |root| tools::write_file(root, &path, &content))
                .await
                .map(|change| {
                    json!({
                        "created": change.created,
                        "added": change.added,
                        "removed": change.removed,
                    })
                })
        }
        "edit" => {
            if permission != Permission::ReadWrite {
                return Err(ToolError::ReadOnly { tool: "edit" }.into());
            }
            let path = str_arg(args, "path")?.to_string();
            let (Some(old), Some(new)) = (
                args.get("old").and_then(Value::as_str),
                args.get("new").and_then(Value::as_str),
            ) else {
                return Err(ExecutorError::BadArgument { key: "old or new" });
            };
            let (old, new) = (old.to_string(), new.to_string());
            let root = scope.root_for(&path)?.to_path_buf();
            run_blocking(&root, move |root| tools::edit(root, &path, &old, &new))
                .await
                .map(|change| {
                    json!({
                        "replaced": true,
                        "added": change.added,
                        "removed": change.removed,
                    })
                })
        }
        "grep" => {
            let pattern = str_arg(args, "pattern")?.to_string();
            let path = str_arg(args, "path")?.to_string();
            let root = scope.root_for(&path)?.to_path_buf();
            run_blocking(&root, move |root| tools::grep(root, &pattern, Some(&path)))
                .await
                .map(|matches| json!({ "matches": matches }))
        }
        "glob" => {
            let pattern = str_arg(args, "pattern")?.to_string();
            let dir = scope.dir(str_arg(args, "dir")?)?;
            run_blocking(&dir, move |dir| tools::glob(dir, &pattern))
                .await
                .map(|paths| json!({ "paths": paths }))
        }
        "history_read" => {
            let Some(op) = args.get("op").and_then(Value::as_str) else {
                return Err(ExecutorError::BadArgument { key: "op" });
            };
            let dir = scope.dir(str_arg(args, "path")?)?;
            let paths: Vec<String> = args
                .get("paths")
                .and_then(Value::as_array)
                .map(|values| {
                    values
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let git_ref = args.get("ref").and_then(Value::as_str);
            let summary = args
                .get("summary")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|value| value as usize);
            let grep = args.get("grep").and_then(Value::as_str);
            let author = args.get("author").and_then(Value::as_str);
            let output = tools::read_history(
                &dir,
                tools::HistoryQuery {
                    op,
                    paths: &paths,
                    git_ref,
                    summary,
                    limit,
                    grep,
                    author,
                },
            )
            .await?;
            Ok(serde_json::to_value(output).expect("history output serializes"))
        }
        "webfetch" => {
            let url = str_arg(args, "url")?;
            tools::webfetch(url)
                .await
                .map_err(ExecutorError::from)
                .map(|content| json!({ "content": content }))
        }
        // The control plane's own operations follow. None is a model tool,
        // and the session's permission does not gate them: a read-only
        // session sets up its workspaces too, and the reader pushes.
        "make_workspace" => {
            let path = str_arg(args, "path")?.to_string();
            let root = scope.root_for(&path)?.to_path_buf();
            run_blocking(&root, move |root| tools::make_workspace(root, &path))
                .await
                .map(|(dir, made)| json!({ "path": dir.display().to_string(), "made": made }))
        }
        "clone" => {
            let workspace = str_arg(args, "workspace")?;
            let repo_url = str_arg(args, "repo_url")?;
            let name = str_arg(args, "name")?;
            let git_ref = args.get("ref").and_then(Value::as_str);
            let root = scope.root_for(workspace)?;
            tools::clone_repo(root, workspace, repo_url, git_ref, name, env)
                .await
                .map_err(ExecutorError::from)
                .map(|cloned| {
                    json!({
                        "path": cloned.dir.display().to_string(),
                        "standards": cloned.standards,
                    })
                })
        }
        "remove" => {
            let path = str_arg(args, "path")?.to_string();
            let root = scope.root_for(&path)?.to_path_buf();
            let roots = scope.roots.clone();
            run_blocking(&root, move |root| tools::remove_dir(root, &roots, &path))
                .await
                .map(|()| json!({ "removed": true }))
        }
        // A read of a clone for the Edits view.
        "git_state" => {
            let dir = scope.dir(str_arg(args, "dir")?)?;
            git_state::read_git_state(&dir)
                .await
                .map_err(ExecutorError::from)
                .map(|state| serde_json::to_value(state).expect("git state serializes"))
        }
        // The reader's Push from the Edits view.
        "git_push" => {
            let dir = scope.dir(str_arg(args, "dir")?)?;
            git_push::push_branch(&dir, env)
                .await
                .map_err(ExecutorError::from)
                .map(|outcome| serde_json::to_value(outcome).expect("a push outcome serializes"))
        }
        // One file's diff for the Edits view; `path` is inside the clone.
        "git_diff" => {
            let dir = scope.dir(str_arg(args, "dir")?)?;
            let path = str_arg(args, "path")?;
            git_state::read_file_diff(&dir, path, MAX_DIFF_LINES)
                .await
                .map_err(ExecutorError::from)
                .map(|diff| serde_json::to_value(diff).expect("a file diff serializes"))
        }
        _ => {
            return Err(ExecutorError::UnknownTool {
                tool: tool.to_string(),
            });
        }
    };
    result.map(|content| CallOutcome::Result { content })
}

/// Runs one synchronous tool implementation on the blocking pool. Every
/// session's tools share the node's runtime, so file system work must not
/// occupy a runtime worker.
async fn run_blocking<T, F>(dir: &Path, f: F) -> Result<T, ExecutorError>
where
    T: Send + 'static,
    F: FnOnce(&Path) -> Result<T, ToolError> + Send + 'static,
{
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || f(&dir))
        .await
        .map_err(|error| ToolError::Internal(anyhow!(error)))?
        .map_err(ExecutorError::from)
}

/// One streamed shell output line, or a signal that a pipe was drained.
enum ShellMsg {
    Out(String),
    ReaderDone,
}

/// Owns the shell's kill signal for the lifetime of the streamed run. On drop
/// it asks the owner task to kill the shell and removes the run from the
/// running map, so an aborted consumer leaks nothing. The guard never signals
/// a pid itself: the owner task owns the child and reaps it, so no kill can
/// target a reaped pid.
struct ShellGuard {
    kill: Arc<Notify>,
    state: Arc<ExecutorState>,
    run_id: String,
}

impl Drop for ShellGuard {
    fn drop(&mut self) {
        self.kill.notify_one();
        let state = self.state.clone();
        let run_id = self.run_id.clone();
        tokio::spawn(async move {
            state.running.write().await.remove(&run_id);
        });
    }
}

/// Kills a shell's process group. Called only by the owner task while the
/// child is still alive, so the group it names cannot have been reused. On
/// Unix the shell runs in its own session (setsid), so the group is confined
/// to the shell and its children; on Windows taskkill with /T covers the
/// tree. Pids at or below 1 are refused: `killpg(-1)` would reach every
/// process the caller can signal and `killpg(-0)` would reach the caller's
/// own group.
async fn kill_group(pgid: u32) {
    if pgid <= 1 {
        return;
    }
    #[cfg(unix)]
    {
        // A direct killpg is used rather than the `kill` command: some
        // systems' /usr/bin/kill parses the negative-group form as a signal
        // number, so `kill -KILL -<pgid>` can signal the wrong group (or
        // none) while reporting success.
        unsafe {
            libc::killpg(pgid as i32, libc::SIGKILL);
        }
    }
    #[cfg(windows)]
    {
        let _ = tokio::process::Command::new("taskkill")
            .args(["/PID", &pgid.to_string(), "/T", "/F"])
            .stderr(Stdio::null())
            .status()
            .await;
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pgid;
    }
}

/// Read a pipe until it closes, coalescing chunks into newline-terminated
/// lines and sending each as an Out message, then a ReaderDone signal. Once
/// the total streamed output passes MAX_SHELL_OUTPUT_BYTES, lines are dropped
/// instead of sent, but the pipe keeps being drained so the process is not
/// blocked.
async fn pump(
    mut reader: impl AsyncRead + Unpin,
    tx: mpsc::Sender<ShellMsg>,
    total: Arc<AtomicUsize>,
) {
    let mut buf = [0u8; 8192];
    let mut pending = String::new();
    loop {
        let n = match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        pending.push_str(&String::from_utf8_lossy(&buf[..n]));
        while let Some(index) = pending.find('\n') {
            let line: String = pending.drain(..=index).collect();
            let seen = total.fetch_add(line.len(), Ordering::Relaxed);
            if seen < MAX_SHELL_OUTPUT_BYTES && tx.send(ShellMsg::Out(line)).await.is_err() {
                return;
            }
        }
    }
    if !pending.is_empty() {
        let seen = total.fetch_add(pending.len(), Ordering::Relaxed);
        if seen < MAX_SHELL_OUTPUT_BYTES && tx.send(ShellMsg::Out(pending)).await.is_err() {
            return;
        }
    }
    let _ = tx.send(ShellMsg::ReaderDone).await;
}

/// Spawns one shell and returns its streamed events. The run is registered
/// before the child is spawned, so a cancel or session stop that lands while
/// the shell is still starting already finds the run, and the shell dies with
/// it instead of surviving orphaned. The shell inherits the node's
/// environment, and `env` adds to it for this command only.
async fn start_shell(
    state: Arc<ExecutorState>,
    run_id: &str,
    command: &str,
    dir: &Path,
    env: &SecretEnv,
    timeout: Duration,
) -> Result<ShellStream, ExecutorError> {
    let mut shell = tokio::process::Command::new("sh");
    shell
        .arg("-c")
        .arg(command)
        .envs(&env.0)
        .current_dir(dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        // The shell becomes a session leader (own session, own process
        // group), so a group kill is confined to the shell and its children
        // and terminal signals from the node's session never reach it.
        unsafe {
            shell.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    // Register the run before the child exists: a cancel or session stop that
    // lands in the window between spawn and registration must not find nothing
    // and leave an orphaned shell behind. The placeholder pid is 0, which the
    // owner task replaces once the child exists; kill_group refuses pids at or
    // below 1, so nothing can ever signal the placeholder.
    // The registration re-checks the shutdown flag under the lock the
    // shutdown's snapshot takes. A call that passed the check at the top of
    // `run_call` and then lost the race to a shutdown would otherwise register
    // after that snapshot, and nothing would ever signal it: its shell would
    // outlive the node.
    let kill_signal = Arc::new(Notify::new());
    {
        let mut running = state.running.write().await;
        if state.shutting_down.load(Ordering::SeqCst) {
            return Err(ExecutorError::ShuttingDown);
        }
        running.insert(
            run_id.to_string(),
            RunningShell {
                pid: 0,
                kill: kill_signal.clone(),
            },
        );
    }

    let mut child = match shell.spawn() {
        Ok(child) => child,
        Err(error) => {
            // The shell never started; drop the placeholder so the running
            // map keeps naming only live runs.
            state.running.write().await.remove(run_id);
            return Err(ToolError::Internal(anyhow!(error)).into());
        }
    };
    let Some(pid) = child.id() else {
        state.running.write().await.remove(run_id);
        return Err(ToolError::Internal(anyhow!("spawned shell reported no pid")).into());
    };
    let stdout = child.stdout.take().expect("shell stdout is piped");
    let stderr = child.stderr.take().expect("shell stderr is piped");

    // One task owns the child: it publishes the pid, reaps the child, and
    // answers kill requests. Killing happens here, while the child is alive
    // and its pid is still allocated, so the process group it signals is this
    // shell's own and cannot have been reused by another process.
    let (tx, rx) = mpsc::channel::<ShellMsg>(64);
    let (exit_tx, exit_rx) = oneshot::channel();
    tokio::spawn({
        let kill_signal = kill_signal.clone();
        let state = state.clone();
        let run_id = run_id.to_string();
        // A clone so the timeout can say why the run ended. The stream ends on
        // the exit code and the readers' own done frames, not on this channel
        // closing, so holding a sender here cannot stall it.
        let notice = tx.clone();
        async move {
            // A pid visible in the running map always belongs to a child this
            // task is about to reap. The entry can already be gone when a kill
            // landed before the spawn and the stream ended before this task
            // ran; there is nothing to publish then.
            if let Some(entry) = state.running.write().await.get_mut(&run_id) {
                entry.pid = pid;
            }
            let code = tokio::select! {
                _ = kill_signal.notified() => {
                    if child.try_wait().ok().flatten().is_none() {
                        kill_group(pid).await;
                    }
                    child.kill().await.ok();
                    child.wait().await.ok().and_then(|status| status.code()).unwrap_or(-1)
                }
                // The run outlived its limit. Report before killing, so the
                // output the model reads ends with the reason it stopped
                // rather than going silent at an arbitrary point.
                _ = tokio::time::sleep(timeout) => {
                    let secs = timeout.as_secs();
                    let _ = notice
                        .send(ShellMsg::Out(format!(
                            "shell: timed out after {secs}s and was killed; \
                             pass a larger timeout_secs if the command needs longer"
                        )))
                        .await;
                    if child.try_wait().ok().flatten().is_none() {
                        kill_group(pid).await;
                    }
                    child.kill().await.ok();
                    child.wait().await.ok();
                    SHELL_TIMEOUT_EXIT_CODE
                }
                status = child.wait() => status.ok().and_then(|status| status.code()).unwrap_or(-1),
            };
            let _ = exit_tx.send(code);
        }
    });

    let total = Arc::new(AtomicUsize::new(0));
    tokio::spawn(pump(stdout, tx.clone(), total.clone()));
    tokio::spawn(pump(stderr, tx, total));

    let guard = ShellGuard {
        kill: kill_signal,
        state: state.clone(),
        run_id: run_id.to_string(),
    };
    let stream = unfold(
        StreamState {
            rx,
            exit: exit_rx,
            _guard: guard,
            readers_left: 2,
            rx_closed: false,
            exit_code: None,
            drain_deadline: None,
            done_sent: false,
        },
        stream_step,
    );
    Ok(Box::pin(stream))
}

/// Mutable state threaded through the streamed events of one shell run.
/// `_guard` is held only for its Drop side effect: killing the process group
/// and removing the run when the stream ends.
struct StreamState {
    rx: mpsc::Receiver<ShellMsg>,
    exit: oneshot::Receiver<i32>,
    _guard: ShellGuard,
    /// Pipes that have not EOF'd yet (stdout and stderr).
    readers_left: usize,
    rx_closed: bool,
    exit_code: Option<i32>,
    /// When the shell exited but the pipes are still open, the moment after
    /// which the stream ends regardless.
    drain_deadline: Option<tokio::time::Instant>,
    done_sent: bool,
}

async fn stream_step(mut st: StreamState) -> Option<(ShellEvent, StreamState)> {
    loop {
        if st.done_sent {
            return None;
        }
        // Both pipes drained and the shell exited: done.
        if st.exit_code.is_some() && st.readers_left == 0 {
            st.done_sent = true;
            return Some((ShellEvent::Done(st.exit_code.unwrap_or(-1)), st));
        }
        // The shell exited but a backgrounded grandchild may still hold the
        // pipes open; after the grace period end the stream regardless.
        if let Some(deadline) = st.drain_deadline
            && tokio::time::Instant::now() >= deadline
        {
            st.done_sent = true;
            return Some((ShellEvent::Done(st.exit_code.unwrap_or(-1)), st));
        }
        let drain = st.drain_deadline;
        tokio::select! {
            biased;
            msg = st.rx.recv(), if !st.rx_closed => {
                match msg {
                    Some(ShellMsg::Out(text)) => {
                        return Some((ShellEvent::Out(text), st));
                    }
                    Some(ShellMsg::ReaderDone) => {
                        st.readers_left = st.readers_left.saturating_sub(1);
                    }
                    None => {
                        st.rx_closed = true;
                        st.readers_left = 0;
                    }
                }
            }
            code = &mut st.exit, if st.exit_code.is_none() => {
                st.exit_code = Some(code.unwrap_or(-1));
                if st.drain_deadline.is_none() {
                    st.drain_deadline = Some(tokio::time::Instant::now() + DRAIN_GRACE);
                }
            }
            _ = tokio::time::sleep_until(
                drain.unwrap_or_else(tokio::time::Instant::now),
            ),
                if drain.is_some() =>
            {
                // The deadline elapsed; the top of the loop emits done.
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use bosun_test_support::init_repo;
    use bosun_test_support::stub_backend;
    use futures_util::StreamExt;

    use super::*;

    /// An executor whose one root is a test directory.
    #[derive(Clone)]
    struct Exec {
        state: Arc<ExecutorState>,
        scope: Scope,
        dir: PathBuf,
    }

    impl std::ops::Deref for Exec {
        type Target = Arc<ExecutorState>;

        fn deref(&self) -> &Self::Target {
            &self.state
        }
    }

    fn state(dir: &Path, permission: Permission) -> Exec {
        let dir = dir.canonicalize().unwrap();
        Exec {
            state: Arc::new(ExecutorState::new()),
            scope: Scope {
                roots: vec![dir.clone()],
                permission,
            },
            dir,
        }
    }

    /// The tests write paths relative to the test directory, and leave out
    /// the directory a tool runs in: this makes them absolute, as the model
    /// writes them, and names the test directory.
    fn absolute(exec: &Exec, tool: &str, mut args: Value) -> Value {
        let Some(object) = args.as_object_mut() else {
            return args;
        };
        for key in ["path", "dir"] {
            if let Some(Value::String(path)) = object.get(key)
                && !path.starts_with('/')
            {
                let joined = exec.dir.join(path).display().to_string();
                object.insert(key.to_string(), Value::String(joined));
            }
        }
        let needs = match tool {
            "shell" | "glob" | "git_state" | "git_push" | "git_diff" => Some("dir"),
            "grep" | "history_read" => Some("path"),
            _ => None,
        };
        if let Some(key) = needs
            && !object.contains_key(key)
        {
            object.insert(key.to_string(), json!(exec.dir.display().to_string()));
        }
        args
    }

    /// Runs one tool call and returns the outcome.
    async fn call(
        state: &Exec,
        run_id: &str,
        tool: &str,
        args: Value,
    ) -> Result<CallOutcome, ExecutorError> {
        let args = absolute(state, tool, args);
        run_call(
            &state.state,
            &state.scope,
            run_id,
            tool,
            &args,
            &SecretEnv::default(),
        )
        .await
    }

    /// Asserts a call failed and returns its error.
    async fn call_error(state: &Exec, run_id: &str, tool: &str, args: Value) -> ExecutorError {
        match call(state, run_id, tool, args).await {
            Err(error) => error,
            Ok(_) => panic!("the {tool} call must fail"),
        }
    }

    /// Runs a shell command and collects its whole event stream.
    async fn shell_events(state: &Exec, run_id: &str, command: &str) -> Vec<ShellEvent> {
        let outcome = call(state, run_id, "shell", json!({ "command": command }))
            .await
            .expect("shell call should start");
        let CallOutcome::Shell(stream) = outcome else {
            panic!("shell must stream");
        };
        stream.collect().await
    }

    /// A name the node's own environment does not set, so a run without the
    /// secret finds the variable unset.
    const TEST_SECRET: &str = "BOSUN_TEST_SECRET_VALUE";

    #[tokio::test]
    async fn a_shell_call_sees_its_secrets_and_a_call_without_them_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path(), Permission::ReadWrite);
        let command = format!("printf '%s' \"${{{TEST_SECRET}-unset}}\"");
        let env = SecretEnv([(TEST_SECRET.to_string(), "ghp_value123".to_string())].into());

        let with = run_call(
            &state.state,
            &state.scope,
            "run-1",
            "shell",
            &absolute(&state, "shell", json!({ "command": command })),
            &env,
        )
        .await
        .expect("shell call should start");
        let CallOutcome::Shell(stream) = with else {
            panic!("shell must stream");
        };
        let events: Vec<ShellEvent> = stream.collect().await;
        assert!(out_contains(&events, "ghp_value123"));

        let without = shell_events(&state, "run-2", &command).await;
        assert!(out_contains(&without, "unset"));
        assert!(!out_contains(&without, "ghp_value123"));
    }

    /// The secrets are set on top of the node's environment, not instead of
    /// it.
    #[tokio::test]
    async fn a_shell_call_with_secrets_keeps_the_node_environment() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path(), Permission::ReadWrite);
        let env = SecretEnv([(TEST_SECRET.to_string(), "ghp_value123".to_string())].into());

        let outcome = run_call(
            &state.state,
            &state.scope,
            "run-1",
            "shell",
            &absolute(
                &state,
                "shell",
                json!({ "command": "printf '%s' \"$PATH\"" }),
            ),
            &env,
        )
        .await
        .expect("shell call should start");
        let CallOutcome::Shell(stream) = outcome else {
            panic!("shell must stream");
        };
        let events: Vec<ShellEvent> = stream.collect().await;
        let path = std::env::var("PATH").unwrap();
        assert!(out_contains(&events, &path));
    }

    fn out_contains(events: &[ShellEvent], needle: &str) -> bool {
        events
            .iter()
            .any(|event| matches!(event, ShellEvent::Out(text) if text.contains(needle)))
    }

    fn done_code(events: &[ShellEvent]) -> i32 {
        events
            .iter()
            .find_map(|event| match event {
                ShellEvent::Done(code) => Some(*code),
                ShellEvent::Out(_) => None,
            })
            .expect("the stream must end with a done event")
    }

    /// Waits until the shell's owner task has published the child's pid. The
    /// running map registers the run with pid 0 before the child exists, so a
    /// real pid is the signal that the shell is up.
    async fn wait_for_pid(state: &Exec, run_id: &str) -> u32 {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let pid = state
                .running
                .read()
                .await
                .get(run_id)
                .map(|shell| shell.pid)
                .unwrap_or(0);
            if pid > 0 {
                return pid;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("the shell {run_id} never published its pid");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn file_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path(), Permission::ReadWrite);

        let outcome = call(
            &state,
            "run-1",
            "file_write",
            json!({ "path": "hello.txt", "content": "hi there" }),
        )
        .await
        .expect("write should succeed");
        assert!(matches!(
            outcome,
            CallOutcome::Result { content }
                if content == json!({ "created": true, "added": 1, "removed": 0 })
        ));

        let outcome = call(&state, "run-2", "file_read", json!({ "path": "hello.txt" }))
            .await
            .expect("read should succeed");
        let CallOutcome::Result { content } = outcome else {
            panic!("file_read must not stream");
        };
        assert_eq!(content, json!({ "content": "hi there" }));
    }

    #[tokio::test]
    async fn edit_replaces_and_errors_on_missing_old() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path(), Permission::ReadWrite);

        call(
            &state,
            "run-1",
            "file_write",
            json!({ "path": "f.txt", "content": "hello world" }),
        )
        .await
        .unwrap();

        let outcome = call(
            &state,
            "run-2",
            "edit",
            json!({ "path": "f.txt", "old": "world", "new": "there" }),
        )
        .await
        .expect("edit should succeed");
        assert!(matches!(outcome, CallOutcome::Result { content } if content["replaced"] == true));

        let outcome = call(&state, "run-3", "file_read", json!({ "path": "f.txt" }))
            .await
            .unwrap();
        let CallOutcome::Result { content } = outcome else {
            panic!("file_read must not stream");
        };
        assert_eq!(content["content"], "hello there");

        let error = call_error(
            &state,
            "run-4",
            "edit",
            json!({ "path": "f.txt", "old": "absent", "new": "x" }),
        )
        .await;
        assert!(matches!(
            error,
            ExecutorError::Tool(ToolError::OldTextNotFound)
        ));
    }

    #[tokio::test]
    async fn read_only_refuses_mutating_tools() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        std::fs::write(dir.path().join("needle.txt"), "needle").unwrap();
        let state = state(dir.path(), Permission::ReadOnly);

        for (tool, args) in [
            ("shell", json!({ "command": "echo hi" })),
            ("file_write", json!({ "path": "f.txt", "content": "x" })),
            ("edit", json!({ "path": "f.txt", "old": "a", "new": "b" })),
        ] {
            let error = call_error(&state, "run-1", tool, args).await;
            assert!(
                matches!(error, ExecutorError::Tool(ToolError::ReadOnly { .. })),
                "tool {tool}"
            );
        }

        assert!(
            call(
                &state,
                "run-2",
                "file_read",
                json!({ "path": "needle.txt" })
            )
            .await
            .is_ok()
        );
        assert!(
            call(&state, "run-3", "history_read", json!({ "op": "status" }))
                .await
                .is_ok()
        );
        assert!(
            call(&state, "run-4", "grep", json!({ "pattern": "needle" }))
                .await
                .is_ok()
        );
        assert!(
            call(&state, "run-5", "glob", json!({ "pattern": "*" }))
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn shell_streams_output_and_exit_code() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path(), Permission::ReadWrite);

        let events = shell_events(&state, "run-echo", "echo hello").await;
        assert!(
            out_contains(&events, "hello"),
            "echo hello should stream its output"
        );
        assert_eq!(done_code(&events), 0, "echo hello exits 0");

        let events = shell_events(&state, "run-exit", "exit 3").await;
        assert_eq!(done_code(&events), 3, "exit 3 ends with code 3");
    }

    #[tokio::test]
    async fn cancel_kills_the_shells_children_too() {
        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().unwrap();
            let state = state(dir.path(), Permission::ReadWrite);
            let run_id = "run-tree";
            let outcome = call(
                &state,
                run_id,
                "shell",
                json!({ "command": "sleep 27 & wait" }),
            )
            .await
            .expect("shell should start");
            let CallOutcome::Shell(stream) = outcome else {
                panic!("shell must stream");
            };

            let grandchild_running = || async {
                std::process::Command::new("pgrep")
                    .args(["-f", "sleep 27"])
                    .status()
                    .map(|status| status.success())
                    .unwrap_or(false)
            };
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while !grandchild_running().await {
                if tokio::time::Instant::now() >= deadline {
                    panic!("the shell's child never started");
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }

            let collector = tokio::spawn(async move { stream.collect::<Vec<_>>().await });
            state.cancel(run_id).await;

            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while grandchild_running().await {
                if tokio::time::Instant::now() >= deadline {
                    panic!("the shell's child survived the cancel");
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            let events = tokio::time::timeout(Duration::from_secs(5), collector)
                .await
                .expect("the stream must end after the cancel")
                .unwrap();
            assert_eq!(done_code(&events), -1, "a cancelled shell ends with -1");
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            loop {
                if state.running.read().await.is_empty() {
                    break;
                }
                if tokio::time::Instant::now() >= deadline {
                    panic!("the run was not removed from the running map");
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }

    /// A command that would block forever is killed at its limit. Without
    /// this the run never answers, and a session cannot end a turn while a
    /// tool call is outstanding, so it parks indefinitely looking healthy.
    #[tokio::test]
    async fn a_shell_run_past_its_timeout_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path(), Permission::ReadWrite);

        let outcome = call(
            &state,
            "run-hang",
            "shell",
            json!({ "command": "sleep 30", "timeout_secs": 1 }),
        )
        .await
        .expect("shell should start");
        let CallOutcome::Shell(stream) = outcome else {
            panic!("shell must stream");
        };

        let events = tokio::time::timeout(Duration::from_secs(10), stream.collect::<Vec<_>>())
            .await
            .expect("the stream must end at the timeout");
        assert_eq!(
            done_code(&events),
            SHELL_TIMEOUT_EXIT_CODE,
            "a timed-out shell reports 124"
        );
        let text: String = events
            .iter()
            .filter_map(|event| match event {
                ShellEvent::Out(line) => Some(line.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            text.contains("timed out after 1s"),
            "the output should say why the run ended, got {text:?}"
        );
    }

    /// The limit is not opt-in. A call that names no `timeout_secs`, or names
    /// a malformed one, still gets the default rather than running unbounded.
    #[test]
    fn a_missing_or_malformed_timeout_falls_back_to_the_default() {
        let parse = |args: &Value| {
            args.get("timeout_secs")
                .and_then(Value::as_u64)
                .filter(|secs| (1..=MAX_SHELL_TIMEOUT_SECS).contains(secs))
                .unwrap_or(DEFAULT_SHELL_TIMEOUT_SECS)
        };
        assert_eq!(parse(&json!({})), DEFAULT_SHELL_TIMEOUT_SECS, "absent");
        assert_eq!(
            parse(&json!({"timeout_secs": 0})),
            DEFAULT_SHELL_TIMEOUT_SECS,
            "zero"
        );
        assert_eq!(
            parse(&json!({"timeout_secs": 99_999})),
            DEFAULT_SHELL_TIMEOUT_SECS,
            "over the maximum"
        );
        assert_eq!(
            parse(&json!({"timeout_secs": "600"})),
            DEFAULT_SHELL_TIMEOUT_SECS,
            "wrong type"
        );
        assert_eq!(
            parse(&json!({"timeout_secs": 45})),
            45,
            "a valid override is kept"
        );
        assert_eq!(
            parse(&json!({"timeout_secs": MAX_SHELL_TIMEOUT_SECS})),
            MAX_SHELL_TIMEOUT_SECS,
            "the maximum is allowed"
        );
    }

    /// A run inside its limit is untouched, so the cap costs a normal command
    /// nothing.
    #[tokio::test]
    async fn a_shell_run_inside_its_timeout_is_not_killed() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path(), Permission::ReadWrite);

        let outcome = call(
            &state,
            "run-quick",
            "shell",
            json!({ "command": "echo done", "timeout_secs": 30 }),
        )
        .await
        .expect("shell should start");
        let CallOutcome::Shell(stream) = outcome else {
            panic!("shell must stream");
        };

        let events = tokio::time::timeout(Duration::from_secs(10), stream.collect::<Vec<_>>())
            .await
            .expect("the stream must end when the command exits");
        assert_eq!(done_code(&events), 0, "a command inside its limit exits 0");
    }

    #[tokio::test]
    async fn shell_cancel_kills_the_command() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path(), Permission::ReadWrite);
        let run_id = "run-sleep";

        let outcome = call(&state, run_id, "shell", json!({ "command": "sleep 30" }))
            .await
            .expect("shell should start");
        let CallOutcome::Shell(stream) = outcome else {
            panic!("shell must stream");
        };

        // The run is registered before the stream is returned, so the cancel
        // can go out before anything has been consumed.
        let collector = tokio::spawn(stream.collect::<Vec<_>>());
        state.cancel(run_id).await;

        let events = tokio::time::timeout(Duration::from_secs(5), collector)
            .await
            .expect("the stream must end after the cancel")
            .unwrap();
        assert_eq!(
            done_code(&events),
            -1,
            "a cancelled shell should end with exit code -1"
        );
    }

    /// A cancel that lands while the shell is still starting — after the run
    /// is registered but before `run_call` has returned the stream — kills it.
    /// The run is registered before the child is spawned, so no cancel can
    /// land in a window that finds nothing and leaves the shell orphaned.
    #[tokio::test]
    async fn a_cancel_while_the_shell_is_starting_still_kills_it() {
        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().unwrap();
            let state = state(dir.path(), Permission::ReadWrite);
            let run_id = "run-starting";

            let outcome = tokio::spawn({
                let state = state.clone();
                async move { call(&state, run_id, "shell", json!({ "command": "sleep 71" })).await }
            });

            // The run is registered before the child is spawned, so the cancel
            // below can go out while the shell is still starting.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            loop {
                if state.running.read().await.contains_key(run_id) {
                    break;
                }
                if tokio::time::Instant::now() >= deadline {
                    panic!("the run was never registered");
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            state.cancel(run_id).await;

            // The caller still receives the run, ended like a cancelled one.
            let outcome = tokio::time::timeout(Duration::from_secs(5), outcome)
                .await
                .expect("the shell call must complete within 5 seconds")
                .expect("the shell call task must not panic")
                .expect("the shell call should start");
            let CallOutcome::Shell(stream) = outcome else {
                panic!("shell must stream");
            };
            let events = tokio::time::timeout(Duration::from_secs(5), stream.collect::<Vec<_>>())
                .await
                .expect("the stream must end after the cancel");
            assert_eq!(done_code(&events), -1, "a cancelled shell ends with -1");

            // Nothing survives the cancel: the run is deregistered and the
            // shell's process group is gone.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            loop {
                if state.running.read().await.is_empty() && !process_exists("sleep 71") {
                    break;
                }
                if tokio::time::Instant::now() >= deadline {
                    panic!("the shell survived the cancel that arrived while it was starting");
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }

    #[tokio::test]
    async fn shell_caps_streamed_output_at_1_mib() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path(), Permission::ReadWrite);

        let events = shell_events(
            &state,
            "run-cap",
            "yes xxxxxxxxxxxxxxxxxxxx | head -c 2000000",
        )
        .await;
        let out_bytes: usize = events
            .iter()
            .filter_map(|event| match event {
                ShellEvent::Out(text) => Some(text.len()),
                ShellEvent::Done(_) => None,
            })
            .sum();
        assert!(
            out_bytes <= MAX_SHELL_OUTPUT_BYTES + 64,
            "streamed {out_bytes} bytes, cap is {MAX_SHELL_OUTPUT_BYTES}"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, ShellEvent::Done(_))),
            "a capped stream must still end with a done event"
        );
    }

    #[tokio::test]
    async fn shell_stream_ends_when_backgrounded_grandchild_holds_pipes() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path(), Permission::ReadWrite);

        let events = tokio::time::timeout(
            Duration::from_secs(10),
            shell_events(&state, "run-bg", "sleep 100 & echo started"),
        )
        .await
        .expect("the stream must end despite the backgrounded grandchild");
        assert!(
            out_contains(&events, "started"),
            "expected the backgrounded command's output"
        );
        assert_eq!(done_code(&events), 0, "expected done with exit 0");
    }

    #[tokio::test]
    async fn kill_group_never_broadcasts_or_targets_system_pids() {
        #[cfg(unix)]
        {
            let mut child = tokio::process::Command::new("sleep")
                .arg("30")
                .spawn()
                .unwrap();
            let pid = child.id().unwrap();
            // If the guard were absent, `kill -KILL -1` would signal every
            // process this test can reach, killing `sleep` too.
            kill_group(0).await;
            kill_group(1).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            let alive = std::process::Command::new("kill")
                .args(["-0", &pid.to_string()])
                .status()
                .map(|status| status.success())
                .unwrap_or(false);
            assert!(
                alive,
                "pid 0 and 1 must never be signalled as a process group"
            );
            child.kill().await.unwrap();
            child.wait().await.unwrap();
        }
    }

    /// The shutdown flag is checked again under the registration lock: a call
    /// that passed the first check and then lost the race to a shutdown is
    /// refused, rather than registering after the shutdown's snapshot, where
    /// nothing would ever signal it and its shell would outlive the node.
    ///
    /// The window is held open deliberately: the test holds the running map's
    /// write lock, so the call parks between its flag check and its
    /// registration while the shutdown sets the flag and waits its turn.
    #[tokio::test]
    async fn a_call_that_races_the_shutdown_is_refused_not_orphaned() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path(), Permission::ReadWrite);
        let held = state.running.write().await;
        let calling = {
            let state = state.clone();
            tokio::spawn(async move {
                call(&state, "run-1", "shell", json!({ "command": "sleep 30" })).await
            })
        };
        // The call has passed the flag check and is parked on the map.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let shutdown = {
            let state = state.clone();
            tokio::spawn(async move { state.begin_shutdown().await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(held);
        shutdown.await.unwrap();

        let outcome = calling.await.unwrap();
        assert!(
            matches!(outcome, Err(ExecutorError::ShuttingDown)),
            "a call that lost the race is refused rather than started: {outcome:?}"
        );
        assert!(
            state.shells_in_flight().await.is_empty(),
            "and nothing registers after the shutdown's snapshot"
        );
    }

    #[tokio::test]
    async fn dropping_the_stream_kills_the_shell_and_empties_running() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path(), Permission::ReadWrite);
        let run_id = "run-abort";

        let outcome = call(&state, run_id, "shell", json!({ "command": "sleep 45" }))
            .await
            .expect("shell should start");
        let CallOutcome::Shell(stream) = outcome else {
            panic!("shell must stream");
        };
        let pid = wait_for_pid(&state, run_id).await;

        // Dropping the stream without consuming it closes the run; the guard
        // must kill the shell and empty the running map.
        drop(stream);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if state.running.read().await.is_empty() {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("running map was not emptied after the stream was dropped");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // The process group is dead. Poll `kill -0` because the wait task may
        // take a moment to reap the killed shell.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let alive = std::process::Command::new("kill")
                .arg("-0")
                .arg(pid.to_string())
                .status()
                .map(|status| status.success())
                .unwrap_or(false);
            if !alive {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("shell process {pid} is still alive after the stream was dropped");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn kill_all_shells_kills_every_running_run() {
        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().unwrap();
            let state = state(dir.path(), Permission::ReadWrite);

            let mut collectors = Vec::new();
            for (run_id, command) in [("run-a", "sleep 61"), ("run-b", "sleep 62")] {
                let outcome = call(&state, run_id, "shell", json!({ "command": command }))
                    .await
                    .expect("shell should start");
                let CallOutcome::Shell(stream) = outcome else {
                    panic!("shell must stream");
                };
                let pid = wait_for_pid(&state, run_id).await;
                let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                while !std::process::Command::new("kill")
                    .args(["-0", &pid.to_string()])
                    .status()
                    .map(|status| status.success())
                    .unwrap_or(false)
                {
                    if tokio::time::Instant::now() >= deadline {
                        panic!("shell {run_id} never started");
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                collectors.push(tokio::spawn(stream.collect::<Vec<_>>()));
            }

            state.kill_all_shells().await;

            // Every in-flight run ends with a killed-run code and the running
            // map empties.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            loop {
                let empty = state.running.read().await.is_empty();
                if empty && !process_exists("sleep 61") && !process_exists("sleep 62") {
                    break;
                }
                if tokio::time::Instant::now() >= deadline {
                    panic!("kill_all did not reap every shell");
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }

            for collector in collectors {
                let events = tokio::time::timeout(Duration::from_secs(5), collector)
                    .await
                    .expect("the stream must end after kill_all")
                    .unwrap();
                assert_eq!(done_code(&events), -1);
            }
        }
    }

    fn process_exists(needle: &str) -> bool {
        std::process::Command::new("pgrep")
            .args(["-f", needle])
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    #[tokio::test]
    async fn git_tool_validates_verbs() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        let state = state(dir.path(), Permission::ReadWrite);

        let outcome = call(&state, "run-1", "history_read", json!({ "op": "status" }))
            .await
            .expect("history status should run");
        let CallOutcome::Result { content } = outcome else {
            panic!("history_read must not stream");
        };
        assert!(content["stdout"].is_string(), "history output has stdout");
        assert!(content["stderr"].is_string(), "history output has stderr");
        assert!(
            content["exit_code"].is_number(),
            "history output has exit_code"
        );
        assert_eq!(content["exit_code"], 0);

        // There is no verb to name, so a mutating request is not a refused
        // verb but an op that does not exist.
        let error = call_error(&state, "run-2", "history_read", json!({ "op": "push" })).await;
        assert!(matches!(
            error,
            ExecutorError::Tool(ToolError::HistoryOpNotAllowed { .. })
        ));

        let error = call_error(&state, "run-3", "history_read", json!({})).await;
        assert!(matches!(error, ExecutorError::BadArgument { key: "op" }));
    }

    #[tokio::test]
    async fn a_path_outside_the_roots_or_not_absolute_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path(), Permission::ReadWrite);

        for path in ["../escape", "/etc/hosts"] {
            let error = call_error(&state, "run-1", "file_read", json!({ "path": path })).await;
            assert!(
                matches!(error, ExecutorError::Tool(ToolError::OutsideRoots { .. })),
                "path {path}"
            );
        }
        let error = run_call(
            &state.state,
            &state.scope,
            "run-2",
            "file_read",
            &json!({ "path": "a.txt" }),
            &SecretEnv::default(),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            ExecutorError::Tool(ToolError::NotAbsolute { .. })
        ));
    }

    #[tokio::test]
    async fn a_symlink_out_of_a_root_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "x").unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
        let state = state(dir.path(), Permission::ReadWrite);
        let error = call_error(
            &state,
            "run-1",
            "file_read",
            json!({ "path": "link/secret.txt" }),
        )
        .await;
        assert!(matches!(
            error,
            ExecutorError::Tool(ToolError::PathOutsideRoot { .. })
        ));
    }

    #[tokio::test]
    async fn one_executor_works_in_two_directories_under_two_roots() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let mut state = state(first.path(), Permission::ReadWrite);
        state
            .scope
            .roots
            .push(second.path().canonicalize().unwrap());
        for dir in [first.path(), second.path()] {
            let dir = dir.canonicalize().unwrap();
            let outcome = run_call(
                &state.state,
                &state.scope,
                "run-1",
                "shell",
                &json!({ "command": "pwd", "dir": dir.display().to_string() }),
                &SecretEnv::default(),
            )
            .await
            .unwrap();
            let CallOutcome::Shell(stream) = outcome else {
                panic!("shell must stream");
            };
            let events: Vec<ShellEvent> = stream.collect().await;
            assert!(out_contains(&events, &dir.display().to_string()));
        }
    }

    #[tokio::test]
    async fn a_workspace_is_made_once_and_a_clone_goes_into_it() {
        let origin = tempfile::tempdir().unwrap();
        init_repo(origin.path());
        std::fs::write(origin.path().join("AGENTS.md"), "a").unwrap();
        std::process::Command::new("git")
            .args(["add", "AGENTS.md"])
            .current_dir(origin.path())
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["commit", "-qm", "standards"])
            .current_dir(origin.path())
            .status()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path(), Permission::ReadOnly);

        let result = |outcome| match outcome {
            CallOutcome::Result { content } => content,
            CallOutcome::Shell(_) => panic!("must not stream"),
        };
        let made = result(
            call(
                &state,
                "r1",
                "make_workspace",
                json!({ "path": "work/fix" }),
            )
            .await
            .unwrap(),
        );
        assert_eq!(made["made"], json!(true));
        let again = result(
            call(
                &state,
                "r2",
                "make_workspace",
                json!({ "path": "work/fix" }),
            )
            .await
            .unwrap(),
        );
        assert_eq!(again["made"], json!(false));

        let workspace = state.dir.join("work/fix").display().to_string();
        let repo = origin.path().display().to_string();
        let cloned = result(
            call(
                &state,
                "r3",
                "clone",
                json!({ "workspace": workspace, "repo_url": repo, "name": "lib" }),
            )
            .await
            .unwrap(),
        );
        assert_eq!(cloned["standards"], json!(["AGENTS.md"]));
        assert!(state.dir.join("work/fix/lib/.git").is_dir());

        let error = call_error(
            &state,
            "r4",
            "clone",
            json!({ "workspace": workspace, "repo_url": repo, "name": "lib" }),
        )
        .await;
        assert!(matches!(
            error,
            ExecutorError::Tool(ToolError::Exists { .. })
        ));
        for name in ["../up", "a/b", ".", "-x"] {
            let error = call_error(
                &state,
                "r5",
                "clone",
                json!({ "workspace": workspace, "repo_url": repo, "name": name }),
            )
            .await;
            assert!(
                matches!(error, ExecutorError::Tool(ToolError::BadCloneName { .. })),
                "name {name}"
            );
        }

        call(&state, "r6", "remove", json!({ "path": "work/fix/lib" }))
            .await
            .unwrap();
        assert!(!state.dir.join("work/fix/lib").exists());
        let error = call_error(&state, "r7", "remove", json!({ "path": "/etc" })).await;
        assert!(matches!(
            error,
            ExecutorError::Tool(ToolError::OutsideRoots { .. })
        ));
        let error = call_error(&state, "r8", "remove", json!({ "path": "." })).await;
        assert!(matches!(
            error,
            ExecutorError::Tool(ToolError::RemoveRoot { .. })
        ));
    }

    #[tokio::test]
    async fn webfetch_returns_body() {
        let backend = stub_backend().await;
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path(), Permission::ReadWrite);

        let outcome = call(
            &state,
            "run-1",
            "webfetch",
            json!({ "url": format!("http://{backend}/") }),
        )
        .await
        .expect("webfetch should run");
        let CallOutcome::Result { content } = outcome else {
            panic!("webfetch must not stream");
        };
        assert_eq!(content["content"], "ok");

        let error = call_error(
            &state,
            "run-2",
            "webfetch",
            json!({ "url": "file:///etc/hosts" }),
        )
        .await;
        assert!(matches!(
            error,
            ExecutorError::Tool(ToolError::UnsupportedUrl { .. })
        ));
    }

    #[tokio::test]
    async fn permission_change_is_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = state(dir.path(), Permission::ReadWrite);

        state.scope.permission = Permission::ReadOnly;
        let error = call_error(&state, "run-1", "shell", json!({ "command": "echo hi" })).await;
        assert!(matches!(
            error,
            ExecutorError::Tool(ToolError::ReadOnly { tool: "shell" })
        ));

        state.scope.permission = Permission::ReadWrite;
        let events = shell_events(&state, "run-2", "echo hi").await;
        assert!(out_contains(&events, "hi"), "shell output missing");
        assert_eq!(done_code(&events), 0);
    }

    #[tokio::test]
    async fn unknown_tool_and_bad_args_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path(), Permission::ReadWrite);

        let error = call_error(&state, "run-1", "nope", json!({})).await;
        assert!(matches!(error, ExecutorError::UnknownTool { tool } if tool == "nope"));

        let error = call_error(&state, "run-2", "file_read", json!({})).await;
        assert!(matches!(error, ExecutorError::BadArgument { key: "path" }));
    }

    #[tokio::test]
    async fn file_read_takes_offset_and_limit() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path(), Permission::ReadWrite);
        let body = "one\ntwo\nthree\nfour\nfive\n";
        call(
            &state,
            "run-write",
            "file_write",
            json!({ "path": "f.txt", "content": body }),
        )
        .await
        .unwrap();

        let read = |offset: Option<u64>, limit: Option<u64>| {
            let state = state.clone();
            let mut args = json!({ "path": "f.txt" });
            if let Some(offset) = offset {
                args["offset"] = json!(offset);
            }
            if let Some(limit) = limit {
                args["limit"] = json!(limit);
            }
            async move { call(&state, "run-read", "file_read", args).await }
        };

        let full = read(None, None).await.unwrap();
        let CallOutcome::Result { content } = full else {
            panic!("file_read must not stream");
        };
        assert_eq!(content["content"], body);

        let window = read(Some(3), Some(2)).await.unwrap();
        let CallOutcome::Result { content } = window else {
            panic!("file_read must not stream");
        };
        assert_eq!(content["content"], "three\nfour\n");

        let past_eof = read(Some(10), None).await.unwrap();
        let CallOutcome::Result { content } = past_eof else {
            panic!("file_read must not stream");
        };
        assert_eq!(content["content"], "");

        for (key, args) in [
            ("offset", json!({ "path": "f.txt", "offset": 0 })),
            ("offset", json!({ "path": "f.txt", "offset": "two" })),
            ("limit", json!({ "path": "f.txt", "limit": 0 })),
            ("limit", json!({ "path": "f.txt", "limit": 1.5 })),
        ] {
            let error = call_error(&state, "run-bad", "file_read", args).await;
            assert!(
                matches!(error, ExecutorError::BadArgument { key: k } if k == key),
                "expected a bad {key} argument"
            );
        }
    }

    #[tokio::test]
    async fn file_read_refuses_a_window_whose_result_frame_exceeds_the_budget() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path(), Permission::ReadWrite);

        // A raw window exactly at the byte budget serializes to over it once
        // wrapped in the result frame, so the executor refuses it rather than
        // the node spilling the frame to a file.
        call(
            &state,
            "run-write",
            "file_write",
            json!({ "path": "f.txt", "content": "a".repeat(SPILL_BYTE_LIMIT) }),
        )
        .await
        .unwrap();
        let error = call_error(&state, "run-read", "file_read", json!({ "path": "f.txt" })).await;
        assert!(matches!(
            error,
            ExecutorError::Tool(ToolError::ReadTooLarge { .. })
        ));

        // A window comfortably inside the serialized budget still reads inline.
        call(
            &state,
            "run-write",
            "file_write",
            json!({ "path": "small.txt", "content": "a".repeat(SPILL_BYTE_LIMIT - 1000) }),
        )
        .await
        .unwrap();
        let outcome = call(
            &state,
            "run-read",
            "file_read",
            json!({ "path": "small.txt" }),
        )
        .await
        .unwrap();
        let CallOutcome::Result { content } = outcome else {
            panic!("file_read must not stream");
        };
        assert_eq!(
            content["content"].as_str().unwrap().len(),
            SPILL_BYTE_LIMIT - 1000
        );
    }

    #[tokio::test]
    async fn the_running_map_empties_after_a_normal_run_ends() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path(), Permission::ReadWrite);

        let events = shell_events(&state, "run-1", "true").await;
        assert_eq!(done_code(&events), 0);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if state.running.read().await.is_empty() {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("the run stayed registered after it ended");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn a_cancel_for_an_unknown_run_is_a_no_op() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path(), Permission::ReadWrite);
        state.cancel("ghost-run").await;
        state.kill_all_shells().await;
        assert!(state.running.read().await.is_empty());
    }
}
