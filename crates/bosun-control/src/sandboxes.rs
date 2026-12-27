//! Sandboxes on the control plane: the `provision` tool that gives a session
//! with no compute a sandbox from one of its team's templates, the routes a
//! provisioner claims template jobs and reports them on, and the team's
//! template and sandbox routes.
//!
//! A sandbox joins its team as a node of its own. Its apply job gets an
//! enrolment token made for it, and the template starts something that runs
//! `bosun node --join` with it. Once that node is up, the session's working
//! copy is made on it and the session is placed there, so the tunnel, the
//! executor and Edits work as they do on any node.

use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use bosun_agent::agent_loop::ProvisionError;
use bosun_agent::agent_loop::SandboxProvisioner;
use bosun_common::edits::GITHUB_TOKEN_SECRET;
use bosun_common::edits::github_https_url;
use bosun_common::error::ErrorExt;
use bosun_common::secrets::SecretEnv;
use bosun_common::session::Permission;
use bosun_common::types::ClaimJobResponse;
use bosun_common::types::CommandResult;
use bosun_common::types::JobAction;
use bosun_common::types::JobOutcome;
use bosun_common::types::NodeCommand;
use bosun_common::types::ProvisionJob;
use bosun_store::sandboxes::Isolation;
use bosun_store::sandboxes::JobStatus;
use bosun_store::sandboxes::Sandbox;
use bosun_store::sandboxes::SandboxJob;
use bosun_store::sandboxes::SandboxPurpose;
use bosun_store::sandboxes::SandboxStatus;
use bosun_store::sandboxes::SandboxTemplate;
use bosun_store::sandboxes::TemplateCheck;
use bosun_store::sandboxes::TemplateFields;
use bosun_store::store::StoreError;
use bosun_store::team_store::Directory;
use bosun_store::team_store::TeamId;
use bosun_store::team_store::TeamStore;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use tokio::sync::oneshot;
use tracing::info;
use tracing::instrument;
use tracing::warn;

use crate::api::ApiError;
use crate::api::AppState;
use crate::api::IdPath;
use crate::commands::CommandQueue;
use crate::extract::Admin;
use crate::extract::ApiJson;
use crate::extract::ApiPath;
use crate::extract::AuthenticatedNode;
use crate::extract::Caller;
use crate::registry::NodeRegistry;
use crate::tunnel::TunnelRegistry;

/// How long a new sandbox has, from its apply job being queued, to join and
/// be up. It covers a queued job, a run of up to the provisioner's own
/// limit, and the sandbox's start.
const PROVISION_TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// How often `provision` looks at its sandbox while it waits.
const PROVISION_POLL: Duration = Duration::from_secs(1);
/// How long the sandbox's node has to make the session's working copy.
const WORKING_COPY_TIMEOUT: Duration = Duration::from_secs(300);
/// How long an enrolment token made for a sandbox is valid.
const SANDBOX_TOKEN_SECS: i64 = 60 * 60;
/// The most bytes a template's `main.tf` may have.
const MAIN_TF_LIMIT: usize = 256 * 1024;

/// The variables every job gets. A template declares the ones it uses; the
/// provisioner adds `bosun_binary`.
pub const VARIABLES: &[&str] = &[
    "sandbox_id",
    "node_name",
    "cp_url",
    "bosun_version",
    "join_token",
];

/// The control plane's provisioner: what `provision` needs to make a
/// sandbox and place a session on it.
pub struct TemplateProvisioner {
    pub directory: Directory,
    pub nodes: Arc<NodeRegistry>,
    pub commands: Arc<CommandQueue>,
    pub tunnels: Arc<TunnelRegistry>,
    /// The URL a sandbox reaches the control plane at: the configured
    /// `public_url`. Empty when none is set, and then no sandbox can join.
    pub cp_url: String,
}

impl SandboxProvisioner for TemplateProvisioner {
    fn provision(
        &self,
        store: TeamStore,
        session_id: String,
        template: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<String, ProvisionError>> + Send>> {
        let nodes = self.nodes.clone();
        let commands = self.commands.clone();
        let tunnels = self.tunnels.clone();
        let cp_url = self.cp_url.clone();
        Box::pin(async move {
            provision(
                &nodes,
                &commands,
                &tunnels,
                &cp_url,
                &store,
                &session_id,
                template.as_deref(),
            )
            .await
        })
    }
}

fn failed(reason: impl Into<String>) -> ProvisionError {
    ProvisionError::Failed(reason.into())
}

fn internal(error: StoreError) -> ProvisionError {
    ProvisionError::Internal(anyhow::Error::new(error))
}

/// Gives `session_id` a sandbox from `template` and places the session on
/// it. A sandbox the session started earlier and that has not failed is
/// waited for again instead of making a second one, so a call that a
/// restart cut short carries on. With no template it answers the templates.
async fn provision(
    nodes: &NodeRegistry,
    commands: &CommandQueue,
    tunnels: &TunnelRegistry,
    cp_url: &str,
    store: &TeamStore,
    session_id: &str,
    template: Option<&str>,
) -> Result<String, ProvisionError> {
    let session = store
        .get_session(session_id)
        .await
        .map_err(internal)?
        .ok_or_else(|| failed(format!("session {session_id} was not found")))?;
    if !session.node.is_empty() {
        return Err(failed(format!(
            "this session has compute already: its tools run on node {} in {}",
            session.node, session.dir
        )));
    }
    let team = store.team_id().clone();
    let existing = store
        .session_sandboxes(session_id)
        .await
        .map_err(internal)?
        .into_iter()
        .find(|sandbox| {
            matches!(
                sandbox.status,
                SandboxStatus::Provisioning | SandboxStatus::Ready
            )
        });
    let sandbox = match existing {
        Some(sandbox) => sandbox,
        None => {
            let templates = store.list_templates().await.map_err(internal)?;
            let Some(name) = template else {
                return Ok(template_list(&templates));
            };
            let Some(template) = templates.into_iter().find(|t| t.name == name) else {
                return Err(failed(format!(
                    "the team has no template named {name}; call provision with no template to list them"
                )));
            };
            let created_by = store
                .session_created_by(session_id)
                .await
                .map_err(internal)?;
            start_sandbox(
                nodes,
                cp_url,
                store,
                &template,
                SandboxPurpose::Session,
                session_id,
                &created_by,
            )
            .await?
        }
    };

    let sandbox = wait_until_joined(nodes, tunnels, store, &sandbox.id).await?;
    // A sandbox has no SSH key and no credentials of its own: it clones a
    // GitHub repository over https, with the team's GITHUB_TOKEN when the
    // team has one.
    let github_token = store
        .secret_value(GITHUB_TOKEN_SECRET)
        .await
        .map_err(internal)?;
    let command = match &session.repo_url {
        Some(repo_url) => NodeCommand::Clone {
            id: commands.next_id(),
            session_id: session_id.to_string(),
            repo_url: github_https_url(repo_url).unwrap_or_else(|| repo_url.clone()),
            git_ref: session.git_ref.clone(),
            permission: session.permission,
            env: SecretEnv(
                github_token
                    .iter()
                    .map(|token| (GITHUB_TOKEN_SECRET.to_string(), token.clone()))
                    .collect(),
            ),
        },
        None => NodeCommand::Start {
            id: commands.next_id(),
            session_id: session_id.to_string(),
            dir: None,
            permission: session.permission,
        },
    };
    let dir = make_working_copy(commands, &team, &sandbox.node_name, command)
        .await
        .map_err(|error| match (&error, &github_token, &session.repo_url) {
            (ProvisionError::Failed(message), None, Some(_)) => failed(format!(
                "{message}\nThe team has no GITHUB_TOKEN secret. A sandbox has no credentials of its own, so it clones a private GitHub repository with that secret: a team member can add it in Setup, Secrets. The sandbox stays up, so a later provision call clones again in it."
            )),
            _ => error,
        })?;
    store
        .place_session(session_id, &sandbox.node_name, &dir)
        .await
        .map_err(internal)?;
    store
        .set_sandbox_status(&sandbox.id, SandboxStatus::Ready, None, now_secs())
        .await
        .map_err(internal)?;
    info!(
        team_id = %team.as_str(),
        session_id = %session_id,
        sandbox_id = %sandbox.id,
        node = %sandbox.node_name,
        "sandbox ready"
    );
    Ok(format!(
        "sandbox {} from template {} (version {}) is ready. Your tools now run there, in {}.",
        sandbox.id, sandbox.template, sandbox.template_version, dir
    ))
}

/// Writes a sandbox of `template` and queues its apply job, once a
/// provisioner that may run the template's newest version is up.
async fn start_sandbox(
    nodes: &NodeRegistry,
    cp_url: &str,
    store: &TeamStore,
    template: &SandboxTemplate,
    purpose: SandboxPurpose,
    session_id: &str,
    created_by: &str,
) -> Result<Sandbox, ProvisionError> {
    if cp_url.is_empty() {
        return Err(failed(
            "this control plane has no public_url, so a sandbox cannot reach it",
        ));
    }
    let checks = store
        .template_checks(&template.name, template.version)
        .await
        .map_err(internal)?;
    let usable = nodes
        .list(store.team_id(), SystemTime::now())
        .into_iter()
        .any(|node| {
            node.can_provision(&template.labels)
                && !checks.iter().any(|check| {
                    check.provisioner == node.name && check.status == JobStatus::Failed
                })
        });
    if !usable {
        return Err(failed(format!(
            "no provisioner of the team is up that carries the labels {:?} template {} needs and whose check of version {} passed",
            template.labels, template.name, template.version
        )));
    }
    let id = uuid::Uuid::new_v4().simple().to_string();
    let sandbox = Sandbox {
        node_name: format!("sandbox-{id}"),
        id,
        purpose,
        session_id: session_id.to_string(),
        created_by: created_by.to_string(),
        template: template.name.clone(),
        template_version: template.version,
        status: SandboxStatus::Provisioning,
        error: None,
        created_at_secs: now_secs(),
        updated_at_secs: now_secs(),
        ready_at_secs: None,
    };
    store
        .create_sandbox(&sandbox, &uuid::Uuid::new_v4().to_string())
        .await
        .map_err(internal)?;
    info!(
        team_id = %store.team_id().as_str(),
        session_id = %session_id,
        sandbox_id = %sandbox.id,
        purpose = ?purpose,
        template = %sandbox.template,
        version = sandbox.template_version,
        "sandbox queued"
    );
    Ok(sandbox)
}

/// Waits for sandbox `id`'s apply to run and for its node to be up with a
/// tunnel. A sandbox that does not join in time is failed and destroyed.
async fn wait_until_joined(
    nodes: &NodeRegistry,
    tunnels: &TunnelRegistry,
    store: &TeamStore,
    id: &str,
) -> Result<Sandbox, ProvisionError> {
    let team = store.team_id();
    let deadline = tokio::time::Instant::now() + PROVISION_TIMEOUT;
    loop {
        let current = store
            .sandbox(id)
            .await
            .map_err(internal)?
            .ok_or_else(|| failed("the sandbox was removed while it was starting"))?;
        match current.status {
            SandboxStatus::Failed => {
                return Err(failed(format!(
                    "sandbox {} from template {} failed: {}",
                    current.id,
                    current.template,
                    current.error.as_deref().unwrap_or("no reason was recorded")
                )));
            }
            SandboxStatus::Destroying | SandboxStatus::Destroyed => {
                return Err(failed("the sandbox was removed while it was starting"));
            }
            SandboxStatus::Provisioning | SandboxStatus::Ready => {}
        }
        if nodes
            .node(team, &current.node_name, SystemTime::now())
            .is_some()
            && tunnels.has_tunnel(team, &current.node_name)
        {
            return Ok(current);
        }
        if tokio::time::Instant::now() >= deadline {
            let reason = "the sandbox did not join within 20 minutes";
            store
                .set_sandbox_status(id, SandboxStatus::Failed, Some(reason), now_secs())
                .await
                .map_err(internal)?;
            queue_destroy(store, id).await.map_err(internal)?;
            return Err(failed(reason));
        }
        tokio::time::sleep(PROVISION_POLL).await;
    }
}

/// Sends `command`, a `Clone` or a `Start`, to the sandbox's node, and
/// answers the directory the node made.
async fn make_working_copy(
    commands: &CommandQueue,
    team: &TeamId,
    node: &str,
    command: NodeCommand,
) -> Result<String, ProvisionError> {
    let (reply, reply_rx) = oneshot::channel();
    commands.enqueue(team, node, command, Some(reply));
    let result = match tokio::time::timeout(WORKING_COPY_TIMEOUT, reply_rx).await {
        Ok(Ok(result)) => result,
        Ok(Err(_)) | Err(_) => {
            return Err(failed(format!(
                "the sandbox's node {node} did not make the working copy"
            )));
        }
    };
    match result {
        CommandResult::Session { session, .. } => session
            .dir
            .map(|dir| dir.display().to_string())
            .ok_or_else(|| failed("the sandbox reported no working copy")),
        CommandResult::Error { message, .. } => Err(failed(format!(
            "the sandbox could not make the working copy: {message}"
        ))),
        _ => Err(failed("the sandbox answered with something else")),
    }
}

/// Runs a trial of a template: waits for the sandbox to join, has it make
/// and remove a working directory, and destroys it. The sandbox's status,
/// error and `ready_at_secs` record how it went.
async fn run_trial(
    nodes: Arc<NodeRegistry>,
    commands: Arc<CommandQueue>,
    tunnels: Arc<TunnelRegistry>,
    store: TeamStore,
    sandbox: Sandbox,
) {
    let outcome = async {
        let joined = wait_until_joined(&nodes, &tunnels, &store, &sandbox.id).await?;
        let trial_session = format!("trial-{}", sandbox.id);
        make_working_copy(
            &commands,
            store.team_id(),
            &joined.node_name,
            NodeCommand::Start {
                id: commands.next_id(),
                session_id: trial_session.clone(),
                dir: None,
                permission: Permission::ReadWrite,
            },
        )
        .await?;
        commands.enqueue(
            store.team_id(),
            &joined.node_name,
            NodeCommand::Stop {
                id: commands.next_id(),
                session_id: trial_session,
            },
            None,
        );
        store
            .set_sandbox_status(&sandbox.id, SandboxStatus::Ready, None, now_secs())
            .await
            .map_err(internal)?;
        Ok::<(), ProvisionError>(())
    }
    .await;
    match outcome {
        Ok(()) => info!(sandbox_id = %sandbox.id, template = %sandbox.template, "trial passed"),
        Err(error) => {
            let reason = match &error {
                ProvisionError::Failed(reason) => reason.clone(),
                ProvisionError::Internal(error) => error.display_chain().to_string(),
            };
            warn!(sandbox_id = %sandbox.id, template = %sandbox.template, reason = %reason, "trial failed");
            if let Err(error) = store
                .set_sandbox_status(
                    &sandbox.id,
                    SandboxStatus::Failed,
                    Some(&reason),
                    now_secs(),
                )
                .await
            {
                warn!(sandbox_id = %sandbox.id, error = %error.display_chain(), "failed to record a trial's failure");
            }
        }
    }
    if let Err(error) = queue_destroy(&store, &sandbox.id).await {
        warn!(sandbox_id = %sandbox.id, error = %error.display_chain(), "failed to queue a trial's destroy");
    }
}

/// The team's templates as the model reads them.
fn template_list(templates: &[SandboxTemplate]) -> String {
    if templates.is_empty() {
        return "the team has no templates; a team admin adds one in Setup, Templates".into();
    }
    let mut text = String::from("Templates (call provision with one of these names):\n");
    for template in templates {
        text.push_str(&format!(
            "- {} ({}): {}\n",
            template.name,
            template.isolation.as_str(),
            template.description
        ));
    }
    text
}

/// Queues a destroy of sandbox `id`, unless one is queued already.
async fn queue_destroy(store: &TeamStore, id: &str) -> Result<bool, StoreError> {
    store
        .queue_destroy(id, &uuid::Uuid::new_v4().to_string(), now_secs())
        .await
}

/// Queues a destroy of every sandbox of `session_id` that is not destroyed.
/// A stop calls it; the provisioner does the work after the stop returns.
pub async fn destroy_session_sandboxes(store: &TeamStore, session_id: &str) {
    let sandboxes = match store.session_sandboxes(session_id).await {
        Ok(sandboxes) => sandboxes,
        Err(error) => {
            warn!(session_id = %session_id, error = %error.display_chain(), "failed to read a stopped session's sandboxes");
            return;
        }
    };
    for sandbox in sandboxes {
        if sandbox.status == SandboxStatus::Destroyed {
            continue;
        }
        if let Err(error) = queue_destroy(store, &sandbox.id).await {
            warn!(sandbox_id = %sandbox.id, error = %error.display_chain(), "failed to queue a sandbox's destroy");
        }
    }
}

/// Queues a destroy of every sandbox whose session no longer exists: what a
/// stop left behind when the control plane went down before it queued one.
pub async fn destroy_orphaned_sandboxes(store: &TeamStore) {
    match store.orphaned_sandboxes().await {
        Ok(sandboxes) => {
            for sandbox in sandboxes {
                if let Err(error) = queue_destroy(store, &sandbox.id).await {
                    warn!(sandbox_id = %sandbox.id, error = %error.display_chain(), "failed to queue an orphaned sandbox's destroy");
                }
            }
        }
        Err(error) => {
            warn!(team_id = %store.team_id().as_str(), error = %error.display_chain(), "failed to read the orphaned sandboxes");
        }
    }
}

fn now_secs() -> i64 {
    bosun_common::time::unix_secs(SystemTime::now())
}

// ---- Provisioner routes ----

/// The body of `POST /node/v1/jobs/claim`.
#[derive(Deserialize)]
pub(crate) struct ClaimJobRequest {
    node_name: String,
}

/// A provisioner asks for its next job. It gets the oldest queued job whose
/// template needs no label it lacks, with the variables filled in. An apply
/// gets an enrolment token made for its sandbox here, so no token waits in
/// the store.
#[instrument(skip_all, fields(team_id = %node.team_id.as_str(), node = %node.name))]
pub(crate) async fn claim_job(
    State(state): State<Arc<AppState>>,
    AuthenticatedNode(node): AuthenticatedNode,
    ApiJson(request): ApiJson<ClaimJobRequest>,
) -> Result<Json<ClaimJobResponse>, ApiError> {
    if request.node_name != node.name {
        return Err(ApiError::Unauthenticated);
    }
    let Some(provisioner) = state.loops.provisioner() else {
        return Ok(Json(ClaimJobResponse { job: None }));
    };
    let labels = state
        .registry
        .list(&node.team_id, SystemTime::now())
        .into_iter()
        .find(|health| health.name == node.name)
        .and_then(|health| health.provisioner)
        .filter(|info| info.ready())
        .map(|info| info.labels);
    // A node that has not said it provisions gets no job.
    let Some(labels) = labels else {
        return Ok(Json(ClaimJobResponse { job: None }));
    };
    let store = team_store(&state, node.team_id.clone());
    let Some(claimed) = store.claim_job(&node.name, &labels, now_secs()).await? else {
        return Ok(Json(ClaimJobResponse { job: None }));
    };
    // A check makes nothing, so it needs no values.
    if claimed.action == JobAction::Validate {
        info!(job_id = %claimed.id, "check claimed");
        return Ok(Json(ClaimJobResponse {
            job: Some(ProvisionJob {
                id: claimed.id,
                action: claimed.action,
                sandbox_id: String::new(),
                main_tf: claimed.main_tf,
                variables: BTreeMap::new(),
                state: None,
            }),
        }));
    }
    let sandbox = store
        .sandbox(&claimed.sandbox_id)
        .await?
        .ok_or_else(|| ApiError::Internal(anyhow::anyhow!("a claimed job has no sandbox")))?;
    let join_token = match claimed.action {
        JobAction::Apply => state
            .directory
            .create_enrolment_token_for(
                &node.team_id,
                &sandbox.created_by,
                Some(&sandbox.id),
                now_secs() + SANDBOX_TOKEN_SECS,
            )
            .await?
            .as_str()
            .to_string(),
        JobAction::Destroy | JobAction::Validate => String::new(),
    };
    let variables = BTreeMap::from([
        ("sandbox_id".to_string(), sandbox.id.clone()),
        ("node_name".to_string(), sandbox.node_name.clone()),
        ("cp_url".to_string(), provisioner.cp_url.clone()),
        (
            "bosun_version".to_string(),
            bosun_common::version::VERSION.to_string(),
        ),
        ("join_token".to_string(), join_token),
    ]);
    info!(job_id = %claimed.id, sandbox_id = %sandbox.id, action = claimed.action.as_str(), "job claimed");
    Ok(Json(ClaimJobResponse {
        job: Some(ProvisionJob {
            id: claimed.id,
            action: claimed.action,
            sandbox_id: sandbox.id,
            main_tf: claimed.main_tf,
            variables,
            state: claimed.state,
        }),
    }))
}

/// A provisioner reports how a job ended. A destroy that succeeded, and an
/// apply that failed, remove the sandbox's node, so its token stops working.
#[instrument(skip_all, fields(team_id = %node.team_id.as_str(), node = %node.name, job_id = %path.id))]
pub(crate) async fn finish_job(
    State(state): State<Arc<AppState>>,
    AuthenticatedNode(node): AuthenticatedNode,
    ApiPath(path): ApiPath<IdPath<String>>,
    ApiJson(outcome): ApiJson<JobOutcome>,
) -> Result<StatusCode, ApiError> {
    let store = team_store(&state, node.team_id.clone());
    if path.id.starts_with("check-") {
        let finished = store
            .finish_check(&path.id, &node.name, outcome.ok, &outcome.log, now_secs())
            .await?;
        if !finished {
            return Err(ApiError::JobNotFound { id: path.id });
        }
        info!(ok = outcome.ok, "check finished");
        return Ok(StatusCode::NO_CONTENT);
    }
    let finished = store
        .finish_job(
            &path.id,
            &node.name,
            outcome.ok,
            outcome.state.as_deref(),
            &outcome.log,
            now_secs(),
        )
        .await?
        .ok_or(ApiError::JobNotFound {
            id: path.id.clone(),
        })?;
    let job = store
        .sandbox_job(&path.id)
        .await?
        .ok_or(ApiError::JobNotFound {
            id: path.id.clone(),
        })?;
    info!(sandbox_id = %job.sandbox_id, action = finished.action.as_str(), ok = finished.ok, "job finished");
    let remove_node = matches!(
        (finished.action, finished.ok),
        (JobAction::Destroy, true) | (JobAction::Apply, false)
    );
    if remove_node && let Some(sandbox) = store.sandbox(&job.sandbox_id).await? {
        state
            .directory
            .delete_node(&node.team_id, &sandbox.node_name)
            .await?;
        state.registry.remove(&node.team_id, &sandbox.node_name);
        state.tunnels.close(&node.team_id, &sandbox.node_name);
    }
    Ok(StatusCode::NO_CONTENT)
}

fn team_store(state: &AppState, team: TeamId) -> TeamStore {
    TeamStore::for_team(state.directory.pool().clone(), &state.master_key, team)
}

// ---- Team routes ----

/// The body of `PUT /api/v1/teams/{team}/templates/{name}`: the next version
/// of a template.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct SaveTemplateRequest {
    /// What the template makes, for the agent and the team.
    pub description: String,
    /// How the sandboxes it makes are separated from their machine.
    pub isolation: Isolation,
    /// The labels a provisioner must carry to run the template.
    #[serde(default)]
    pub labels: Vec<String>,
    /// The OpenTofu module. Each job passes it the variables `sandbox_id`,
    /// `node_name`, `cp_url`, `bosun_version`, `join_token` and
    /// `bosun_binary`; it declares the ones it uses.
    pub main_tf: String,
}

#[derive(Deserialize)]
pub(crate) struct TemplatePath {
    name: String,
}

/// A template with every version, the newest first, and the provisioners'
/// checks of the newest version.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct TemplateVersions {
    pub name: String,
    pub versions: Vec<SandboxTemplate>,
    pub checks: Vec<TemplateCheck>,
}

/// The newest version of a template, with the provisioners' checks of it.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct TemplateSummary {
    #[serde(flatten)]
    pub template: SandboxTemplate,
    pub checks: Vec<TemplateCheck>,
}

/// A sandbox with its jobs, the oldest first.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct SandboxWithJobs {
    #[serde(flatten)]
    pub sandbox: Sandbox,
    pub jobs: Vec<SandboxJob>,
}

/// Whether `name` can name a template: 1 to 64 bytes of letters, digits, `.`,
/// `_` and `-`.
fn template_name_is_valid(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn check_template(name: &str, request: &SaveTemplateRequest) -> Result<(), ApiError> {
    let invalid = |detail: &str| ApiError::TemplateInvalid {
        detail: detail.to_string(),
    };
    if !template_name_is_valid(name) {
        return Err(invalid(
            "a name is 1 to 64 letters, digits, dots, underscores and hyphens",
        ));
    }
    if request.description.trim().is_empty() {
        return Err(invalid("a template needs a description"));
    }
    if request.main_tf.trim().is_empty() {
        return Err(invalid("main_tf is empty"));
    }
    if request.main_tf.len() > MAIN_TF_LIMIT {
        return Err(invalid("main_tf is larger than 256 KiB"));
    }
    check_module(&request.main_tf).map_err(|detail| ApiError::TemplateInvalid { detail })?;
    if request
        .labels
        .iter()
        .any(|label| !template_name_is_valid(label))
    {
        return Err(invalid(
            "a label is 1 to 64 letters, digits, dots, underscores and hyphens",
        ));
    }
    Ok(())
}

/// The checks the control plane makes of a module without running it: it
/// parses as HCL, every variable it declares without a default is one a job
/// passes, and it uses `join_token`, without which a sandbox cannot join.
/// The control plane does not run `tofu`, because that starts the providers
/// the module names.
fn check_module(main_tf: &str) -> Result<(), String> {
    let body = hcl::parse(main_tf).map_err(|error| format!("main.tf does not parse: {error}"))?;
    for block in body
        .blocks()
        .filter(|block| block.identifier() == "variable")
    {
        let Some(name) = block.labels().first().map(|label| label.as_str()) else {
            return Err("a variable block has no name".into());
        };
        let has_default = block
            .body()
            .attributes()
            .any(|attribute| attribute.key() == "default");
        let passed = VARIABLES.contains(&name) || name == "bosun_binary";
        if !has_default && !passed {
            return Err(format!(
                "variable {name} has no default, and no job passes it; give it a default"
            ));
        }
    }
    if !main_tf.contains("var.join_token") {
        return Err(
            "main.tf never uses var.join_token, so a sandbox it makes cannot join the team".into(),
        );
    }
    Ok(())
}

#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id))]
pub(crate) async fn templates(caller: Caller) -> Result<Json<Vec<TemplateSummary>>, ApiError> {
    let mut answer = Vec::new();
    for template in caller.store.list_templates().await? {
        let checks = caller
            .store
            .template_checks(&template.name, template.version)
            .await?;
        answer.push(TemplateSummary { template, checks });
    }
    Ok(Json(answer))
}

#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, template = %path.name))]
pub(crate) async fn template(
    caller: Caller,
    ApiPath(path): ApiPath<TemplatePath>,
) -> Result<Json<TemplateVersions>, ApiError> {
    let versions = caller.store.template_versions(&path.name).await?;
    let newest = versions
        .first()
        .map(|template| template.version)
        .unwrap_or(0);
    let checks = caller.store.template_checks(&path.name, newest).await?;
    Ok(Json(TemplateVersions {
        name: path.name,
        versions,
        checks,
    }))
}

#[instrument(skip_all, fields(team_id = %admin.team_id.as_str(), user_id = %admin.user_id, template = %path.name))]
pub(crate) async fn save_template(
    Admin(admin): Admin,
    ApiPath(path): ApiPath<TemplatePath>,
    ApiJson(request): ApiJson<SaveTemplateRequest>,
) -> Result<Json<SandboxTemplate>, ApiError> {
    check_template(&path.name, &request)?;
    let saved = admin
        .store
        .save_template(
            &path.name,
            &TemplateFields {
                description: request.description.trim(),
                isolation: request.isolation,
                labels: &request.labels,
                main_tf: &request.main_tf,
            },
            &admin.user_id,
            now_secs(),
        )
        .await?;
    info!(version = saved.version, "template saved");
    Ok(Json(saved))
}

#[instrument(skip_all, fields(team_id = %admin.team_id.as_str(), user_id = %admin.user_id, template = %path.name))]
pub(crate) async fn delete_template(
    Admin(admin): Admin,
    ApiPath(path): ApiPath<TemplatePath>,
) -> Result<StatusCode, ApiError> {
    admin.store.delete_template(&path.name).await?;
    info!("template deleted");
    Ok(StatusCode::NO_CONTENT)
}

/// The most trials of one template a list shows.
const TRIALS_LISTED: i64 = 10;

/// Starts a trial of template `name`'s newest version: a sandbox that is
/// made, checked and destroyed. It answers at once; the trial's progress is
/// read from `GET .../templates/{name}/trials`.
#[instrument(skip_all, fields(team_id = %admin.team_id.as_str(), user_id = %admin.user_id, template = %path.name))]
pub(crate) async fn start_trial(
    State(state): State<Arc<AppState>>,
    Admin(admin): Admin,
    ApiPath(path): ApiPath<TemplatePath>,
) -> Result<(StatusCode, Json<SandboxWithJobs>), ApiError> {
    let template = admin.store.template(&path.name).await?;
    let Some(provisioner) = state.loops.provisioner() else {
        return Err(ApiError::TrialRefused {
            detail: "this control plane runs no sandboxes".into(),
        });
    };
    let trial_id = uuid::Uuid::new_v4().simple().to_string();
    let sandbox = start_sandbox(
        &provisioner.nodes,
        &provisioner.cp_url,
        &admin.store,
        &template,
        SandboxPurpose::Trial,
        &format!("trial-{trial_id}"),
        &admin.user_id,
    )
    .await
    .map_err(|error| match error {
        ProvisionError::Failed(detail) => ApiError::TrialRefused { detail },
        ProvisionError::Internal(error) => ApiError::Internal(error),
    })?;
    tokio::spawn(run_trial(
        provisioner.nodes.clone(),
        provisioner.commands.clone(),
        provisioner.tunnels.clone(),
        admin.store.clone(),
        sandbox.clone(),
    ));
    let jobs = admin.store.sandbox_jobs(&sandbox.id).await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(SandboxWithJobs { sandbox, jobs }),
    ))
}

/// The newest trials of template `name`, with their jobs.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, template = %path.name))]
pub(crate) async fn trials(
    caller: Caller,
    ApiPath(path): ApiPath<TemplatePath>,
) -> Result<Json<Vec<SandboxWithJobs>>, ApiError> {
    caller.store.template(&path.name).await?;
    let mut answer = Vec::new();
    for sandbox in caller
        .store
        .template_trials(&path.name, TRIALS_LISTED)
        .await?
    {
        let jobs = caller.store.sandbox_jobs(&sandbox.id).await?;
        answer.push(SandboxWithJobs { sandbox, jobs });
    }
    Ok(Json(answer))
}

#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, session_id = %path.id))]
pub(crate) async fn session_sandboxes(
    caller: Caller,
    ApiPath(path): ApiPath<IdPath<String>>,
) -> Result<Json<Vec<SandboxWithJobs>>, ApiError> {
    if caller.store.get_session(&path.id).await?.is_none() {
        return Err(ApiError::SessionNotFound { id: path.id });
    }
    let mut answer = Vec::new();
    for sandbox in caller.store.session_sandboxes(&path.id).await? {
        let jobs = caller.store.sandbox_jobs(&sandbox.id).await?;
        answer.push(SandboxWithJobs { sandbox, jobs });
    }
    Ok(Json(answer))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODULE: &str = "resource \"x\" \"y\" { token = var.join_token }";

    fn request(main_tf: &str) -> SaveTemplateRequest {
        SaveTemplateRequest {
            description: "A container".into(),
            isolation: Isolation::Container,
            labels: vec!["docker".into()],
            main_tf: main_tf.into(),
        }
    }

    #[test]
    fn a_template_needs_a_valid_name_a_description_and_a_module() {
        assert!(check_template("docker", &request(MODULE)).is_ok());
        assert!(check_template("", &request(MODULE)).is_err());
        assert!(check_template("a/b", &request(MODULE)).is_err());
        assert!(check_template("docker", &request("  ")).is_err());
        let mut no_description = request(MODULE);
        no_description.description = " ".into();
        assert!(check_template("docker", &no_description).is_err());
        let mut bad_label = request(MODULE);
        bad_label.labels = vec!["has space".into()];
        assert!(check_template("docker", &bad_label).is_err());
        let large = "#".repeat(MAIN_TF_LIMIT + 1);
        assert!(check_template("docker", &request(&large)).is_err());
    }

    #[test]
    fn the_shipped_docker_template_passes_the_static_checks() {
        let main_tf = include_str!("../../../deploy/templates/docker/main.tf");
        assert_eq!(check_module(main_tf), Ok(()));
    }

    #[test]
    fn a_module_that_does_not_parse_is_refused() {
        assert!(check_module("resource \"a\" \"b\" {").is_err());
    }

    #[test]
    fn a_variable_no_job_passes_needs_a_default() {
        let uses_token = "resource \"x\" \"y\" { token = var.join_token }\n";
        assert!(check_module(&format!("variable \"region\" {{}}\n{uses_token}")).is_err());
        assert!(
            check_module(&format!(
                "variable \"region\" {{ default = \"eu\" }}\n{uses_token}"
            ))
            .is_ok()
        );
        assert!(check_module(&format!("variable \"join_token\" {{}}\n{uses_token}")).is_ok());
    }

    #[test]
    fn a_module_that_never_uses_the_join_token_is_refused() {
        assert!(check_module("resource \"x\" \"y\" { name = var.node_name }\n").is_err());
    }

    #[test]
    fn the_template_list_names_each_template_with_its_isolation() {
        let template = SandboxTemplate {
            name: "docker".into(),
            version: 2,
            description: "A container on the provisioner's Docker".into(),
            isolation: Isolation::Container,
            labels: Vec::new(),
            main_tf: String::new(),
            created_by: "u1".into(),
            created_at_secs: 0,
        };
        let list = template_list(&[template]);
        assert!(list.contains("docker (container)"));
        assert!(template_list(&[]).contains("no templates"));
    }
}
