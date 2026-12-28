//! The setup tools: how a conversation's agents set up where they work. A
//! conversation is a root session and every session below it. `provision`
//! makes a sandbox, `release` destroys one, `workspace` makes a workspace on
//! a machine, `clone` clones a repository into a workspace, `remove` removes
//! a workspace or a clone, and `note` replaces a workspace's note. The
//! control plane runs them and records each row; the directory work runs on
//! the machine, through the session's executor there.

use std::collections::HashMap;
use std::collections::HashSet;
use std::pin::Pin;
use std::sync::Arc;
use std::time::SystemTime;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use bosun_agent::agent_loop::SetupError;
use bosun_agent::agent_loop::SetupTools;
use bosun_common::edits::GITHUB_TOKEN_SECRET;
use bosun_common::edits::github_https_url;
use bosun_common::session::Session;
use bosun_common::tool::MAX_CONVERSATION_SANDBOXES;
use bosun_common::tool::MAX_NOTE_CHARS;
use bosun_common::types::CloneView;
use bosun_common::types::ConversationPlaceView;
use bosun_common::types::MachineKind;
use bosun_common::types::MachineState;
use bosun_common::types::MachineView;
use bosun_common::types::MadeBy;
use bosun_common::types::WorkspaceView;
use bosun_store::sandboxes::CreatedSandbox;
use bosun_store::sandboxes::Sandbox;
use bosun_store::sandboxes::SandboxPurpose;
use bosun_store::sandboxes::SandboxStatus;
use bosun_store::store::StoreError;
use bosun_store::team_store::TeamId;
use bosun_store::team_store::TeamStore;
use bosun_store::workspaces::ConversationPlace;
use bosun_store::workspaces::Created;
use bosun_store::workspaces::RepoClone;
use bosun_store::workspaces::Workspace;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use tracing::info;
use tracing::instrument;

use crate::api::ApiError;
use crate::api::AppState;
use crate::api::IdPath;
use crate::extract::ApiPath;
use crate::extract::Caller;
use crate::registry::NodeRegistry;
use crate::sandboxes::queue_destroy;
use crate::sandboxes::start_sandbox;
use crate::sandboxes::template_list;
use crate::sandboxes::wait_until_joined;
use crate::tools::call_executor;
use crate::tools::check_machine;
use crate::tunnel::TunnelRegistry;

/// What the setup tools need: the team's nodes, their tunnels, and the URL a
/// sandbox reaches the control plane at.
pub struct ConversationSetup {
    pub nodes: Arc<NodeRegistry>,
    pub tunnels: Arc<TunnelRegistry>,
    /// The configured `public_url`. Empty when none is set, and then no
    /// sandbox can join.
    pub cp_url: String,
}

impl SetupTools for ConversationSetup {
    fn run(
        &self,
        store: TeamStore,
        session_id: String,
        tool: String,
        args: Value,
    ) -> Pin<Box<dyn Future<Output = Result<String, SetupError>> + Send>> {
        let nodes = self.nodes.clone();
        let tunnels = self.tunnels.clone();
        let cp_url = self.cp_url.clone();
        Box::pin(async move {
            let session = store
                .get_session(&session_id)
                .await
                .map_err(internal)?
                .ok_or_else(|| failed(format!("session {session_id} was not found")))?;
            let setup = Setup {
                nodes: &nodes,
                tunnels: &tunnels,
                cp_url: &cp_url,
                store: &store,
                session: &session,
            };
            match tool.as_str() {
                "provision" => setup.provision(optional(&args, "template")).await,
                "release" => setup.release(required(&args, "machine")?).await,
                "workspace" => {
                    setup
                        .workspace(
                            required(&args, "machine")?,
                            required(&args, "path")?,
                            args.get("note").and_then(Value::as_str).unwrap_or(""),
                        )
                        .await
                }
                "clone" => {
                    setup
                        .clone_repo(
                            required(&args, "machine")?,
                            required(&args, "workspace")?,
                            required(&args, "repo")?,
                            optional(&args, "ref"),
                            optional(&args, "name"),
                        )
                        .await
                }
                "remove" => {
                    setup
                        .remove(required(&args, "machine")?, required(&args, "path")?)
                        .await
                }
                "note" => {
                    setup
                        .note(
                            required(&args, "machine")?,
                            required(&args, "path")?,
                            args.get("text").and_then(Value::as_str).unwrap_or(""),
                        )
                        .await
                }
                other => Err(failed(format!("{other} is not a setup tool"))),
            }
        })
    }

    fn lost_machines(&self, team: &TeamId, machines: &[String]) -> HashSet<String> {
        machines
            .iter()
            .filter(|machine| !self.tunnels.has_tunnel(team, machine))
            .cloned()
            .collect()
    }

    fn homes(&self, team: &TeamId, machines: &[String]) -> HashMap<String, String> {
        let now = SystemTime::now();
        machines
            .iter()
            .filter_map(|machine| {
                let home = self.nodes.node(team, machine, now)?.home?;
                Some((machine.clone(), home))
            })
            .collect()
    }
}

fn failed(reason: impl Into<String>) -> SetupError {
    SetupError::Failed(reason.into())
}

/// The answer to a `provision` that made `sandbox`. It names the sandbox's
/// home directory when the sandbox reported one, since its commands may not
/// write anywhere else.
fn provisioned_text(sandbox: &Sandbox, home: Option<&str>) -> String {
    let mut text = format!(
        "Sandbox {} from template {} (version {}) is ready. It is this conversation's own machine: name it as `machine`, and make a workspace on it for the work.",
        sandbox.node_name, sandbox.template, sandbox.template_version
    );
    if let Some(home) = home {
        text.push_str(&format!(
            " Its commands run as a user whose home directory is {home}: make workspaces under it."
        ));
    }
    text
}

fn internal(error: StoreError) -> SetupError {
    SetupError::Internal(anyhow::Error::new(error))
}

fn required<'a>(args: &'a Value, key: &str) -> Result<&'a str, SetupError> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| failed(format!("the call needs `{key}`")))
}

fn optional<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn now_secs() -> i64 {
    bosun_common::time::unix_secs(SystemTime::now())
}

/// The name a clone of `repo` gets when the call names none: the last part
/// of its path, without `.git`.
pub fn default_clone_name(repo: &str) -> Option<String> {
    let trimmed = repo.trim_end_matches('/');
    let last = trimmed.rsplit(['/', ':']).next()?;
    let name = last.strip_suffix(".git").unwrap_or(last);
    (!name.is_empty() && name != "." && name != "..").then(|| name.to_string())
}

/// One setup call: the session that makes it and what it reaches.
struct Setup<'a> {
    nodes: &'a NodeRegistry,
    tunnels: &'a TunnelRegistry,
    cp_url: &'a str,
    store: &'a TeamStore,
    session: &'a Session,
}

impl Setup<'_> {
    fn conversation(&self) -> &str {
        self.session.conversation_id()
    }

    async fn place(&self) -> Result<ConversationPlace, SetupError> {
        self.store
            .conversation_place(self.conversation())
            .await
            .map_err(internal)
    }

    /// The label the answers give the session that made a row.
    async fn maker(&self, session_id: &str) -> String {
        let persona = match self.store.get_session(session_id).await {
            Ok(Some(session)) => session.persona.unwrap_or_else(|| "default".into()),
            _ => "session".into(),
        };
        format!("{persona} {}", session_id.get(..8).unwrap_or(session_id))
    }

    /// Runs one operation on `machine` through the session's executor there,
    /// and answers its result or the executor's refusal.
    async fn on_machine(&self, machine: &str, op: &str, args: Value) -> Result<Value, SetupError> {
        let outcome = call_executor(
            self.tunnels,
            self.store,
            &self.session.id,
            self.session.permission,
            machine,
            op,
            &args,
        )
        .await
        .map_err(SetupError::Internal)?;
        if outcome.is_error {
            let reason = outcome.content["error"]
                .as_str()
                .unwrap_or("the machine refused the call");
            return Err(failed(reason.to_string()));
        }
        Ok(outcome.content)
    }

    async fn provision(&self, template: Option<&str>) -> Result<String, SetupError> {
        let templates = self.store.list_templates().await.map_err(internal)?;
        let Some(name) = template else {
            let mut answer = template_list(&templates);
            let persistent: Vec<String> = self
                .nodes
                .list(self.store.team_id(), SystemTime::now())
                .into_iter()
                .filter(|node| {
                    node.up && node.runs_sessions() && !node.name.starts_with("sandbox-")
                })
                .map(|node| node.name)
                .collect();
            if persistent.is_empty() {
                answer.push_str("\nNo persistent machine of the team is up.");
            } else {
                answer.push_str(&format!(
                    "\nPersistent machines that are up: {}. Use one only when the person named it in this conversation.",
                    persistent.join(", ")
                ));
            }
            return Ok(answer);
        };
        // A sandbox this session started and that is still provisioning is
        // waited for again, so a call that a restart cut short carries on.
        let place = self.place().await?;
        let existing = place.sandboxes.iter().find(|sandbox| {
            sandbox.session_id == self.session.id && sandbox.status == SandboxStatus::Provisioning
        });
        let sandbox = match existing {
            Some(sandbox) => sandbox.clone(),
            None => {
                let Some(template) = templates.into_iter().find(|t| t.name == name) else {
                    return Err(failed(format!(
                        "the team has no template named {name}; call provision with no template to list them"
                    )));
                };
                let created_by = self
                    .store
                    .session_created_by(&self.session.id)
                    .await
                    .map_err(internal)?;
                match start_sandbox(
                    self.nodes,
                    self.cp_url,
                    self.store,
                    &template,
                    SandboxPurpose::Session,
                    &self.session.id,
                    self.conversation(),
                    &created_by,
                )
                .await?
                {
                    Ok(sandbox) => sandbox,
                    Err(CreatedSandbox::TooMany { sandboxes }) => {
                        let mut listed = Vec::new();
                        for sandbox in &sandboxes {
                            listed.push(format!(
                                "{} (made by {})",
                                sandbox.node_name,
                                self.maker(&sandbox.session_id).await
                            ));
                        }
                        return Err(failed(format!(
                            "this conversation has {} sandboxes already, the most it may have: {}. Release one with `release` first.",
                            sandboxes.len(),
                            listed.join(", ")
                        )));
                    }
                    Err(CreatedSandbox::Created) => {
                        unreachable!("a made sandbox is answered as Ok")
                    }
                }
            }
        };
        let sandbox = wait_until_joined(self.nodes, self.tunnels, self.store, &sandbox.id).await?;
        self.store
            .set_sandbox_status(&sandbox.id, SandboxStatus::Ready, None, now_secs())
            .await
            .map_err(internal)?;
        info!(
            team_id = %self.store.team_id().as_str(),
            session_id = %self.session.id,
            sandbox_id = %sandbox.id,
            node = %sandbox.node_name,
            "sandbox ready"
        );
        let home = self
            .nodes
            .node(self.store.team_id(), &sandbox.node_name, SystemTime::now())
            .and_then(|node| node.home);
        Ok(provisioned_text(&sandbox, home.as_deref()))
    }

    async fn release(&self, machine: &str) -> Result<String, SetupError> {
        let place = self.place().await?;
        let Some(sandbox) = place.sandboxes.iter().find(|s| s.node_name == machine) else {
            return Err(failed(format!(
                "{machine} is not a sandbox of this conversation; only a sandbox can be released"
            )));
        };
        queue_destroy(self.store, &sandbox.id)
            .await
            .map_err(internal)?;
        let forgotten = self
            .store
            .forget_machine(self.conversation(), machine)
            .await
            .map_err(internal)?;
        info!(
            team_id = %self.store.team_id().as_str(),
            session_id = %self.session.id,
            sandbox_id = %sandbox.id,
            "sandbox released"
        );
        Ok(format!(
            "Sandbox {machine} is being destroyed, and its {forgotten} workspaces are forgotten."
        ))
    }

    /// Whether the conversation may make a workspace on `machine`: one of its
    /// sandboxes that is ready, or a persistent machine that is up and that
    /// the person named.
    async fn check_workspace_machine(
        &self,
        place: &ConversationPlace,
        machine: &str,
    ) -> Result<(), SetupError> {
        if place.sandboxes.iter().any(|s| s.node_name == machine)
            || place.workspaces.iter().any(|w| w.machine == machine)
        {
            return check_machine(self.tunnels, self.store.team_id(), place, machine)
                .map_err(failed);
        }
        if self
            .store
            .sandbox_of_node(machine)
            .await
            .map_err(internal)?
            .is_some()
        {
            return Err(failed(format!(
                "{machine} is a sandbox of another conversation"
            )));
        }
        let Some(node) = self
            .nodes
            .node(self.store.team_id(), machine, SystemTime::now())
        else {
            return Err(failed(format!(
                "the team has no machine named {machine}; call provision with no template to list the machines that are up"
            )));
        };
        if !node.runs_sessions() {
            return Err(failed(format!("{machine} runs no sessions")));
        }
        if !self
            .store
            .person_named(self.conversation(), machine)
            .await
            .map_err(internal)?
        {
            return Err(failed(format!(
                "the person has not named {machine} in this conversation, so it cannot be used; ask the person whether to use it, or make a sandbox with `provision`"
            )));
        }
        if !node.up || !self.tunnels.has_tunnel(self.store.team_id(), machine) {
            return Err(failed(format!("machine {machine} is not up")));
        }
        Ok(())
    }

    async fn workspace(&self, machine: &str, path: &str, note: &str) -> Result<String, SetupError> {
        if note.chars().count() > MAX_NOTE_CHARS {
            return Err(failed(format!(
                "a note is at most {MAX_NOTE_CHARS} characters"
            )));
        }
        let place = self.place().await?;
        self.check_workspace_machine(&place, machine).await?;
        let made = self
            .on_machine(machine, "make_workspace", json!({ "path": path }))
            .await?;
        let resolved = made["path"].as_str().unwrap_or(path).to_string();
        let made_dir = made["made"].as_bool().unwrap_or(false);
        let workspace = Workspace {
            id: uuid::Uuid::new_v4().to_string(),
            conversation_id: self.conversation().to_string(),
            machine: machine.to_string(),
            path: resolved.clone(),
            note: note.to_string(),
            made_dir,
            created_by: self.session.id.clone(),
            created_at_secs: now_secs(),
        };
        match self
            .store
            .create_workspace(&workspace)
            .await
            .map_err(internal)?
        {
            Created::Created => {
                info!(
                    team_id = %self.store.team_id().as_str(),
                    session_id = %self.session.id,
                    machine = %machine,
                    made_dir,
                    "workspace made"
                );
                Ok(if made_dir {
                    format!("Workspace {resolved} on {machine} is made.")
                } else {
                    format!(
                        "Workspace {resolved} on {machine} is the directory that was there; removing the workspace only forgets it."
                    )
                })
            }
            Created::Exists => Err(failed(format!(
                "this conversation has a workspace at {resolved} on {machine} already; change its note with `note`"
            ))),
        }
    }

    /// The workspace at `path` on `machine`, or a refusal that says so.
    fn workspace_at<'p>(
        place: &'p ConversationPlace,
        machine: &str,
        path: &str,
    ) -> Result<&'p Workspace, SetupError> {
        match place.at(machine, path) {
            Some((workspace, None)) => Ok(workspace),
            Some((_, Some(_))) => Err(failed(format!(
                "{path} on {machine} is a clone, not a workspace"
            ))),
            None => Err(failed(format!(
                "this conversation has no workspace at {path} on {machine}"
            ))),
        }
    }

    async fn clone_repo(
        &self,
        machine: &str,
        workspace_path: &str,
        repo: &str,
        git_ref: Option<&str>,
        name: Option<&str>,
    ) -> Result<String, SetupError> {
        let place = self.place().await?;
        check_machine(self.tunnels, self.store.team_id(), &place, machine).map_err(failed)?;
        let workspace = Self::workspace_at(&place, machine, workspace_path)?;
        let name = match name {
            Some(name) => name.to_string(),
            None => default_clone_name(repo)
                .ok_or_else(|| failed(format!("{repo} names no repository; pass `name`")))?,
        };
        if place
            .clones_of(&workspace.id)
            .any(|clone| clone.name == name)
        {
            return Err(failed(format!(
                "workspace {} has a clone named {name} already",
                workspace.path
            )));
        }
        // A sandbox has no SSH key and no credentials of its own: it clones
        // a GitHub repository over https, with the team's GITHUB_TOKEN when
        // the team has one. A persistent machine clones with its own.
        let on_sandbox = place.sandboxes.iter().any(|s| s.node_name == machine);
        let has_token = on_sandbox
            && self
                .store
                .secret_names()
                .await
                .map_err(internal)?
                .iter()
                .any(|secret| secret == GITHUB_TOKEN_SECRET);
        let repo_url = if on_sandbox {
            github_https_url(repo).unwrap_or_else(|| repo.to_string())
        } else {
            repo.to_string()
        };
        let secrets: &[&str] = if has_token {
            &[GITHUB_TOKEN_SECRET]
        } else {
            &[]
        };
        let mut args = json!({
            "workspace": workspace.path,
            "repo_url": repo_url,
            "name": name,
            "secrets": secrets,
        });
        if let Some(git_ref) = git_ref {
            args["ref"] = json!(git_ref);
        }
        let cloned = self
            .on_machine(machine, "clone", args)
            .await
            .map_err(|error| match error {
                SetupError::Failed(message) if on_sandbox && !has_token => failed(format!(
                    "{message}\nThe team has no GITHUB_TOKEN secret. A sandbox has no credentials of its own, so it clones a private GitHub repository with that secret: a team member can add it in Setup, Secrets."
                )),
                other => other,
            })?;
        let standards: Vec<String> = cloned["standards"]
            .as_array()
            .map(|names| {
                names
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let clone = RepoClone {
            id: uuid::Uuid::new_v4().to_string(),
            workspace_id: workspace.id.clone(),
            name: name.clone(),
            repo_url: repo.to_string(),
            git_ref: git_ref.map(str::to_string),
            standards: standards.clone(),
            created_by: self.session.id.clone(),
            created_at_secs: now_secs(),
        };
        let path = clone.path_in(&workspace.path);
        if self.store.create_clone(&clone).await.map_err(internal)? == Created::Exists {
            return Err(failed(format!(
                "workspace {} has a clone named {name} already",
                workspace.path
            )));
        }
        info!(
            team_id = %self.store.team_id().as_str(),
            session_id = %self.session.id,
            machine = %machine,
            "clone made"
        );
        let held = if standards.is_empty() {
            "It holds no AGENTS.md or CLAUDE.md.".to_string()
        } else {
            format!(
                "It holds {}: read them before you change the clone.",
                standards.join(" and ")
            )
        };
        Ok(format!("Cloned {repo} into {path} on {machine}. {held}"))
    }

    async fn remove(&self, machine: &str, path: &str) -> Result<String, SetupError> {
        let place = self.place().await?;
        let Some((workspace, clone)) = place.at(machine, path) else {
            return Err(failed(format!(
                "this conversation has no workspace or clone at {path} on {machine}"
            )));
        };
        let up = check_machine(self.tunnels, self.store.team_id(), &place, machine).is_ok();
        match clone {
            Some(clone) => {
                let clone_path = clone.path_in(&workspace.path);
                if !up {
                    return Err(failed(format!("machine {machine} is not up")));
                }
                self.on_machine(machine, "remove", json!({ "path": clone_path }))
                    .await?;
                self.store
                    .remove_clone(self.conversation(), &clone.id)
                    .await
                    .map_err(internal)?;
                Ok(format!("Clone {clone_path} on {machine} is deleted."))
            }
            None => {
                // A workspace's own directory is deleted only when the
                // workspace tool made it; a converted session's clone named
                // `.` is that directory, so it is only forgotten too.
                if workspace.made_dir {
                    if !up {
                        return Err(failed(format!("machine {machine} is not up")));
                    }
                    self.on_machine(machine, "remove", json!({ "path": workspace.path }))
                        .await?;
                }
                self.store
                    .remove_workspace(self.conversation(), &workspace.id)
                    .await
                    .map_err(internal)?;
                Ok(if workspace.made_dir {
                    format!(
                        "Workspace {} on {machine} is deleted, with its clones.",
                        workspace.path
                    )
                } else {
                    format!(
                        "Workspace {} on {machine} is forgotten. Its directory was there before, so it stays.",
                        workspace.path
                    )
                })
            }
        }
    }

    async fn note(&self, machine: &str, path: &str, text: &str) -> Result<String, SetupError> {
        if text.chars().count() > MAX_NOTE_CHARS {
            return Err(failed(format!(
                "a note is at most {MAX_NOTE_CHARS} characters"
            )));
        }
        let place = self.place().await?;
        let workspace = Self::workspace_at(&place, machine, path)?;
        self.store
            .set_workspace_note(self.conversation(), &workspace.id, text)
            .await
            .map_err(internal)?;
        Ok(format!(
            "The note of {} on {machine} is replaced.",
            workspace.path
        ))
    }
}

/// The place of a conversation as the person's screen shows it. `lost`
/// says whether a machine's node is not up.
pub fn place_view(
    place: &ConversationPlace,
    sessions: &[Session],
    lost: impl Fn(&str) -> bool,
) -> ConversationPlaceView {
    let made_by = |session_id: &str, at_secs: i64| MadeBy {
        session_id: session_id.to_string(),
        persona: sessions
            .iter()
            .find(|session| session.id == session_id)
            .and_then(|session| session.persona.clone()),
        at_secs,
    };
    let mut names: Vec<&str> = Vec::new();
    for name in place
        .sandboxes
        .iter()
        .map(|sandbox| sandbox.node_name.as_str())
        .chain(place.workspaces.iter().map(|w| w.machine.as_str()))
    {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    let machines = names
        .into_iter()
        .map(|name| {
            let sandbox = place.sandboxes.iter().find(|s| s.node_name == name);
            let state = match sandbox.map(|sandbox| sandbox.status) {
                Some(SandboxStatus::Provisioning) => MachineState::Provisioning,
                Some(SandboxStatus::Failed) => MachineState::Failed,
                Some(SandboxStatus::Destroying | SandboxStatus::Destroyed) => {
                    MachineState::Destroying
                }
                Some(SandboxStatus::Ready) | None if lost(name) => MachineState::Lost,
                Some(SandboxStatus::Ready) | None => MachineState::Ready,
            };
            let workspaces = place
                .workspaces
                .iter()
                .filter(|workspace| workspace.machine == name)
                .map(|workspace| WorkspaceView {
                    id: workspace.id.clone(),
                    path: workspace.path.clone(),
                    note: workspace.note.clone(),
                    made_by: made_by(&workspace.created_by, workspace.created_at_secs),
                    clones: place
                        .clones_of(&workspace.id)
                        .map(|clone| CloneView {
                            id: clone.id.clone(),
                            name: clone.name.clone(),
                            path: clone.path_in(&workspace.path),
                            repo_url: clone.repo_url.clone(),
                            git_ref: clone.git_ref.clone(),
                            standards: clone.standards.clone(),
                            made_by: made_by(&clone.created_by, clone.created_at_secs),
                        })
                        .collect(),
                })
                .collect();
            MachineView {
                name: name.to_string(),
                kind: if sandbox.is_some() {
                    MachineKind::Sandbox
                } else {
                    MachineKind::Persistent
                },
                state,
                sandbox_id: sandbox.map(|sandbox| sandbox.id.clone()),
                template: sandbox.map(|sandbox| sandbox.template.clone()),
                error: sandbox.and_then(|sandbox| sandbox.error.clone()),
                made_by: sandbox
                    .map(|sandbox| made_by(&sandbox.session_id, sandbox.created_at_secs)),
                workspaces,
            }
        })
        .collect();
    ConversationPlaceView {
        machines,
        sandboxes_in_use: place
            .sandboxes
            .iter()
            .filter(|sandbox| {
                matches!(
                    sandbox.status,
                    SandboxStatus::Provisioning | SandboxStatus::Ready
                )
            })
            .count() as u32,
        sandbox_limit: MAX_CONVERSATION_SANDBOXES as u32,
    }
}

/// The machines, workspaces and clones of session `id`'s conversation.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, session_id = %path.id))]
pub(crate) async fn place(
    State(state): State<Arc<AppState>>,
    caller: Caller,
    ApiPath(path): ApiPath<IdPath<String>>,
) -> Result<Json<ConversationPlaceView>, ApiError> {
    let Some(session) = caller.store.get_session(&path.id).await? else {
        return Err(ApiError::SessionNotFound { id: path.id });
    };
    let conversation = session.conversation_id();
    let place = caller.store.conversation_place(conversation).await?;
    let sessions = caller.store.tree_sessions(conversation).await?;
    let view = place_view(&place, &sessions, |machine| {
        !state.tunnels.has_tunnel(&caller.team_id, machine)
    });
    Ok(Json(view))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct SandboxPath {
    id: String,
    sandbox: String,
}

/// The person gives back sandbox `sandbox` of session `id`'s conversation:
/// it is destroyed, and its workspaces and clones are forgotten.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, session_id = %path.id, sandbox_id = %path.sandbox))]
pub(crate) async fn release_sandbox(
    caller: Caller,
    ApiPath(path): ApiPath<SandboxPath>,
) -> Result<StatusCode, ApiError> {
    let Some(session) = caller.store.get_session(&path.id).await? else {
        return Err(ApiError::SessionNotFound { id: path.id });
    };
    let conversation = session.conversation_id();
    let Some(sandbox) = caller
        .store
        .conversation_sandboxes(conversation)
        .await?
        .into_iter()
        .find(|sandbox| sandbox.id == path.sandbox)
    else {
        return Err(ApiError::SandboxNotFound { id: path.sandbox });
    };
    queue_destroy(&caller.store, &sandbox.id).await?;
    caller
        .store
        .forget_machine(conversation, &sandbox.node_name)
        .await?;
    info!(sandbox_id = %sandbox.id, "the person gave back a sandbox");
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clone_is_named_after_its_repository() {
        for (repo, name) in [
            ("https://github.com/o/lanyard-rs", "lanyard-rs"),
            ("https://github.com/o/lanyard-rs.git", "lanyard-rs"),
            ("git@github.com:o/lanyard-rs.git", "lanyard-rs"),
            ("https://example.com/a/b/", "b"),
        ] {
            assert_eq!(default_clone_name(repo).as_deref(), Some(name), "{repo}");
        }
        assert_eq!(default_clone_name(""), None);
    }

    #[test]
    fn a_provisioned_sandbox_names_its_home_directory_when_it_reported_one() {
        let sandbox = Sandbox {
            id: "3f2a".into(),
            purpose: SandboxPurpose::Session,
            session_id: "s1".into(),
            conversation_id: "s1".into(),
            created_by: "u1".into(),
            template: "lanyard-vm".into(),
            template_version: 1,
            node_name: "sandbox-3f2a".into(),
            status: SandboxStatus::Ready,
            error: None,
            created_at_secs: 0,
            updated_at_secs: 0,
            ready_at_secs: Some(0),
        };

        let text = provisioned_text(&sandbox, Some("/home/dev"));
        assert!(
            text.ends_with(
                " Its commands run as a user whose home directory is /home/dev: make workspaces under it."
            ),
            "{text}"
        );
        assert!(!provisioned_text(&sandbox, None).contains("home directory"));
    }
}
