use std::fmt;
use std::path::PathBuf;

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;

use crate::secrets::SecretEnv;
use crate::session::Permission;

/// How much a reasoning model thinks before it answers, sent as
/// `reasoning_effort` to a connection that speaks the OpenAI API. Providers
/// accept different sets: DeepSeek takes all four, and some models take no
/// `max`. A provider refuses a value its model does not take.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    None,
    Low,
    High,
    Max,
}

impl ReasoningEffort {
    pub fn as_str(self) -> &'static str {
        match self {
            ReasoningEffort::None => "none",
            ReasoningEffort::Low => "low",
            ReasoningEffort::High => "high",
            ReasoningEffort::Max => "max",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "none" => Some(ReasoningEffort::None),
            "low" => Some(ReasoningEffort::Low),
            "high" => Some(ReasoningEffort::High),
            "max" => Some(ReasoningEffort::Max),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum NodeStatus {
    Up,
    Down,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SessionInfo {
    pub id: String,
    pub repo_url: Option<String>,
    #[serde(rename = "ref")]
    pub git_ref: Option<String>,
    pub dir: Option<PathBuf>,
    pub status: String,
}

/// The header the control plane sets on every response, carrying its version.
pub const X_BOSUN_VERSION: &str = "x-bosun-version";

/// The node's outbound control request. Carries the heartbeat payload and the
/// result of the previously executed command, if any. Sessions are no longer
/// reported here: the control plane's store is their source of truth.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PollRequest {
    pub node_name: String,
    pub status: NodeStatus,
    pub result: Option<CommandResult>,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub update_status: UpdateStatus,
    /// What the node offers as a provisioner. None for a node that does not
    /// provision, and for a node from before provisioners.
    #[serde(default)]
    pub provisioner: Option<ProvisionerInfo>,
    /// The home directory of the user the node runs as, which its commands
    /// can write to. None when the node has no `HOME`, and for a node from
    /// before 0.13.1.
    #[serde(default)]
    pub home: Option<String>,
}

/// What a provisioner tells the control plane about itself on every poll.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct ProvisionerInfo {
    /// Whether the node only provisions and runs no sessions.
    pub only: bool,
    /// The labels the operator gave the node.
    pub labels: Vec<String>,
    /// The OpenTofu version the node found, or None when it found none.
    pub tofu_version: Option<String>,
    /// The platforms the node can reach, such as `docker` or `kvm`.
    pub platforms: Vec<String>,
    /// Why the node cannot run jobs, when it cannot.
    pub problem: Option<String>,
}

impl ProvisionerInfo {
    /// Whether the node can take jobs: it found OpenTofu and has no problem.
    pub fn ready(&self) -> bool {
        self.tofu_version.is_some() && self.problem.is_none()
    }
}

/// What a template job does to its sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum JobAction {
    /// `tofu apply`: make the sandbox.
    Apply,
    /// `tofu destroy`: remove everything the template made.
    Destroy,
    /// `tofu validate`: check a template version, and make nothing.
    Validate,
}

impl JobAction {
    pub fn as_str(self) -> &'static str {
        match self {
            JobAction::Apply => "apply",
            JobAction::Destroy => "destroy",
            JobAction::Validate => "validate",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "apply" => Some(JobAction::Apply),
            "destroy" => Some(JobAction::Destroy),
            "validate" => Some(JobAction::Validate),
            _ => None,
        }
    }
}

/// A template job a provisioner runs: everything it needs comes with it, so
/// the provisioner keeps nothing between jobs. It has no `Debug`, because its
/// variables hold a join token.
#[derive(Clone, Deserialize, Serialize)]
pub struct ProvisionJob {
    pub id: String,
    pub action: JobAction,
    pub sandbox_id: String,
    /// The template's `main.tf`.
    pub main_tf: String,
    /// The values for the template's variables.
    pub variables: std::collections::BTreeMap<String, String>,
    /// The OpenTofu state of the sandbox's last job, if it had one.
    pub state: Option<String>,
}

/// The answer to `POST /node/v1/jobs/claim`.
#[derive(Clone, Deserialize, Serialize)]
pub struct ClaimJobResponse {
    pub job: Option<ProvisionJob>,
}

/// The body of `POST /node/v1/jobs/{id}`: how a job ended. It has no `Debug`,
/// because the state can hold secrets.
#[derive(Clone, Deserialize, Serialize)]
pub struct JobOutcome {
    pub ok: bool,
    /// The OpenTofu state after the job, when the job got far enough to
    /// write one.
    pub state: Option<String>,
    /// The end of the job's output.
    pub log: String,
}

/// The body of `POST /node/v1/enrol`: an enrolment token from the team's
/// Setup, and the name the node enrols under. It has no `Debug`, so its
/// token cannot reach a log line.
#[derive(Clone, Deserialize, Serialize)]
pub struct EnrolRequest {
    pub token: String,
    pub node_name: String,
}

/// The answer to `POST /node/v1/enrol`. The node sends `node_token` as
/// `Authorization: Bearer` on every later request. It has no `Debug`, so its
/// token cannot reach a log line.
#[derive(Clone, Deserialize, Serialize)]
pub struct EnrolResponse {
    pub node_token: String,
    pub team_id: String,
    /// Whether the node is a sandbox, which the node keeps as a marker file
    /// in its work directory.
    #[serde(default)]
    pub sandbox: bool,
}

/// The node's update state as of its last poll. The node computes it from the
/// control plane's version, its own version, its update config, and the
/// outcome of its last update attempt.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum UpdateStatus {
    #[default]
    UpToDate,
    Updating,
    Failed(String),
    Ahead,
    Disabled,
    /// The node could not update to the announced version because the release
    /// feed serves no archive for it.
    NoRelease,
}

impl fmt::Display for UpdateStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UpdateStatus::UpToDate => write!(f, "up-to-date"),
            UpdateStatus::Updating => write!(f, "updating"),
            UpdateStatus::Failed(reason) => write!(f, "failed: {reason}"),
            UpdateStatus::Ahead => write!(f, "ahead"),
            UpdateStatus::Disabled => write!(f, "disabled"),
            UpdateStatus::NoRelease => write!(f, "no-release"),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PollResponse {
    pub command: Option<NodeCommand>,
    #[serde(default)]
    pub version: String,
}

/// A command the control plane hands a node to execute. The `id` is echoed
/// back in the `CommandResult`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum NodeCommand {
    Clone {
        id: u64,
        session_id: String,
        repo_url: String,
        #[serde(rename = "ref")]
        git_ref: Option<String>,
        permission: Permission,
        /// Secrets for `git clone` only. With `GITHUB_TOKEN`, git answers
        /// `https://github.com` with it.
        #[serde(default, skip_serializing_if = "SecretEnv::is_empty")]
        env: SecretEnv,
    },
    Dev {
        id: u64,
        session_id: String,
        dir: PathBuf,
        permission: Permission,
    },
    Dirs {
        id: u64,
        path: Option<PathBuf>,
    },
    Stop {
        id: u64,
        session_id: String,
    },
    /// Apply the control plane's version. The version rides the command so
    /// the node does not depend on poll state when executing; `force` allows
    /// a downgrade.
    Update {
        id: u64,
        version: String,
        #[serde(default)]
        force: bool,
    },
}

impl NodeCommand {
    pub fn id(&self) -> u64 {
        match self {
            NodeCommand::Clone { id, .. }
            | NodeCommand::Dev { id, .. }
            | NodeCommand::Dirs { id, .. }
            | NodeCommand::Stop { id, .. }
            | NodeCommand::Update { id, .. } => *id,
        }
    }
}

/// A demand that a node apply the control plane's version. The control plane
/// fills in its own version; only the force flag travels from the client.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct NodeUpdateRequest {
    #[serde(default)]
    pub force: bool,
}

/// The node's answer to a command, delivered in the next poll.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum CommandResult {
    Session {
        id: u64,
        session: SessionInfo,
    },
    Dirs {
        id: u64,
        listing: DirListing,
    },
    Stop {
        id: u64,
    },
    /// A demanded update was a no-op: the node already ran the version the
    /// command carried, so nothing was downloaded or restarted.
    #[serde(rename = "up-to-date")]
    UpToDate {
        id: u64,
        message: String,
    },
    Error {
        id: u64,
        message: String,
    },
}

impl CommandResult {
    pub fn id(&self) -> u64 {
        match self {
            CommandResult::Session { id, .. }
            | CommandResult::Dirs { id, .. }
            | CommandResult::Stop { id }
            | CommandResult::UpToDate { id, .. }
            | CommandResult::Error { id, .. } => *id,
        }
    }
}

/// The body of `POST /api/v1/teams/{team}/sessions`: a root session on `node`, working on
/// what `source` names.
#[derive(Clone, Deserialize, Serialize, JsonSchema)]
pub struct CreateSessionRequest {
    /// The node of a program's start with a source. With a source and no
    /// node, the control plane picks the up node with the fewest sessions
    /// that have not stopped; a `dir` source names a folder on one node, so
    /// it needs a node. A node needs a source.
    #[serde(default)]
    pub node: Option<String>,
    /// What a program's start works on. With none, the conversation starts
    /// with a goal only, and its agents set up where they work.
    #[serde(default)]
    pub source: Option<SessionSource>,
    /// Persona the session runs under; the control plane's `default_persona`
    /// is used when none is given.
    #[serde(default)]
    pub persona: Option<String>,
    #[serde(default)]
    pub prompt: Option<String>,
    /// The MCP servers the session may borrow, by name. Defaults to none.
    #[serde(default)]
    pub mcp_servers: Vec<String>,
}

// Lengths, not text, so a log line cannot hold what the reader wrote.
impl fmt::Debug for CreateSessionRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CreateSessionRequest")
            .field("node", &self.node)
            .field("source", &self.source)
            .field("persona", &self.persona)
            .field("prompt_len", &self.prompt.as_ref().map(String::len))
            .field("mcp_servers", &self.mcp_servers)
            .finish()
    }
}

/// What a new session works on: a fresh clone of a repository, or a
/// directory that already exists on the node.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SessionSource {
    Clone {
        repo_url: String,
        #[serde(rename = "ref", default)]
        git_ref: Option<String>,
    },
    Dir {
        path: PathBuf,
    },
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct NodeCloneRequest {
    pub session_id: String,
    pub repo_url: String,
    #[serde(rename = "ref")]
    pub git_ref: Option<String>,
    pub permission: Permission,
    /// Secrets for `git clone` only, as `NodeCommand::Clone` carries them.
    #[serde(default, skip_serializing_if = "SecretEnv::is_empty")]
    pub env: SecretEnv,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct NodeDevRequest {
    pub session_id: String,
    pub dir: PathBuf,
    pub permission: Permission,
}

/// The answer of `GET /api/v1/teams/{team}/sessions/{id}/place`: the
/// machines, workspaces and clones of the session's conversation, as every
/// agent of it sees them.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct ConversationPlaceView {
    pub machines: Vec<MachineView>,
    /// The sandboxes that are provisioning or ready.
    pub sandboxes_in_use: u32,
    /// The most sandboxes the conversation may have at once.
    pub sandbox_limit: u32,
}

/// What kind of machine a conversation uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MachineKind {
    /// The conversation's own, made from a template.
    Sandbox,
    /// A machine the team enrolled.
    Persistent,
}

/// Where a machine of a conversation is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MachineState {
    Provisioning,
    Ready,
    Failed,
    Destroying,
    /// Its node is not up.
    Lost,
}

/// The session whose agent made a machine, a workspace or a clone.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct MadeBy {
    pub session_id: String,
    pub persona: Option<String>,
    pub at_secs: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct MachineView {
    /// The node name, which tool calls name as `machine`.
    pub name: String,
    pub kind: MachineKind,
    pub state: MachineState,
    /// A sandbox's id, which the person gives it back by.
    pub sandbox_id: Option<String>,
    pub template: Option<String>,
    /// Why a sandbox failed.
    pub error: Option<String>,
    /// Who made a sandbox. None for a persistent machine.
    pub made_by: Option<MadeBy>,
    pub workspaces: Vec<WorkspaceView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct WorkspaceView {
    pub id: String,
    /// The absolute path on the machine.
    pub path: String,
    pub note: String,
    pub made_by: MadeBy,
    pub clones: Vec<CloneView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct CloneView {
    /// The id the Edits routes take as `clone`.
    pub id: String,
    pub name: String,
    /// The absolute path on the machine.
    pub path: String,
    pub repo_url: String,
    #[serde(rename = "ref")]
    pub git_ref: Option<String>,
    /// The repo-standard files the clone held when it was made.
    pub standards: Vec<String>,
    pub made_by: MadeBy,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct DirEntry {
    pub name: String,
    pub path: PathBuf,
    pub is_repo: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct DirListing {
    pub path: Option<PathBuf>,
    pub parent: Option<PathBuf>,
    pub entries: Vec<DirEntry>,
}

/// The body of every error response from the control plane's routes.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct ErrorBody {
    pub error: ErrorDetail,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct ErrorDetail {
    /// What went wrong, in snake case, for a client to branch on.
    pub code: String,
    /// What went wrong, for a person to read.
    pub message: String,
}

/// The message of an error response's body, or the body itself when it is
/// not an [`ErrorBody`].
pub fn error_message(body: &str) -> String {
    match serde_json::from_str::<ErrorBody>(body) {
        Ok(body) => body.error.message,
        Err(_) => body.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_error_message_is_read_from_the_body() {
        let body = r#"{"error":{"code":"session_not_found","message":"session s1 was not found"}}"#;
        assert_eq!(error_message(body), "session s1 was not found");
        assert_eq!(error_message("bad gateway"), "bad gateway");
    }

    #[test]
    fn a_create_request_defaults_persona_prompt_and_mcp_servers() {
        let request: CreateSessionRequest =
            serde_json::from_str(r#"{"node":"node-1","source":{"dir":{"path":"/work/repo"}}}"#)
                .unwrap();
        assert_eq!(
            request.source,
            Some(SessionSource::Dir {
                path: PathBuf::from("/work/repo")
            })
        );
        assert_eq!(request.persona, None);
        assert_eq!(request.prompt, None);
        assert!(request.mcp_servers.is_empty());
    }

    #[test]
    fn a_create_request_needs_only_a_goal() {
        let request: CreateSessionRequest =
            serde_json::from_str(r#"{"prompt":"fix the timeout"}"#).unwrap();
        assert_eq!((request.node, request.source), (None, None));
    }

    #[test]
    fn a_create_request_needs_no_node() {
        let request: CreateSessionRequest =
            serde_json::from_str(r#"{"source":{"clone":{"repo_url":"https://example.com/repo"}}}"#)
                .unwrap();
        assert_eq!(request.node, None);
    }

    #[test]
    fn a_create_request_parses_a_clone_source_and_every_field() {
        let request: CreateSessionRequest = serde_json::from_str(
            r#"{"node":"node-1","source":{"clone":{"repo_url":"https://example.com/repo","ref":"main"}},"persona":"coder","prompt":"fix the bug","mcp_servers":["srv-a","srv-b"]}"#,
        )
        .unwrap();
        assert_eq!(
            request.source,
            Some(SessionSource::Clone {
                repo_url: "https://example.com/repo".into(),
                git_ref: Some("main".into()),
            })
        );
        assert_eq!(request.persona.as_deref(), Some("coder"));
        assert_eq!(request.prompt.as_deref(), Some("fix the bug"));
        assert_eq!(request.mcp_servers, ["srv-a", "srv-b"]);
    }

    #[test]
    fn a_clone_source_needs_no_ref() {
        let source: SessionSource =
            serde_json::from_str(r#"{"clone":{"repo_url":"https://example.com/repo"}}"#).unwrap();
        assert_eq!(
            source,
            SessionSource::Clone {
                repo_url: "https://example.com/repo".into(),
                git_ref: None,
            }
        );
    }

    #[test]
    fn node_clone_request_round_trips_permission() {
        let request = NodeCloneRequest {
            session_id: "s1".into(),
            repo_url: "https://example.com/repo".into(),
            git_ref: Some("main".into()),
            permission: Permission::ReadOnly,
            env: SecretEnv::default(),
        };
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["permission"], "read_only");
        let decoded: NodeCloneRequest = serde_json::from_value(json).unwrap();
        assert_eq!(decoded.permission, Permission::ReadOnly);
    }

    #[test]
    fn poll_request_has_no_sessions_field() {
        let request: PollRequest =
            serde_json::from_str(r#"{"node_name":"node-1","status":"up","result":null}"#).unwrap();
        assert_eq!(request.node_name, "node-1");
        assert!(request.result.is_none());
    }

    #[test]
    fn poll_request_round_trips_the_version() {
        let request = PollRequest {
            node_name: "node-1".into(),
            status: NodeStatus::Up,
            result: None,
            version: "0.9.0".into(),
            update_status: UpdateStatus::UpToDate,
            provisioner: None,
            home: None,
        };
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["version"], "0.9.0");
        let decoded: PollRequest = serde_json::from_value(json).unwrap();
        assert_eq!(decoded.version, "0.9.0");
    }

    #[test]
    fn poll_request_from_an_old_node_has_no_version() {
        let request: PollRequest =
            serde_json::from_str(r#"{"node_name":"node-1","status":"up","result":null}"#).unwrap();
        assert_eq!(request.version, "");
    }

    #[test]
    fn poll_request_from_an_old_node_defaults_update_status_to_up_to_date() {
        let request: PollRequest =
            serde_json::from_str(r#"{"node_name":"node-1","status":"up","result":null}"#).unwrap();
        assert_eq!(request.update_status, UpdateStatus::UpToDate);
    }

    #[test]
    fn poll_request_round_trips_the_update_status() {
        let request = PollRequest {
            node_name: "node-1".into(),
            status: NodeStatus::Up,
            result: None,
            version: "0.9.0".into(),
            update_status: UpdateStatus::Failed("checksum mismatch".into()),
            provisioner: None,
            home: None,
        };
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["update_status"]["failed"], "checksum mismatch");
        let decoded: PollRequest = serde_json::from_value(json).unwrap();
        assert_eq!(
            decoded.update_status,
            UpdateStatus::Failed("checksum mismatch".into())
        );
    }

    #[test]
    fn update_status_round_trips_every_variant() {
        for status in [
            UpdateStatus::UpToDate,
            UpdateStatus::Updating,
            UpdateStatus::Failed("download failed".into()),
            UpdateStatus::Ahead,
            UpdateStatus::Disabled,
            UpdateStatus::NoRelease,
        ] {
            let json = serde_json::to_value(&status).unwrap();
            let decoded: UpdateStatus = serde_json::from_value(json).unwrap();
            assert_eq!(decoded, status);
        }
    }

    #[test]
    fn update_status_displays_the_registry_label() {
        assert_eq!(UpdateStatus::UpToDate.to_string(), "up-to-date");
        assert_eq!(UpdateStatus::Updating.to_string(), "updating");
        assert_eq!(
            UpdateStatus::Failed("checksum mismatch".into()).to_string(),
            "failed: checksum mismatch"
        );
        assert_eq!(UpdateStatus::Ahead.to_string(), "ahead");
        assert_eq!(UpdateStatus::Disabled.to_string(), "disabled");
        assert_eq!(UpdateStatus::NoRelease.to_string(), "no-release");
    }

    #[test]
    fn poll_response_round_trips_the_version() {
        let response = PollResponse {
            command: None,
            version: "0.5.5".into(),
        };
        let json = serde_json::to_value(&response).unwrap();
        assert_eq!(json["version"], "0.5.5");
        let decoded: PollResponse = serde_json::from_value(json).unwrap();
        assert_eq!(decoded.version, "0.5.5");
    }

    #[test]
    fn poll_response_from_an_old_control_plane_defaults_the_version() {
        let response: PollResponse = serde_json::from_str(r#"{"command":null}"#).unwrap();
        assert_eq!(response.version, "");
    }

    #[test]
    fn update_command_round_trips_version_and_force() {
        let command = NodeCommand::Update {
            id: 7,
            version: "0.5.5".into(),
            force: true,
        };
        let json = serde_json::to_value(&command).unwrap();
        assert_eq!(json["kind"], "update");
        assert_eq!(json["version"], "0.5.5");
        assert_eq!(json["force"], true);
        let decoded: NodeCommand = serde_json::from_value(json).unwrap();
        assert_eq!(decoded.id(), 7);
        let NodeCommand::Update { version, force, .. } = decoded else {
            panic!("the command must stay an update");
        };
        assert_eq!(version, "0.5.5");
        assert!(force);
    }

    #[test]
    fn update_command_defaults_force_to_false() {
        let command: NodeCommand =
            serde_json::from_str(r#"{"kind":"update","id":1,"version":"0.5.5"}"#).unwrap();
        let NodeCommand::Update { force, .. } = command else {
            panic!("expected the update command");
        };
        assert!(!force);
    }

    #[test]
    fn up_to_date_result_round_trips_the_kind_and_message() {
        let result = CommandResult::UpToDate {
            id: 7,
            message: "already up to date at version 0.5.5".into(),
        };
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(json["kind"], "up-to-date");
        assert_eq!(json["id"], 7);
        assert_eq!(json["message"], "already up to date at version 0.5.5");
        let decoded: CommandResult = serde_json::from_value(json).unwrap();
        assert_eq!(decoded.id(), 7);
        let CommandResult::UpToDate { message, .. } = decoded else {
            panic!("the result must stay an up-to-date");
        };
        assert_eq!(message, "already up to date at version 0.5.5");
    }

    #[test]
    fn update_request_round_trips_force() {
        let request = NodeUpdateRequest { force: true };
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["force"], true);
        let decoded: NodeUpdateRequest = serde_json::from_value(json).unwrap();
        assert!(decoded.force);
    }

    #[test]
    fn update_request_defaults_force_to_false() {
        let request: NodeUpdateRequest = serde_json::from_str(r#"{}"#).unwrap();
        assert!(!request.force);
    }
}
