//! The Edits view's routes: the changes in one clone of a conversation, one
//! file's diff, the clone's pull request on GitHub, push, opening a pull
//! request, and a message to the root about one file. Each route names the
//! clone with `clone`; a conversation with one clone needs none. The
//! `GITHUB_TOKEN` secret is the token for push to GitHub over HTTPS and for
//! GitHub's API.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;
use std::time::SystemTime;

use anyhow::Context;
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use bosun_common::edits::BranchPullRequest;
use bosun_common::edits::ChangesQuery;
use bosun_common::edits::Check;
use bosun_common::edits::CheckState;
use bosun_common::edits::CloneQuery;
use bosun_common::edits::DiffQuery;
use bosun_common::edits::EditMessageRequest;
use bosun_common::edits::GITHUB_TOKEN_SECRET;
use bosun_common::edits::OpenPullRequestRequest;
use bosun_common::edits::PrState;
use bosun_common::edits::PrUnavailable;
use bosun_common::edits::PullRequest;
use bosun_common::edits::PushResult;
use bosun_common::edits::ReviewState;
use bosun_common::edits::SessionChanges;
use bosun_common::edits::edit_message;
use bosun_common::git_state::FileDiff;
use bosun_common::git_state::GitState;
use bosun_common::git_state::working_copy_path_is_valid;
use bosun_common::session::Session;
use bosun_store::store::StoreError;
use bosun_store::team_store::TeamStore;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use tracing::info;
use tracing::instrument;

use crate::api::ApiError;
use crate::api::AppState;
use crate::api::IdPath;
use crate::api::message_root;
use crate::extract::ApiJson;
use crate::extract::ApiPath;
use crate::extract::ApiQuery;
use crate::extract::Caller;
use crate::git_state_cache::Freshness;
use crate::git_state_cache::GitRead;
use crate::git_state_cache::WorkingCopy;
use crate::skills_repos::GitHubClient;
use crate::tools::call_executor;

/// The clone's changes against the main branch, from the control plane's
/// last read of it unless a read is due.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, session_id = %id))]
pub(crate) async fn changes(
    State(state): State<Arc<AppState>>,
    caller: Caller,
    ApiPath(IdPath { id }): ApiPath<IdPath<String>>,
    ApiQuery(query): ApiQuery<ChangesQuery>,
) -> Result<Json<SessionChanges>, ApiError> {
    let freshness = if query.refresh {
        Freshness::Now
    } else {
        Freshness::Cached
    };
    let target = target(&caller.store, &id, query.clone.as_deref()).await?;
    let read = git_state(&state, &caller.store, &target, freshness).await?;
    Ok(Json(SessionChanges::from_git_state(
        &read.git,
        read.read_at_ms,
    )))
}

/// One file's diff against the fork point.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, session_id = %id))]
pub(crate) async fn diff(
    State(state): State<Arc<AppState>>,
    caller: Caller,
    ApiPath(IdPath { id }): ApiPath<IdPath<String>>,
    ApiQuery(query): ApiQuery<DiffQuery>,
) -> Result<Json<FileDiff>, ApiError> {
    if !working_copy_path_is_valid(&query.path) {
        return Err(ApiError::PathInvalid { path: query.path });
    }
    let target = target(&caller.store, &id, query.clone.as_deref()).await?;
    let reply = executor_call(
        &state,
        &caller.store,
        &target,
        "git_diff",
        json!({ "path": query.path }),
    )
    .await?;
    let diff: Option<FileDiff> =
        serde_json::from_value(reply).context("failed to read the node's diff")?;
    diff.map(Json).ok_or(ApiError::NoWorkingCopy {
        id: target.session.id,
    })
}

/// The reader writes to the tree's root about the edit to one file, which
/// the message names.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, session_id = %id))]
pub(crate) async fn edit_message_route(
    State(state): State<Arc<AppState>>,
    caller: Caller,
    ApiPath(IdPath { id }): ApiPath<IdPath<String>>,
    ApiQuery(query): ApiQuery<CloneQuery>,
    ApiJson(req): ApiJson<EditMessageRequest>,
) -> Result<StatusCode, ApiError> {
    let content = req.content.trim();
    if content.is_empty() {
        return Err(ApiError::MessageEmpty);
    }
    if !working_copy_path_is_valid(&req.path) {
        return Err(ApiError::PathInvalid { path: req.path });
    }
    let target = target(&caller.store, &id, query.clone.as_deref()).await?;
    // The message names the file on its machine, so the agent finds it in
    // whichever clone it is.
    let file = format!(
        "{}/{} on {}",
        target.dir.trim_end_matches('/'),
        req.path,
        target.machine
    );
    message_root(
        &state,
        &caller.store,
        target.session.conversation_id(),
        edit_message(&file, content),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The branch's newest pull request, or why it cannot be read.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, session_id = %id))]
pub(crate) async fn pull_request(
    State(state): State<Arc<AppState>>,
    caller: Caller,
    ApiPath(IdPath { id }): ApiPath<IdPath<String>>,
    ApiQuery(query): ApiQuery<CloneQuery>,
) -> Result<Json<BranchPullRequest>, ApiError> {
    let target = target(&caller.store, &id, query.clone.as_deref()).await?;
    let read = git_state(&state, &caller.store, &target, Freshness::Cached).await?;
    let git = &read.git;
    let target = match github_target(&state, &caller.store, git, TokenUse::Read).await? {
        Ok(target) => target,
        Err(reason) => return Ok(Json(BranchPullRequest::unavailable(reason))),
    };
    let pr = read_pull_request(&target)
        .await
        .map_err(|error| ApiError::GithubFailed {
            detail: error.to_string(),
        })?;
    Ok(Json(BranchPullRequest::read(pr, git.branch_on_origin)))
}

/// Opens a pull request from the session's branch into the repository's
/// default branch.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, session_id = %id))]
pub(crate) async fn open_pull_request(
    State(state): State<Arc<AppState>>,
    caller: Caller,
    ApiPath(IdPath { id }): ApiPath<IdPath<String>>,
    ApiQuery(query): ApiQuery<CloneQuery>,
    ApiJson(req): ApiJson<OpenPullRequestRequest>,
) -> Result<Json<PullRequest>, ApiError> {
    let title = req.title.trim();
    if title.is_empty() {
        return Err(ApiError::TitleEmpty);
    }
    let target = target(&caller.store, &id, query.clone.as_deref()).await?;
    let read = git_state(&state, &caller.store, &target, Freshness::Cached).await?;
    let target = match github_target(&state, &caller.store, &read.git, TokenUse::Counted).await? {
        Ok(target) => target,
        Err(PrUnavailable::NoToken) => return Err(ApiError::GithubTokenMissing),
        Err(PrUnavailable::NoOrigin) => return Err(ApiError::NoOrigin { id }),
        Err(PrUnavailable::NotGithub) => return Err(ApiError::NotOnGithub { id }),
        Err(PrUnavailable::NoBranch) => return Err(ApiError::NoBranch { id }),
    };
    let opened = async {
        let repo = target.github.api_json(&target.repo_path(), &[]).await?;
        let base = repo["default_branch"]
            .as_str()
            .context("GitHub named no default branch")?;
        let created = target
            .github
            .post_json(
                &format!("{}/pulls", target.repo_path()),
                &json!({
                    "title": title,
                    "body": req.body,
                    "head": target.branch,
                    "base": base,
                }),
            )
            .await?;
        parse_pull(&created)
            .map(|(pr, _)| pr)
            .context("GitHub's answer holds no pull request")
    }
    .await
    .map_err(|error: anyhow::Error| ApiError::GithubFailed {
        detail: error.to_string(),
    })?;
    info!(session_id = %id, number = opened.number, "the reader opened a pull request");
    Ok(Json(opened))
}

/// Runs `git push -u origin HEAD` in the clone through the
/// executor's `git_push`. An `origin` on GitHub over HTTPS needs the
/// `GITHUB_TOKEN` secret; any other `origin` pushes with the node's own
/// credentials, such as its SSH keys.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, session_id = %id))]
pub(crate) async fn push(
    State(state): State<Arc<AppState>>,
    caller: Caller,
    ApiPath(IdPath { id }): ApiPath<IdPath<String>>,
    ApiQuery(query): ApiQuery<CloneQuery>,
) -> Result<Json<PushResult>, ApiError> {
    let target = target(&caller.store, &id, query.clone.as_deref()).await?;
    let read = git_state(&state, &caller.store, &target, Freshness::Now).await?;
    let needs_token = read.git.origin.as_deref().is_some_and(is_github_https);
    let secrets: &[&str] = if needs_token {
        let names = caller.store.secret_names().await?;
        if !names.iter().any(|name| name == GITHUB_TOKEN_SECRET) {
            return Err(ApiError::GithubTokenMissing);
        }
        &[GITHUB_TOKEN_SECRET]
    } else {
        &[]
    };
    let reply = executor_call(
        &state,
        &caller.store,
        &target,
        "git_push",
        json!({ "secrets": secrets }),
    )
    .await;
    state
        .loops
        .git_states
        .reader_changed(&target.copy(&caller.team_id));
    let reply = reply?;
    let outcome: PushOutcome =
        serde_json::from_value(reply).context("failed to read the node's push outcome")?;
    let output = caller.store.redactor().await?.redact_text(&outcome.output);
    if outcome.exit_code != 0 {
        return Err(ApiError::PushFailed { output });
    }
    info!(session_id = %id, "the reader pushed the session's branch");
    Ok(Json(PushResult { output }))
}

/// What the executor's `git_push` answers.
#[derive(Deserialize)]
struct PushOutcome {
    output: String,
    exit_code: i32,
}

/// Whether git sends `origin`'s credentials over HTTPS to GitHub, where the
/// executor's credential helper answers with the token.
fn is_github_https(origin: &str) -> bool {
    origin
        .trim()
        .get(..8)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
        && github_repo(origin).is_some()
}

/// The clone an Edits request acts on: the session it was asked through,
/// and the clone's machine and directory.
struct Target {
    session: Session,
    machine: String,
    dir: String,
}

impl Target {
    fn copy(&self, team: &bosun_store::team_store::TeamId) -> WorkingCopy {
        WorkingCopy::at(team, &self.machine, &self.dir)
    }
}

/// The clone `clone` of session `id`'s conversation, or its only one. A
/// conversation with no clone uses its only workspace, as a session started
/// in a folder that is a repository does.
async fn target(store: &TeamStore, id: &str, clone: Option<&str>) -> Result<Target, ApiError> {
    let session = store
        .get_session(id)
        .await?
        .ok_or_else(|| ApiError::SessionNotFound { id: id.to_string() })?;
    let place = store.conversation_place(session.conversation_id()).await?;
    let mut candidates: Vec<(String, String, String)> = Vec::new();
    for workspace in &place.workspaces {
        for repo in place.clones_of(&workspace.id) {
            candidates.push((
                repo.id.clone(),
                workspace.machine.clone(),
                repo.path_in(&workspace.path),
            ));
        }
    }
    if candidates.is_empty() {
        candidates = place
            .workspaces
            .iter()
            .map(|w| (w.id.clone(), w.machine.clone(), w.path.clone()))
            .collect();
    }
    let chosen = match clone {
        Some(clone) => candidates
            .into_iter()
            .find(|(candidate, _, _)| candidate == clone)
            .ok_or_else(|| ApiError::CloneNotFound {
                id: clone.to_string(),
            })?,
        None => match candidates.len() {
            0 => {
                return Err(ApiError::NoWorkingCopy {
                    id: session.id.clone(),
                });
            }
            1 => candidates.remove(0),
            _ => {
                return Err(ApiError::CloneRequired {
                    clones: candidates
                        .iter()
                        .map(|(id, machine, dir)| format!("{id} ({dir} on {machine})"))
                        .collect::<Vec<_>>()
                        .join(", "),
                });
            }
        },
    };
    let (_, machine, dir) = chosen;
    Ok(Target {
        session,
        machine,
        dir,
    })
}

fn ensure_node_up(state: &AppState, store: &TeamStore, machine: &str) -> Result<(), ApiError> {
    if state.tunnels.has_tunnel(store.team_id(), machine) {
        Ok(())
    } else {
        Err(ApiError::NodeNotUp {
            node: machine.to_string(),
        })
    }
}

/// Runs a read in the clone and returns its result. A refusal is
/// `node_rejected` with the executor's reason.
async fn executor_call(
    state: &AppState,
    store: &TeamStore,
    target: &Target,
    op: &str,
    mut args: Value,
) -> Result<Value, ApiError> {
    ensure_node_up(state, store, &target.machine)?;
    args["dir"] = json!(target.dir);
    let outcome = call_executor(
        &state.tunnels,
        store,
        &target.session.id,
        target.session.permission,
        &target.machine,
        op,
        &args,
    )
    .await
    .with_context(|| format!("failed to call {op} on the node"))?;
    if outcome.is_error {
        return Err(ApiError::NodeRejected {
            node: target.machine.clone(),
            detail: outcome.content["error"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        });
    }
    Ok(outcome.content)
}

/// The clone read through the control plane's cache.
async fn git_state(
    state: &AppState,
    store: &TeamStore,
    target: &Target,
    freshness: Freshness,
) -> Result<Arc<GitRead>, ApiError> {
    // A cached read must not hide a node that is down.
    ensure_node_up(state, store, &target.machine)?;
    let read = async {
        let read_at_ms = bosun_common::time::unix_ms(SystemTime::now());
        let git = read_git_state(state, store, target).await?;
        Ok::<_, ApiError>(GitRead { git, read_at_ms })
    };
    let read = state
        .loops
        .git_states
        .read(
            target.copy(store.team_id()),
            Instant::now(),
            freshness,
            read,
        )
        .await?;
    Ok(read)
}

async fn read_git_state(
    state: &AppState,
    store: &TeamStore,
    target: &Target,
) -> Result<GitState, ApiError> {
    let reply = executor_call(state, store, target, "git_state", json!({})).await?;
    let git: Option<GitState> =
        serde_json::from_value(reply).context("failed to read the node's git state")?;
    git.ok_or_else(|| ApiError::NoWorkingCopy {
        id: target.session.id.clone(),
    })
}

/// A branch of a repository on GitHub, and a client with the token to read
/// it.
struct GithubTarget {
    github: GitHubClient,
    owner: String,
    name: String,
    branch: String,
}

impl GithubTarget {
    fn repo_path(&self) -> String {
        format!("/repos/{}/{}", self.owner, self.name)
    }
}

/// Whether reading the token counts as a use of the secret. A use is
/// counted when the reader acts, not each time the view reads the pull
/// request.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TokenUse {
    Read,
    Counted,
}

/// The branch's GitHub repository with the `GITHUB_TOKEN` secret, or why
/// there is none.
async fn github_target(
    state: &AppState,
    store: &TeamStore,
    git: &GitState,
    token_use: TokenUse,
) -> Result<Result<GithubTarget, PrUnavailable>, ApiError> {
    let Some(branch) = git.branch.clone() else {
        return Ok(Err(PrUnavailable::NoBranch));
    };
    let Some(origin) = git.origin.as_deref() else {
        return Ok(Err(PrUnavailable::NoOrigin));
    };
    let Some((owner, name)) = github_repo(origin) else {
        return Ok(Err(PrUnavailable::NotGithub));
    };
    let token = match token_use {
        TokenUse::Read => store.secret_value(GITHUB_TOKEN_SECRET).await?,
        TokenUse::Counted => {
            let now_secs = bosun_common::time::unix_secs(SystemTime::now());
            let names = [GITHUB_TOKEN_SECRET.to_string()];
            match store.use_secrets(&names, now_secs).await {
                Ok(mut env) => env.0.remove(GITHUB_TOKEN_SECRET),
                Err(StoreError::SecretNotFound { .. }) => None,
                Err(error) => return Err(error.into()),
            }
        }
    };
    let Some(token) = token else {
        return Ok(Err(PrUnavailable::NoToken));
    };
    Ok(Ok(GithubTarget {
        github: state.github.with_token(token),
        owner,
        name,
        branch,
    }))
}

/// The owner and name of a GitHub repository from its `origin` URL:
/// `git@github.com:o/r.git`, `ssh://git@github.com/o/r` and
/// `https://github.com/o/r.git` all give `(o, r)`. A name with a character
/// GitHub does not allow gives none, so each goes into an API path as it is.
fn github_repo(origin: &str) -> Option<(String, String)> {
    let origin = origin.trim().trim_end_matches('/');
    let origin = origin.strip_suffix(".git").unwrap_or(origin);
    let (host, path) = match origin.split_once("://") {
        Some((_, rest)) => {
            let rest = rest.split_once('@').map_or(rest, |(_, host)| host);
            let (host, path) = rest.split_once('/')?;
            (host.split(':').next().unwrap_or(host), path)
        }
        None => {
            let (before, path) = origin.split_once(':')?;
            (
                before.split_once('@').map_or(before, |(_, host)| host),
                path,
            )
        }
    };
    if !host.eq_ignore_ascii_case("github.com") {
        return None;
    }
    let (owner, name) = path.trim_start_matches('/').split_once('/')?;
    let allowed = |part: &str| {
        !part.is_empty()
            && !part.starts_with('.')
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    (allowed(owner) && allowed(name)).then(|| (owner.to_string(), name.to_string()))
}

/// The branch's newest pull request, with its head's checks and its reviews
/// for one that is open.
async fn read_pull_request(target: &GithubTarget) -> anyhow::Result<Option<PullRequest>> {
    let repo = target.repo_path();
    let head = format!("{}:{}", target.owner, target.branch);
    let list = target
        .github
        .api_json(
            &format!("{repo}/pulls"),
            &[("head", &head), ("state", "all"), ("per_page", "1")],
        )
        .await?;
    let Some((mut pr, sha)) = list
        .as_array()
        .and_then(|list| list.first())
        .and_then(parse_pull)
    else {
        return Ok(None);
    };
    if matches!(pr.state, PrState::Open | PrState::Draft) {
        let runs = target
            .github
            .api_json(
                &format!("{repo}/commits/{sha}/check-runs"),
                &[("per_page", "100")],
            )
            .await?;
        pr.checks = runs["check_runs"]
            .as_array()
            .map(|runs| runs.iter().filter_map(parse_check).collect())
            .unwrap_or_default();
        pr.checks_state = checks_state(&pr.checks);
        let reviews = target
            .github
            .api_json(
                &format!("{repo}/pulls/{}/reviews", pr.number),
                &[("per_page", "100")],
            )
            .await?;
        pr.review = summarise_reviews(reviews.as_array().map(Vec::as_slice).unwrap_or(&[]));
    }
    Ok(Some(pr))
}

/// One pull request from GitHub, and its head commit.
fn parse_pull(value: &Value) -> Option<(PullRequest, String)> {
    let state = match (value["state"].as_str()?, value["draft"].as_bool()) {
        _ if value["merged_at"].is_string() => PrState::Merged,
        ("closed", _) => PrState::Closed,
        (_, Some(true)) => PrState::Draft,
        _ => PrState::Open,
    };
    Some((
        PullRequest {
            number: value["number"].as_u64()?,
            title: value["title"].as_str().unwrap_or_default().to_string(),
            url: value["html_url"].as_str().unwrap_or_default().to_string(),
            state,
            checks: Vec::new(),
            checks_state: None,
            review: None,
        },
        value["head"]["sha"]
            .as_str()
            .filter(|sha| !sha.is_empty() && sha.chars().all(|c| c.is_ascii_hexdigit()))?
            .to_string(),
    ))
}

/// A run that is not completed is running; a completed run failed when its
/// conclusion says so, and passed otherwise, skipped and neutral included.
fn parse_check(run: &Value) -> Option<Check> {
    let state = if run["status"].as_str() != Some("completed") {
        CheckState::Running
    } else if matches!(
        run["conclusion"].as_str(),
        Some("failure" | "timed_out" | "cancelled" | "action_required" | "startup_failure")
    ) {
        CheckState::Failed
    } else {
        CheckState::Passed
    };
    Some(Check {
        name: run["name"].as_str()?.to_string(),
        state,
    })
}

/// A failed check wins over one still running, so a known failure shows at
/// once.
fn checks_state(checks: &[Check]) -> Option<CheckState> {
    let has = |state| checks.iter().any(|check| check.state == state);
    if checks.is_empty() {
        None
    } else if has(CheckState::Failed) {
        Some(CheckState::Failed)
    } else if has(CheckState::Running) {
        Some(CheckState::Running)
    } else {
        Some(CheckState::Passed)
    }
}

/// Each reviewer's latest approval or request for changes counts; a request
/// for changes from anyone wins.
fn summarise_reviews(reviews: &[Value]) -> Option<ReviewState> {
    let mut latest: BTreeMap<&str, &str> = BTreeMap::new();
    for review in reviews {
        let (Some(user), Some(state)) =
            (review["user"]["login"].as_str(), review["state"].as_str())
        else {
            continue;
        };
        match state {
            "APPROVED" | "CHANGES_REQUESTED" => {
                latest.insert(user, state);
            }
            "DISMISSED" => {
                latest.remove(user);
            }
            _ => {}
        }
    }
    if latest.values().any(|state| *state == "CHANGES_REQUESTED") {
        Some(ReviewState::ChangesRequested)
    } else if latest.values().any(|state| *state == "APPROVED") {
        Some(ReviewState::Approved)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::Mutex;

    use axum::Router;
    use axum::http::HeaderMap;
    use axum::routing::get;
    use bosun_common::crew::FileOp;
    use bosun_common::git_state::ChangedFile;
    use bosun_common::git_state::CommitInfo;
    use bosun_common::secrets::SecretEnv;
    use bosun_common::tool::ToolMsg;
    use bosun_common::tool::ToolOp;
    use bosun_common::tool::read_tool_frame;
    use bosun_common::tool::write_tool_frame;
    use bosun_common::tunnel::Tunnel;
    use bosun_store::team_store::TeamStore;
    use bosun_store::testing::TEST_USER;
    use tokio::net::TcpListener;

    use super::*;
    use crate::api::tests::child_session;
    use crate::api::tests::client;
    use crate::api::tests::error_code;
    use crate::api::tests::newest_text;
    use crate::api::tests::serve;
    use crate::api::tests::session;
    use crate::api::tests::signed_get;
    use crate::api::tests::state_with_github;
    use crate::api::tests::test_state;
    use crate::api::tests::test_team;

    const TOKEN: &str = "ghp_test_token_value";

    /// Writes the workspace that `session(id)` works in: its directory on
    /// node n1, as a session started in a folder has.
    async fn seed_workspace(store: &TeamStore, id: &str) {
        let session = session(id);
        store
            .create_workspace(&bosun_store::workspaces::Workspace {
                id: format!("w-{id}"),
                conversation_id: session.owner_id.clone(),
                machine: session.node.clone(),
                path: session.dir.clone(),
                note: String::new(),
                made_dir: false,
                created_by: id.to_string(),
                created_at_secs: 0,
            })
            .await
            .unwrap();
    }

    /// One operation the fake node received.
    #[derive(Debug, Clone)]
    struct Received {
        tool: String,
        args: Value,
        env: SecretEnv,
    }

    fn git_state_reply(origin: &str) -> GitState {
        let commit = |sha: &str, pushed| CommitInfo {
            sha: sha.into(),
            subject: format!("commit {sha}"),
            author: "Ann".into(),
            time_secs: 1,
            pushed,
        };
        GitState {
            root: "/work".into(),
            common_dir: "/work/.git".into(),
            origin: Some(origin.into()),
            main_ref: Some("origin/main".into()),
            main: Vec::new(),
            branch: Some("fix/heartbeat".into()),
            branch_on_origin: true,
            head: Some("c2".into()),
            fork: Some("c0".into()),
            ahead: 2,
            behind: 0,
            commits: vec![commit("c2", false), commit("c1", true)],
            files: vec![ChangedFile {
                path: "node/health.rs".into(),
                op: FileOp::Edited,
                added: 88,
                removed: 31,
                uncommitted: false,
            }],
            dirty: Vec::new(),
            remote_branches: Vec::new(),
        }
    }

    /// Registers a node `n1` on `state` that answers `git_state` with `git`,
    /// `git_diff` with a two-line diff, and `git_push` with output that
    /// prints the token, and records what it receives.
    fn fake_node(state: &AppState, git: Option<GitState>) -> Arc<Mutex<Vec<Received>>> {
        fake_node_on_tunnel(state, git).0
    }

    /// `fake_node`, with the control plane's end of its tunnel.
    fn fake_node_on_tunnel(
        state: &AppState,
        git: Option<GitState>,
    ) -> (Arc<Mutex<Vec<Received>>>, Tunnel) {
        let received: Arc<Mutex<Vec<Received>>> = Arc::default();
        let (cp_side, node_side) = tokio::io::duplex(1 << 20);
        let (cp_tunnel, _) = Tunnel::new(cp_side);
        let (node_tunnel, mut opens) = Tunnel::new(node_side);
        state
            .tunnels
            .register(&test_team(), "n1", cp_tunnel.clone());
        let seen = received.clone();
        tokio::spawn(async move {
            while let Some(event) = opens.recv().await {
                let tunnel = node_tunnel.clone();
                let (seen, git) = (seen.clone(), git.clone());
                tokio::spawn(async move {
                    let Some(mut conn) = tunnel.attach(event.conn_id, event.rx) else {
                        return;
                    };
                    let Ok(Some(ToolOp::Call {
                        tool, args, env, ..
                    })) = read_tool_frame::<_, ToolOp>(&mut conn).await
                    else {
                        return;
                    };
                    seen.lock().unwrap().push(Received {
                        tool: tool.clone(),
                        args: args.clone(),
                        env,
                    });
                    let reply = match tool.as_str() {
                        "git_state" => ToolMsg::Result {
                            content: serde_json::to_value(&git).unwrap(),
                        },
                        "git_diff" => ToolMsg::Result {
                            content: json!({
                                "path": args["path"],
                                "lines": [
                                    { "kind": "hunk", "old_line": null, "new_line": null, "text": "@@ -1 +1,2 @@" },
                                    { "kind": "added", "old_line": null, "new_line": 2, "text": "two" },
                                ],
                                "truncated": false,
                                "binary": false,
                            }),
                        },
                        "git_push" => ToolMsg::Result {
                            content: json!({
                                "output": format!("pushed with {TOKEN}\n"),
                                "exit_code": 0,
                            }),
                        },
                        other => ToolMsg::Error {
                            message: format!("unknown tool {other}"),
                        },
                    };
                    let _ = write_tool_frame(&mut conn, &reply).await;
                });
            }
        });
        (received, cp_tunnel)
    }

    /// A GitHub stub: a repository `o/r` whose branch `fix/heartbeat` has
    /// open pull request 60 with two checks and one approval. It records each
    /// request's method, authorization and body.
    /// One request the GitHub stub received.
    struct GithubRequest {
        method: String,
        authorization: String,
        body: Value,
    }

    async fn github_stub(requests: Arc<Mutex<Vec<GithubRequest>>>) -> SocketAddr {
        let pull = json!({
            "number": 60, "title": "Back off", "html_url": "https://github.com/o/r/pull/60",
            "state": "open", "draft": false, "merged_at": null, "head": { "sha": "abc" }
        });
        let record = move |method: &str, headers: &HeaderMap, body: Value| {
            let authorization = headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_string();
            requests.lock().unwrap().push(GithubRequest {
                method: method.into(),
                authorization,
                body,
            });
        };
        let (r1, r2, r3, r4, r5) = (
            record.clone(),
            record.clone(),
            record.clone(),
            record.clone(),
            record,
        );
        let (p1, p2) = (pull.clone(), pull);
        let app = Router::new()
            .route(
                "/repos/o/r",
                get(move |headers: HeaderMap| async move {
                    r1("GET", &headers, Value::Null);
                    Json(json!({ "default_branch": "main" }))
                }),
            )
            .route(
                "/repos/o/r/pulls",
                get(move |headers: HeaderMap| async move {
                    r2("GET", &headers, Value::Null);
                    Json(json!([p1]))
                })
                .post(
                    move |headers: HeaderMap, Json(body): Json<Value>| async move {
                        r3("POST", &headers, body);
                        (StatusCode::CREATED, Json(p2))
                    },
                ),
            )
            .route(
                "/repos/o/r/commits/abc/check-runs",
                get(move |headers: HeaderMap| async move {
                    r4("GET", &headers, Value::Null);
                    Json(json!({ "check_runs": [
                        { "name": "tests", "status": "in_progress", "conclusion": null },
                        { "name": "build", "status": "completed", "conclusion": "success" },
                    ] }))
                }),
            )
            .route(
                "/repos/o/r/pulls/60/reviews",
                get(move |headers: HeaderMap| async move {
                    r5("GET", &headers, Value::Null);
                    Json(json!([{ "user": { "login": "ann" }, "state": "APPROVED" }]))
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        addr
    }

    async fn with_token(store: &TeamStore) {
        store
            .set_secret(GITHUB_TOKEN_SECRET, TOKEN, 1)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn changes_list_the_commits_and_files_the_node_reads() {
        let state = test_state().await;
        let received = fake_node(&state, Some(git_state_reply("git@github.com:o/r.git")));
        state
            .store
            .create_session(&session("s1"), TEST_USER)
            .await
            .unwrap();
        seed_workspace(&state.store, "s1").await;
        let addr = serve(state.clone()).await;

        let body: Value = signed_get(format!(
            "http://{addr}/api/v1/teams/team-a/sessions/s1/changes"
        ))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

        assert_eq!(body["branch"], "fix/heartbeat");
        assert_eq!((&body["added"], &body["removed"]), (&json!(88), &json!(31)));
        assert_eq!(body["files"][0]["path"], "node/health.rs");
        assert_eq!(body["commits"].as_array().unwrap().len(), 2);
        assert_eq!(
            (&body["not_pushed"], &body["can_push"]),
            (&json!(1), &json!(true))
        );
        assert_eq!(received.lock().unwrap()[0].tool, "git_state");
    }

    fn git_state_reads(received: &Mutex<Vec<Received>>) -> usize {
        received
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call.tool == "git_state")
            .count()
    }

    #[tokio::test]
    async fn repeated_requests_for_the_changes_run_git_once() {
        let state = test_state().await;
        let received = fake_node(&state, Some(git_state_reply("git@github.com:o/r.git")));
        state
            .store
            .create_session(&session("s1"), TEST_USER)
            .await
            .unwrap();
        seed_workspace(&state.store, "s1").await;
        let addr = serve(state.clone()).await;
        let url = format!("http://{addr}/api/v1/teams/team-a/sessions/s1/changes");

        let reads = futures_util::future::join_all((0..3).map(|_| async {
            signed_get(&url)
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        }))
        .await;
        let again: Value = signed_get(&url).await.unwrap().json().await.unwrap();

        assert!(reads.iter().all(|body| body["branch"] == "fix/heartbeat"));
        assert!(again["read_at_ms"].as_u64().unwrap() > 0);
        assert!(
            reads
                .iter()
                .all(|body| body["read_at_ms"] == again["read_at_ms"])
        );
        assert_eq!(git_state_reads(&received), 1);
    }

    #[tokio::test]
    async fn a_refresh_and_a_push_read_the_working_copy_again() {
        let state = test_state().await;
        let received = fake_node(&state, Some(git_state_reply("git@github.com:o/r.git")));
        state
            .store
            .create_session(&session("s1"), TEST_USER)
            .await
            .unwrap();
        seed_workspace(&state.store, "s1").await;
        let addr = serve(state.clone()).await;
        let url = format!("http://{addr}/api/v1/teams/team-a/sessions/s1/changes");
        let client = client();

        client.get(&url).send().await.unwrap();
        client
            .get(format!("{url}?refresh=true"))
            .send()
            .await
            .unwrap();
        assert_eq!(git_state_reads(&received), 2);

        let pushed = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/s1/push"
            ))
            .send()
            .await
            .unwrap();
        assert!(pushed.status().is_success());
        let reads_after_push = git_state_reads(&received);
        client.get(&url).send().await.unwrap();
        assert_eq!(git_state_reads(&received), reads_after_push + 1);
        client.get(&url).send().await.unwrap();
        assert_eq!(git_state_reads(&received), reads_after_push + 1);
    }

    #[tokio::test]
    async fn the_pull_request_reads_the_working_copy_through_the_cache() {
        let state = test_state().await;
        let received = fake_node(&state, Some(git_state_reply("git@github.com:o/r.git")));
        state
            .store
            .create_session(&session("s1"), TEST_USER)
            .await
            .unwrap();
        seed_workspace(&state.store, "s1").await;
        let addr = serve(state.clone()).await;
        let client = client();

        client
            .get(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/s1/changes"
            ))
            .send()
            .await
            .unwrap();
        let read: Value = client
            .get(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/s1/pull-request"
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(read["unavailable"], "no_token");
        assert_eq!(git_state_reads(&received), 1);
    }

    #[tokio::test]
    async fn a_cached_read_does_not_hide_a_node_that_is_down() {
        let state = test_state().await;
        let (_, tunnel) =
            fake_node_on_tunnel(&state, Some(git_state_reply("git@github.com:o/r.git")));
        state
            .store
            .create_session(&session("s1"), TEST_USER)
            .await
            .unwrap();
        seed_workspace(&state.store, "s1").await;
        let addr = serve(state.clone()).await;
        let url = format!("http://{addr}/api/v1/teams/team-a/sessions/s1/changes");
        assert!(signed_get(&url).await.unwrap().status().is_success());

        state
            .tunnels
            .unregister_if_current(&test_team(), "n1", &tunnel);
        let response = signed_get(&url).await.unwrap();
        assert_eq!(error_code(response).await, "node_not_up");
    }

    #[tokio::test]
    async fn changes_answer_clearly_without_a_node_or_a_working_copy() {
        let state = test_state().await;
        state
            .store
            .create_session(&session("s1"), TEST_USER)
            .await
            .unwrap();
        seed_workspace(&state.store, "s1").await;
        let no_node = serve(state.clone()).await;
        let response = signed_get(format!(
            "http://{no_node}/api/v1/teams/team-a/sessions/s1/changes"
        ))
        .await
        .unwrap();
        assert_eq!(error_code(response).await, "node_not_up");

        let state = test_state().await;
        fake_node(&state, None);
        state
            .store
            .create_session(&session("s1"), TEST_USER)
            .await
            .unwrap();
        seed_workspace(&state.store, "s1").await;
        let addr = serve(state.clone()).await;
        let response = signed_get(format!(
            "http://{addr}/api/v1/teams/team-a/sessions/s1/changes"
        ))
        .await
        .unwrap();
        assert_eq!(error_code(response).await, "no_working_copy");
    }

    #[tokio::test]
    async fn a_diff_is_read_for_a_path_inside_the_working_copy_only() {
        let state = test_state().await;
        let received = fake_node(&state, None);
        state
            .store
            .create_session(&session("s1"), TEST_USER)
            .await
            .unwrap();
        seed_workspace(&state.store, "s1").await;
        let addr = serve(state.clone()).await;
        let diff = |path: &str| {
            client()
                .get(format!(
                    "http://{addr}/api/v1/teams/team-a/sessions/s1/changes/diff"
                ))
                .query(&[("path", path)])
                .send()
        };

        let outside = diff("../secret.txt").await.unwrap();
        assert_eq!(outside.status(), StatusCode::BAD_REQUEST);
        assert_eq!(error_code(outside).await, "path_invalid");
        assert!(received.lock().unwrap().is_empty(), "no node call is made");

        let body: Value = diff("src/a.rs").await.unwrap().json().await.unwrap();
        assert_eq!(body["lines"][1]["text"], "two");
        assert_eq!(
            received.lock().unwrap()[0].args,
            json!({ "path": "src/a.rs", "dir": "/tmp/x" })
        );
    }

    #[tokio::test]
    async fn push_without_the_github_token_secret_fails_with_a_code_that_names_it() {
        let state = test_state().await;
        let received = fake_node(&state, Some(git_state_reply("https://github.com/o/r.git")));
        state
            .store
            .create_session(&session("s1"), TEST_USER)
            .await
            .unwrap();
        seed_workspace(&state.store, "s1").await;
        let addr = serve(state.clone()).await;

        let response = client()
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/s1/push"
            ))
            .send()
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(error_code(response).await, "github_token_missing");
        let tools: Vec<String> = received
            .lock()
            .unwrap()
            .iter()
            .map(|call| call.tool.clone())
            .collect();
        assert_eq!(tools, ["git_state"], "nothing is pushed");
    }

    async fn push(origin: &str, token: bool) -> (Value, Received) {
        let state = test_state().await;
        let received = fake_node(&state, Some(git_state_reply(origin)));
        state
            .store
            .create_session(&session("s1"), TEST_USER)
            .await
            .unwrap();
        seed_workspace(&state.store, "s1").await;
        if token {
            with_token(&state.store).await;
        }
        let addr = serve(state.clone()).await;

        let body: Value = client()
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/s1/push"
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let call = received.lock().unwrap().last().unwrap().clone();
        (body, call)
    }

    #[tokio::test]
    async fn push_to_github_over_https_sends_the_secret_and_hides_it_in_the_output() {
        let (body, call) = push("https://github.com/o/r.git", true).await;

        assert_eq!(body["output"], "pushed with [secret GITHUB_TOKEN]\n");
        assert_eq!(call.tool, "git_push");
        assert_eq!(call.args["secrets"], json!(["GITHUB_TOKEN"]));
        assert_eq!(
            call.env.0.get("GITHUB_TOKEN").map(String::as_str),
            Some(TOKEN)
        );
    }

    #[tokio::test]
    async fn push_over_ssh_needs_no_secret_and_sends_none() {
        let (body, call) = push("git@github.com:o/r.git", false).await;

        assert!(body["output"].is_string(), "{body}");
        assert_eq!(call.tool, "git_push");
        assert_eq!(call.args["secrets"], json!([]));
        assert!(call.env.is_empty());
    }

    #[tokio::test]
    async fn the_branchs_pull_request_is_read_with_its_checks_and_review() {
        let requests = Arc::default();
        let stub = github_stub(Arc::clone(&requests)).await;
        let github = GitHubClient::new(&format!("http://{stub}"), "http://127.0.0.1:1", None);
        let state = state_with_github(github).await;
        fake_node(&state, Some(git_state_reply("https://github.com/o/r.git")));
        state
            .store
            .create_session(&session("s1"), TEST_USER)
            .await
            .unwrap();
        seed_workspace(&state.store, "s1").await;
        with_token(&state.store).await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;

        let body: BranchPullRequest = signed_get(format!(
            "http://{addr}/api/v1/teams/team-a/sessions/s1/pull-request"
        ))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

        let pr = body.pull_request.unwrap();
        assert_eq!((pr.number, pr.state), (60, PrState::Open));
        assert_eq!(
            pr.checks,
            [
                Check {
                    name: "tests".into(),
                    state: CheckState::Running
                },
                Check {
                    name: "build".into(),
                    state: CheckState::Passed
                },
            ]
        );
        assert_eq!(pr.checks_state, Some(CheckState::Running));
        assert_eq!(pr.review, Some(ReviewState::Approved));
        assert!(!body.can_open, "an open pull request leaves none to open");
        assert_eq!(
            store.list_secrets().await.unwrap()[0].uses,
            0,
            "reading the pull request counts no use of the secret"
        );
        let requests = requests.lock().unwrap();
        assert!(
            requests
                .iter()
                .all(|request| request.authorization == format!("Bearer {TOKEN}")),
            "every request carries the secret as the token"
        );
    }

    #[tokio::test]
    async fn the_pull_request_says_why_it_cannot_be_read() {
        let read = |origin: Option<&'static str>, token: bool| async move {
            let state = test_state().await;
            let mut git = git_state_reply("");
            git.origin = origin.map(str::to_string);
            fake_node(&state, Some(git));
            state
                .store
                .create_session(&session("s1"), TEST_USER)
                .await
                .unwrap();
            seed_workspace(&state.store, "s1").await;
            if token {
                with_token(&state.store).await;
            }
            let addr = serve(state.clone()).await;
            let body: BranchPullRequest = signed_get(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/s1/pull-request"
            ))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
            body.unavailable
        };
        assert_eq!(
            read(Some("git@github.com:o/r.git"), false).await,
            Some(PrUnavailable::NoToken)
        );
        assert_eq!(
            read(Some("git@gitlab.com:o/r.git"), true).await,
            Some(PrUnavailable::NotGithub)
        );
        assert_eq!(read(None, true).await, Some(PrUnavailable::NoOrigin));
    }

    #[tokio::test]
    async fn open_pull_request_asks_github_for_the_branch_into_the_default_branch() {
        let requests = Arc::default();
        let stub = github_stub(Arc::clone(&requests)).await;
        let github = GitHubClient::new(&format!("http://{stub}"), "http://127.0.0.1:1", None);
        let state = state_with_github(github).await;
        fake_node(&state, Some(git_state_reply("git@github.com:o/r.git")));
        state
            .store
            .create_session(&session("s1"), TEST_USER)
            .await
            .unwrap();
        seed_workspace(&state.store, "s1").await;
        let addr = serve(state.clone()).await;
        let open = |title: &str| {
            client()
                .post(format!(
                    "http://{addr}/api/v1/teams/team-a/sessions/s1/pull-request"
                ))
                .json(&json!({ "title": title, "body": "Retries the heartbeat." }))
                .send()
        };

        let no_token = open("Back off").await.unwrap();
        assert_eq!(error_code(no_token).await, "github_token_missing");
        with_token(&state.store).await;
        let empty = open("  ").await.unwrap();
        assert_eq!(error_code(empty).await, "title_empty");

        let opened: PullRequest = open("Back off").await.unwrap().json().await.unwrap();

        assert_eq!(opened.number, 60);
        let requests = requests.lock().unwrap();
        let posted = requests
            .iter()
            .find(|request| request.method == "POST")
            .unwrap();
        assert_eq!(
            posted.body,
            json!({
                "title": "Back off",
                "body": "Retries the heartbeat.",
                "head": "fix/heartbeat",
                "base": "main",
            })
        );
    }

    #[tokio::test]
    async fn a_message_about_an_edit_reaches_the_root_naming_the_file() {
        let state = test_state().await;
        let store = state.store.clone();
        store
            .create_session(&session("root"), TEST_USER)
            .await
            .unwrap();
        store
            .create_session(&child_session("kid", "root"), TEST_USER)
            .await
            .unwrap();
        seed_workspace(&store, "root").await;
        let addr = serve(state.clone()).await;
        let send = |path: &str, content: &str| {
            client()
                .post(format!(
                    "http://{addr}/api/v1/teams/team-a/sessions/kid/changes/messages"
                ))
                .json(&json!({ "path": path, "content": content }))
                .send()
        };

        let sent = send("node/health.rs", "Does misses reset?").await.unwrap();
        assert_eq!(sent.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            newest_text(&store, "root").await,
            edit_message("/tmp/x/node/health.rs on n1", "Does misses reset?")
        );
        assert_eq!(
            error_code(send("a.rs", " ").await.unwrap()).await,
            "message_empty"
        );
        assert_eq!(
            error_code(send("/etc/hosts", "x").await.unwrap()).await,
            "path_invalid"
        );
    }

    #[test]
    fn github_origins_name_the_owner_and_repository() {
        let expected = Some(("o".to_string(), "r".to_string()));
        for origin in [
            "git@github.com:o/r.git",
            "ssh://git@github.com/o/r",
            "https://github.com/o/r.git",
            "https://token@github.com/o/r/",
        ] {
            assert_eq!(github_repo(origin), expected, "{origin}");
        }
        for origin in [
            "git@gitlab.com:o/r.git",
            "/srv/repo",
            "https://github.com/o",
        ] {
            assert_eq!(github_repo(origin), None, "{origin}");
        }
    }

    #[test]
    fn only_a_github_origin_over_https_gets_the_token() {
        assert!(is_github_https("https://github.com/o/r.git"));
        assert!(is_github_https("HTTPS://github.com/o/r"));
        assert!(!is_github_https("git@github.com:o/r.git"));
        assert!(!is_github_https("ssh://git@github.com/o/r"));
        assert!(!is_github_https("https://gitlab.com/o/r"));
    }

    #[test]
    fn checks_fail_before_they_run_and_pass_only_when_all_pass() {
        let run = |status: &str, conclusion: Value| {
            parse_check(&json!({ "name": "c", "status": status, "conclusion": conclusion }))
                .unwrap()
        };
        assert_eq!(checks_state(&[]), None);
        assert_eq!(
            checks_state(&[
                run("completed", json!("success")),
                run("in_progress", Value::Null)
            ]),
            Some(CheckState::Running)
        );
        assert_eq!(
            checks_state(&[
                run("completed", json!("failure")),
                run("queued", Value::Null)
            ]),
            Some(CheckState::Failed)
        );
        assert_eq!(
            checks_state(&[
                run("completed", json!("success")),
                run("completed", json!("skipped"))
            ]),
            Some(CheckState::Passed)
        );
    }

    #[test]
    fn reviews_count_each_reviewers_latest_verdict() {
        let review = |user: &str, state: &str| json!({ "user": { "login": user }, "state": state });
        assert_eq!(summarise_reviews(&[review("a", "COMMENTED")]), None);
        assert_eq!(
            summarise_reviews(&[review("a", "CHANGES_REQUESTED"), review("a", "APPROVED")]),
            Some(ReviewState::Approved)
        );
        assert_eq!(
            summarise_reviews(&[review("a", "APPROVED"), review("b", "CHANGES_REQUESTED")]),
            Some(ReviewState::ChangesRequested)
        );
        assert_eq!(
            summarise_reviews(&[review("b", "CHANGES_REQUESTED"), review("b", "DISMISSED")]),
            None
        );
    }

    #[test]
    fn a_pull_request_reads_draft_closed_and_merged() {
        let pull = |state: &str, draft: bool, merged_at: Value| {
            json!({
                "number": 60, "title": "Back off", "html_url": "https://github.com/o/r/pull/60",
                "state": state, "draft": draft, "merged_at": merged_at, "head": { "sha": "abc" }
            })
        };
        let state = |value: Value| parse_pull(&value).unwrap().0.state;
        assert_eq!(state(pull("open", true, Value::Null)), PrState::Draft);
        assert_eq!(state(pull("open", false, Value::Null)), PrState::Open);
        assert_eq!(state(pull("closed", false, Value::Null)), PrState::Closed);
        assert_eq!(
            state(pull("closed", false, json!("2026-10-08T15:30:00Z"))),
            PrState::Merged
        );
        assert_eq!(
            parse_pull(&pull("open", false, Value::Null)).unwrap().1,
            "abc"
        );
    }
}
