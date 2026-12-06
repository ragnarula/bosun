use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::convert::Infallible;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::OriginalUri;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::extract::rejection::PathRejection;
use axum::extract::rejection::QueryRejection;
use axum::handler::Handler;
use axum::http::HeaderMap;
use axum::http::HeaderValue;
use axum::http::Method;
use axum::http::Request;
use axum::http::StatusCode;
use axum::http::header;
use axum::middleware::Next;
use axum::middleware::from_fn;
use axum::middleware::from_fn_with_state;
use axum::response::IntoResponse;
use axum::response::Redirect;
use axum::response::Response;
use axum::response::sse::Event as SseEvent;
use axum::response::sse::KeepAlive;
use axum::response::sse::Sse;
use axum::routing::MethodFilter;
use axum::routing::MethodRouter;
use axum::routing::any;
use axum::routing::get;
use axum::routing::on;
use axum::routing::post;
use bosun_agent::adapters::ConnectError;
use bosun_agent::adapters::SUPPORTED_PROVIDERS;
use bosun_agent::adapters::SlotState;
use bosun_agent::adapters::TeamSlot;
use bosun_agent::agent_loop::CRASH_FAILURE_TEXT;
use bosun_agent::agent_loop::LoopEvent;
use bosun_agent::agent_loop::RESTART_REPORT_TEXT;
use bosun_agent::agent_loop::author_child_event;
use bosun_agent::model_url::ModelUrlRefused;
use bosun_agent::model_url::check_form;
use bosun_agent::model_url::check_resolves_public;
use bosun_common::ask::InvalidAnswers;
use bosun_common::ask::ReaderAnswer;
use bosun_common::ask::answer_texts;
use bosun_common::ask::delivered_text;
use bosun_common::config::PersonaConfig;
use bosun_common::config::names_env_var;
use bosun_common::crew::RootQuestion;
use bosun_common::crew::SessionWithStatus;
use bosun_common::crew::SinceYouLeft;
use bosun_common::crew::TreeCard;
use bosun_common::crew::USER_REJECTED_TEXT;
use bosun_common::crew::session_matches;
use bosun_common::crew::sessions_with_status;
use bosun_common::crew::since_you_left;
use bosun_common::crew::tree_cards;
use bosun_common::decision::Decision;
use bosun_common::decision::DecisionState;
use bosun_common::decision::TreeDecisions;
use bosun_common::decision::decision_chat_tools;
use bosun_common::decision::tree_decisions;
use bosun_common::error::ErrorExt;
use bosun_common::mcp::McpAuth;
use bosun_common::mcp::McpServer;
use bosun_common::mcp::McpServerSecret;
use bosun_common::seal::MasterKey;
use bosun_common::secrets::MAX_SECRET_NAME_BYTES;
use bosun_common::secrets::MAX_SECRET_VALUE_BYTES;
use bosun_common::secrets::MIN_SECRET_VALUE_CHARS;
use bosun_common::secrets::SecretInfo;
use bosun_common::secrets::secret_name_is_valid;
use bosun_common::secrets::secret_value_is_valid;
use bosun_common::session::Block;
use bosun_common::session::ChildEventKind;
use bosun_common::session::EventFrame;
use bosun_common::session::HistoryMarker;
use bosun_common::session::InterruptCause;
use bosun_common::session::LiveDelta;
use bosun_common::session::Permission;
use bosun_common::session::Role;
use bosun_common::session::Session;
use bosun_common::session::SessionEventsFrame;
use bosun_common::session::SessionOverview;
use bosun_common::session::SessionState;
use bosun_common::session::SessionView;
use bosun_common::skills::SkillRepo;
use bosun_common::tunnel::Tunnel;
use bosun_common::types::CommandResult;
use bosun_common::types::CreateSessionRequest;
use bosun_common::types::DirListing;
use bosun_common::types::EnrolRequest;
use bosun_common::types::EnrolResponse;
use bosun_common::types::ErrorBody;
use bosun_common::types::ErrorDetail;
use bosun_common::types::NodeCommand;
use bosun_common::types::NodeUpdateRequest;
use bosun_common::types::PollRequest;
use bosun_common::types::PollResponse;
use bosun_common::types::SessionSource;
use bosun_store::nodes::ENROLMENT_TOKEN_SECS;
use bosun_store::nodes::EnrolledNode;
use bosun_store::nodes::Enrolment;
use bosun_store::store::DecisionChatOpen;
use bosun_store::store::DecisionStateChange;
use bosun_store::store::EventScope;
use bosun_store::store::ModelCall;
use bosun_store::store::RouteAnswer;
use bosun_store::store::ScopedEvent;
use bosun_store::store::StoreError;
use bosun_store::team_models::ConnectionFields;
use bosun_store::team_models::ConnectionInfo;
use bosun_store::team_models::TeamModel;
use bosun_store::team_store::Directory;
use bosun_store::team_store::ProviderKeyInfo;
use bosun_store::team_store::TeamId;
use bosun_store::team_store::TeamStore;
use futures_util::Stream;
use futures_util::StreamExt;
use futures_util::stream;
use hyper::upgrade::OnUpgrade;
use hyper_util::rt::TokioIo;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use thiserror::Error;
use tokio::sync::oneshot;
use tracing::info;
use tracing::instrument;
use tracing::warn;

use crate::commands::CommandQueue;
use crate::extract::Admin;
use crate::extract::ApiJson;
use crate::extract::ApiPath;
use crate::extract::ApiQuery;
use crate::extract::AuthenticatedNode;
use crate::extract::Caller;
use crate::extract::SignedIn;
use crate::identity::IdentityProviderSummary;
use crate::identity::IdentityProviders;
use crate::loops::AgentRegistry;
use crate::loops::live_output;
use crate::mcp_manager::McpManagers;
use crate::mcp_oauth::McpOAuthContext;
use crate::mcp_oauth::McpOAuthError;
use crate::mcp_oauth::OAuthCallbackQuery;
use crate::registry::NodeHealth;
use crate::registry::NodeRegistry;
use crate::registry::least_busy;
use crate::sign_in::SignIn;
use crate::skills_repos::GitHubClient;
use crate::skills_repos::SkillsFetchError;
use crate::skills_repos::fetch_and_index;
use crate::team_stores;
use crate::tools::set_executor_permission;
use crate::tunnel::TunnelRegistry;

const SPAWN_TIMEOUT_SECS: u64 = 300;
/// The longest node name, in bytes.
const MAX_NODE_NAME_BYTES: usize = 64;
/// How often the events stream polls the store for new durable events, so a
/// client that joined mid-turn still sees the terminal state quickly.
pub(crate) const EVENTS_POLL_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Debug, Error)]
pub enum ApiError {
    #[error("node {node} is not up")]
    NodeNotUp { node: String },

    #[error("no node is up to run the session")]
    NoNodeAvailable,

    #[error("a folder is on one node; name the node the folder is on")]
    FolderNeedsNode,

    #[error(
        "node {node} predates auto-update and cannot parse an Update command; upgrade it out of band"
    )]
    NodePredatesAutoUpdate { node: String },

    #[error("node {node} rejected the request: {detail}")]
    NodeRejected { node: String, detail: String },

    #[error("node {node} is unreachable")]
    NodeUnreachable { node: String },

    #[error("session {id} was not found")]
    SessionNotFound { id: String },

    #[error(
        "session {id} is a child session and is watch-only; only its owner accepts user actions"
    )]
    ChildIsWatchOnly { id: String },

    #[error("session {id} is a child session; fork a root session instead")]
    ChildNotForkable { id: String },

    #[error(
        "model {model} is not configured, so session {id} cannot be forked; configure the model and try again"
    )]
    ForkModelNotConfigured { id: String, model: String },

    #[error(
        "session {id} cannot be forked: a fork starts from a session waiting for input, and this one is {state}"
    )]
    NotForkable { id: String, state: String },

    #[error(
        "session {id} has no recorded repository to clone; a fork clones one, and this session works in a directory of its own"
    )]
    NoRepositoryToFork { id: String },

    #[error("no persona configured")]
    NoPersona,

    #[error("session {id} is running; interrupt it first")]
    SessionRunning { id: String },

    #[error("session {id} is still being created; try again when it is waiting for input")]
    SessionCreating { id: String },

    #[error(
        "session {id} has a pending question; answer it, or reject it, before clearing the context"
    )]
    QuestionPending { id: String },

    #[error("no question is on screen for session {id}")]
    NoQuestionOnScreen { id: String },

    #[error("the message is empty")]
    MessageEmpty,

    #[error("decision {id} was not found")]
    DecisionNotFound { id: i64 },

    #[error("decision {id} is {from} and cannot become {to}")]
    DecisionStateInvalid {
        id: i64,
        from: DecisionState,
        to: DecisionState,
    },

    #[error("decision {id} was changed, which ended its chat")]
    DecisionChanged { id: i64 },

    #[error(
        "model {model} is not configured, so decision {id} has no agent to chat with; configure the model and try again"
    )]
    ChatModelNotConfigured { id: i64, model: String },

    #[error("question {question} has no answer; answer every question")]
    AnswersIncomplete { question: usize },

    #[error("the answers do not fit the question: {0}")]
    AnswersInvalid(InvalidAnswers),

    #[error("persona {persona} is not configured")]
    PersonaNotFound { persona: String },

    #[error("persona {persona} references model {model} which is not configured")]
    PersonaModelNotFound { persona: String, model: String },

    #[error("skill repo {repo} already exists")]
    RepoAlreadyExists { repo: String },
    #[error("skill repo {repo} was not found")]
    RepoNotFound { repo: String },
    #[error("MCP server name is required")]
    McpServerNameRequired,
    #[error("MCP server {name} already exists")]
    McpServerAlreadyExists { name: String },
    #[error("MCP server {name} was not found")]
    McpServerNotFound { name: String },
    #[error("MCP server {name} is not configured or disabled")]
    McpServerUnavailable { name: String },
    #[error("MCP server {name} is not an OAuth server")]
    McpServerNotOAuth { name: String },
    #[error("OAuth authorization failed: {0}")]
    McpOAuth(#[from] McpOAuthError),
    #[error("MCP server URL is not a valid http or https URL")]
    McpServerUrlInvalid,
    #[error(
        "{field} starts with \"env:\": a team's credentials are used exactly as entered and never read from the control plane's environment, so enter the value itself"
    )]
    CredentialEnvNotAllowed { field: &'static str },
    #[error(
        "secret name {name} is not valid: it starts with A to Z and holds only A to Z, 0 to 9 and _, at most {MAX_SECRET_NAME_BYTES} long"
    )]
    SecretNameInvalid { name: String },
    #[error(
        "a secret value is at least {MIN_SECRET_VALUE_CHARS} characters and at most {MAX_SECRET_VALUE_BYTES} bytes long"
    )]
    SecretValueInvalid,
    #[error("secret {name} was not found")]
    SecretNotFound { name: String },
    #[error("the GITHUB_TOKEN secret is not stored; add it in Setup")]
    GithubTokenMissing,
    #[error("session {id} does not work in a git working copy")]
    NoWorkingCopy { id: String },
    #[error("path {path} is not a relative path inside the working copy")]
    PathInvalid { path: String },
    #[error("session {id} is not on a branch")]
    NoBranch { id: String },
    #[error("the working copy of session {id} has no origin")]
    NoOrigin { id: String },
    #[error("the origin of session {id} is not a GitHub repository")]
    NotOnGithub { id: String },
    #[error("the pull request title is empty")]
    TitleEmpty,
    #[error("git push failed: {output}")]
    PushFailed { output: String },
    #[error("GitHub failed the request: {detail}")]
    GithubFailed { detail: String },
    #[error(
        "skill package {address} belongs to repo {package_repo}, not the repo being replaced ({repo})"
    )]
    PackageRepoMismatch {
        repo: String,
        address: String,
        package_repo: String,
    },
    #[error("failed to fetch skill repo: {0}")]
    SkillRepoFetch(#[from] SkillsFetchError),
    #[error(transparent)]
    PushSubscriptionInvalid(#[from] crate::push::SubscriptionError),
    #[error("the request body is not valid: {0}")]
    InvalidJson(#[from] JsonRejection),
    #[error("the request path is not valid: {0}")]
    InvalidPath(#[from] PathRejection),
    #[error("the request query is not valid: {0}")]
    InvalidQuery(#[from] QueryRejection),
    #[error("the tunnel request for node {node} is not an upgrade to bosun-tunnel")]
    TunnelUpgradeRequired { node: String },
    #[error("sign in first")]
    Unauthenticated,
    #[error("the enrolment token is not valid; make a new one in Setup, Machines")]
    EnrolmentTokenInvalid,
    #[error(
        "node name {node} is not valid: it holds 1 to {MAX_NODE_NAME_BYTES} of A to Z, a to z, 0 to 9, ., _ and -"
    )]
    NodeNameInvalid { node: String },
    #[error("the team has a node named {node} already")]
    NodeNameTaken { node: String },
    #[error("the team has no node named {node}")]
    NodeNotFound { node: String },
    #[error("only a team administrator can do this")]
    Forbidden,
    #[error("provider {provider} is not the provider of any configured model")]
    ProviderUnknown { provider: String },
    #[error(
        "a provider key is 1 to {MAX_PROVIDER_KEY_BYTES} bytes long and its label at most {MAX_PROVIDER_KEY_LABEL_CHARS} characters"
    )]
    ProviderKeyInvalid,
    #[error("the team has no key for provider {provider}")]
    ProviderKeyNotFound { provider: String },
    #[error(
        "the team has no key for provider {provider}; a team admin can add one in Setup, Models"
    )]
    ProviderKeyMissing { provider: String },
    #[error(
        "model {slot} is not set up for the team; a team admin can choose where it goes in Setup, Models"
    )]
    ModelNotSetUp { slot: String },
    #[error("connection {name} was not found")]
    ConnectionNotFound { name: String },
    #[error(
        "connection name {name} is not valid: it holds 1 to {MAX_NODE_NAME_BYTES} of A to Z, a to z, 0 to 9, ., _ and -"
    )]
    ConnectionNameInvalid { name: String },
    #[error("connection kind {kind} is not one of {}", SUPPORTED_PROVIDERS.join(", "))]
    ConnectionKindUnknown { kind: String },
    #[error(
        "a connection key is 1 to {MAX_PROVIDER_KEY_BYTES} bytes long and its label at most {MAX_PROVIDER_KEY_LABEL_CHARS} characters"
    )]
    ConnectionKeyInvalid,
    #[error(transparent)]
    ModelUrlRefused(#[from] ModelUrlRefused),
    #[error("connection {name} needs a key, because it is new or its kind or base URL changes")]
    ConnectionKeyMissing { name: String },
    #[error("connection {name} is used by the team models for {}", slots.join(", "))]
    ConnectionInUse { name: String, slots: Vec<String> },
    #[error("model {slot} is not one of the configured models")]
    ModelNotFound { slot: String },
    #[error(
        "a team model has a model name of 1 to {MAX_MODEL_NAME_CHARS} characters without control characters or spaces at either end, prices of 0 or more and an output budget above 0"
    )]
    TeamModelInvalid,
    #[error("team {team} was not found")]
    TeamNotFound { team: String },
    #[error("an invitation is needed to create an account")]
    InvitationRequired,
    #[error("the invitation is not valid")]
    InvitationInvalid,
    #[error("identity provider {provider} is not in service")]
    ProviderNotFound { provider: String },
    #[error("sign-in failed: {step}")]
    SignInFailed { step: String },
    #[error("no route serves {path}")]
    NotFound { path: String },
    #[error("{path} does not take {method}")]
    MethodNotAllowed { method: String, path: String },
    #[error("internal error")]
    Internal(#[from] anyhow::Error),
}

impl From<InvalidAnswers> for ApiError {
    fn from(error: InvalidAnswers) -> Self {
        match error {
            InvalidAnswers::Missing { question } => ApiError::AnswersIncomplete { question },
            error => ApiError::AnswersInvalid(error),
        }
    }
}

impl From<StoreError> for ApiError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::SessionNotFound { id } => ApiError::SessionNotFound { id },
            StoreError::ForkSourceChanged { id, state } => ApiError::NotForkable { id, state },
            StoreError::RepoAlreadyExists { repo } => ApiError::RepoAlreadyExists { repo },
            StoreError::RepoNotFound { repo } => ApiError::RepoNotFound { repo },
            StoreError::McpServerAlreadyExists { name } => {
                ApiError::McpServerAlreadyExists { name }
            }
            StoreError::McpServerNotFound { name } => ApiError::McpServerNotFound { name },
            StoreError::SecretNotFound { name } => ApiError::SecretNotFound { name },
            StoreError::ProviderKeyNotFound { provider } => {
                ApiError::ProviderKeyNotFound { provider }
            }
            StoreError::ConnectionNotFound { name } => ApiError::ConnectionNotFound { name },
            StoreError::ConnectionKeyMissing { name } => ApiError::ConnectionKeyMissing { name },
            StoreError::ConnectionInUse { name, slots } => {
                ApiError::ConnectionInUse { name, slots }
            }
            StoreError::PackageRepoMismatch {
                repo,
                address,
                package_repo,
            } => ApiError::PackageRepoMismatch {
                repo,
                address,
                package_repo,
            },
            StoreError::Internal(error) => ApiError::Internal(error),
        }
    }
}

impl ApiError {
    fn status(&self) -> StatusCode {
        match self {
            ApiError::NodeNotUp { .. }
            | ApiError::FolderNeedsNode
            | ApiError::NodePredatesAutoUpdate { .. }
            | ApiError::NoPersona
            | ApiError::PersonaNotFound { .. }
            | ApiError::PersonaModelNotFound { .. }
            | ApiError::PackageRepoMismatch { .. }
            | ApiError::ChildIsWatchOnly { .. }
            | ApiError::ChildNotForkable { .. }
            | ApiError::NoRepositoryToFork { .. }
            | ApiError::ForkModelNotConfigured { .. }
            | ApiError::ChatModelNotConfigured { .. }
            | ApiError::PushSubscriptionInvalid(_)
            | ApiError::McpServerUrlInvalid
            | ApiError::CredentialEnvNotAllowed { .. }
            | ApiError::McpServerNameRequired
            | ApiError::McpServerUnavailable { .. }
            | ApiError::McpServerNotOAuth { .. }
            | ApiError::SecretNameInvalid { .. }
            | ApiError::NodeNameInvalid { .. }
            | ApiError::SecretValueInvalid
            | ApiError::ProviderUnknown { .. }
            | ApiError::ProviderKeyInvalid
            | ApiError::ProviderKeyMissing { .. }
            | ApiError::ModelNotSetUp { .. }
            | ApiError::ConnectionKeyMissing { .. }
            | ApiError::ConnectionNameInvalid { .. }
            | ApiError::ConnectionKindUnknown { .. }
            | ApiError::ConnectionKeyInvalid
            | ApiError::ModelUrlRefused(_)
            | ApiError::TeamModelInvalid
            | ApiError::MessageEmpty
            | ApiError::PathInvalid { .. }
            | ApiError::TitleEmpty
            | ApiError::AnswersIncomplete { .. }
            | ApiError::AnswersInvalid(_)
            | ApiError::TunnelUpgradeRequired { .. } => StatusCode::BAD_REQUEST,
            ApiError::NodeRejected { .. }
            | ApiError::NodeUnreachable { .. }
            | ApiError::PushFailed { .. }
            | ApiError::GithubFailed { .. }
            | ApiError::SignInFailed { .. } => StatusCode::BAD_GATEWAY,
            ApiError::Unauthenticated => StatusCode::UNAUTHORIZED,
            ApiError::InvitationRequired
            | ApiError::InvitationInvalid
            | ApiError::EnrolmentTokenInvalid
            | ApiError::Forbidden => StatusCode::FORBIDDEN,
            // The session is real and the request is well formed; its state is
            // what refuses the request. With no node up, the state of the
            // machines refuses it; a 5xx would report a control plane failure.
            ApiError::NotForkable { .. }
            | ApiError::NoNodeAvailable
            | ApiError::SessionRunning { .. }
            | ApiError::SessionCreating { .. }
            | ApiError::QuestionPending { .. }
            | ApiError::NoQuestionOnScreen { .. }
            | ApiError::DecisionStateInvalid { .. }
            | ApiError::DecisionChanged { .. }
            | ApiError::GithubTokenMissing
            | ApiError::NoWorkingCopy { .. }
            | ApiError::NoBranch { .. }
            | ApiError::NoOrigin { .. }
            | ApiError::NotOnGithub { .. }
            | ApiError::RepoAlreadyExists { .. }
            | ApiError::McpServerAlreadyExists { .. }
            | ApiError::ConnectionInUse { .. }
            | ApiError::NodeNameTaken { .. } => StatusCode::CONFLICT,
            ApiError::SessionNotFound { .. }
            | ApiError::DecisionNotFound { .. }
            | ApiError::RepoNotFound { .. }
            | ApiError::McpServerNotFound { .. }
            | ApiError::SecretNotFound { .. }
            | ApiError::ProviderKeyNotFound { .. }
            | ApiError::ConnectionNotFound { .. }
            | ApiError::ModelNotFound { .. }
            | ApiError::ProviderNotFound { .. }
            | ApiError::TeamNotFound { .. }
            | ApiError::NodeNotFound { .. }
            | ApiError::NotFound { .. } => StatusCode::NOT_FOUND,
            ApiError::MethodNotAllowed { .. } => StatusCode::METHOD_NOT_ALLOWED,
            ApiError::McpOAuth(McpOAuthError::Internal(_)) => StatusCode::INTERNAL_SERVER_ERROR,
            ApiError::McpOAuth(_) => StatusCode::BAD_REQUEST,
            // A failed repo fetch maps its skills-fetch error kind to the
            // status the fetch failed with: a repo or ref GitHub does not
            // have is 404, a malformed repo 400, an indexing problem 422, a
            // broken upstream 502, and an internal failure 500.
            ApiError::SkillRepoFetch(error) => match error {
                SkillsFetchError::RepositoryNotFound { .. }
                | SkillsFetchError::RefNotFound { .. } => StatusCode::NOT_FOUND,
                SkillsFetchError::MalformedRepo { .. } => StatusCode::BAD_REQUEST,
                SkillsFetchError::Index { .. } | SkillsFetchError::TreeTruncated { .. } => {
                    StatusCode::UNPROCESSABLE_ENTITY
                }
                SkillsFetchError::HttpStatus { .. } | SkillsFetchError::Network { .. } => {
                    StatusCode::BAD_GATEWAY
                }
                SkillsFetchError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
            },
            ApiError::InvalidJson(rejection) => rejection.status(),
            ApiError::InvalidPath(rejection) => rejection.status(),
            ApiError::InvalidQuery(rejection) => rejection.status(),
            ApiError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// The variant's name in snake case, which a client branches on. Every
    /// internal failure is `internal`.
    pub(crate) fn code(&self) -> &'static str {
        match self {
            ApiError::NodeNotUp { .. } => "node_not_up",
            ApiError::NoNodeAvailable => "no_node_available",
            ApiError::FolderNeedsNode => "folder_needs_node",
            ApiError::NodePredatesAutoUpdate { .. } => "node_predates_auto_update",
            ApiError::NodeRejected { .. } => "node_rejected",
            ApiError::NodeUnreachable { .. } => "node_unreachable",
            ApiError::SessionNotFound { .. } => "session_not_found",
            ApiError::ChildIsWatchOnly { .. } => "child_is_watch_only",
            ApiError::ChildNotForkable { .. } => "child_not_forkable",
            ApiError::ForkModelNotConfigured { .. } => "fork_model_not_configured",
            ApiError::NotForkable { .. } => "not_forkable",
            ApiError::NoRepositoryToFork { .. } => "no_repository_to_fork",
            ApiError::NoPersona => "no_persona",
            ApiError::SessionRunning { .. } => "session_running",
            ApiError::SessionCreating { .. } => "session_creating",
            ApiError::QuestionPending { .. } => "question_pending",
            ApiError::NoQuestionOnScreen { .. } => "no_question_on_screen",
            ApiError::MessageEmpty => "message_empty",
            ApiError::DecisionNotFound { .. } => "decision_not_found",
            ApiError::DecisionStateInvalid { .. } => "decision_state_invalid",
            ApiError::DecisionChanged { .. } => "decision_changed",
            ApiError::ChatModelNotConfigured { .. } => "chat_model_not_configured",
            ApiError::AnswersIncomplete { .. } => "answers_incomplete",
            ApiError::AnswersInvalid(_) => "answers_invalid",
            ApiError::PersonaNotFound { .. } => "persona_not_found",
            ApiError::PersonaModelNotFound { .. } => "persona_model_not_found",
            ApiError::RepoAlreadyExists { .. } => "repo_already_exists",
            ApiError::RepoNotFound { .. } => "repo_not_found",
            ApiError::McpServerNameRequired => "mcp_server_name_required",
            ApiError::McpServerAlreadyExists { .. } => "mcp_server_already_exists",
            ApiError::McpServerNotFound { .. } => "mcp_server_not_found",
            ApiError::McpServerUnavailable { .. } => "mcp_server_unavailable",
            ApiError::McpServerNotOAuth { .. } => "mcp_server_not_oauth",
            ApiError::McpOAuth(McpOAuthError::Internal(_)) => "internal",
            ApiError::McpOAuth(_) => "mcp_oauth",
            ApiError::McpServerUrlInvalid => "mcp_server_url_invalid",
            ApiError::CredentialEnvNotAllowed { .. } => "credential_env_not_allowed",
            ApiError::SecretNameInvalid { .. } => "secret_name_invalid",
            ApiError::SecretValueInvalid => "secret_value_invalid",
            ApiError::SecretNotFound { .. } => "secret_not_found",
            ApiError::GithubTokenMissing => "github_token_missing",
            ApiError::NoWorkingCopy { .. } => "no_working_copy",
            ApiError::PathInvalid { .. } => "path_invalid",
            ApiError::NoBranch { .. } => "no_branch",
            ApiError::NoOrigin { .. } => "no_origin",
            ApiError::NotOnGithub { .. } => "not_on_github",
            ApiError::TitleEmpty => "title_empty",
            ApiError::PushFailed { .. } => "push_failed",
            ApiError::GithubFailed { .. } => "github_failed",
            ApiError::PackageRepoMismatch { .. } => "package_repo_mismatch",
            ApiError::SkillRepoFetch(SkillsFetchError::Internal(_)) => "internal",
            ApiError::SkillRepoFetch(_) => "skill_repo_fetch",
            ApiError::PushSubscriptionInvalid(_) => "push_subscription_invalid",
            ApiError::InvalidJson(_) => "invalid_json",
            ApiError::InvalidPath(_) => "invalid_path",
            ApiError::InvalidQuery(_) => "invalid_query",
            ApiError::TunnelUpgradeRequired { .. } => "tunnel_upgrade_required",
            ApiError::Unauthenticated => "unauthenticated",
            ApiError::EnrolmentTokenInvalid => "enrolment_token_invalid",
            ApiError::NodeNameInvalid { .. } => "node_name_invalid",
            ApiError::NodeNameTaken { .. } => "node_name_taken",
            ApiError::NodeNotFound { .. } => "node_not_found",
            ApiError::Forbidden => "forbidden",
            ApiError::ProviderUnknown { .. } => "provider_unknown",
            ApiError::ProviderKeyInvalid => "provider_key_invalid",
            ApiError::ProviderKeyNotFound { .. } => "provider_key_not_found",
            ApiError::ProviderKeyMissing { .. } => "provider_key_missing",
            ApiError::ModelNotSetUp { .. } => "model_not_set_up",
            ApiError::ConnectionNotFound { .. } => "connection_not_found",
            ApiError::ConnectionNameInvalid { .. } => "connection_name_invalid",
            ApiError::ConnectionKindUnknown { .. } => "connection_kind_unknown",
            ApiError::ConnectionKeyInvalid => "connection_key_invalid",
            ApiError::ModelUrlRefused(_) => "model_url_refused",
            ApiError::ConnectionKeyMissing { .. } => "connection_key_missing",
            ApiError::ConnectionInUse { .. } => "connection_in_use",
            ApiError::ModelNotFound { .. } => "model_not_found",
            ApiError::TeamModelInvalid => "team_model_invalid",
            ApiError::TeamNotFound { .. } => "team_not_found",
            ApiError::InvitationRequired => "invitation_required",
            ApiError::InvitationInvalid => "invitation_invalid",
            ApiError::ProviderNotFound { .. } => "provider_not_found",
            ApiError::SignInFailed { .. } => "sign_in_failed",
            ApiError::NotFound { .. } => "not_found",
            ApiError::MethodNotAllowed { .. } => "method_not_allowed",
            ApiError::Internal(_) => "internal",
        }
    }

    /// The message a client shows. An internal failure names only the step
    /// that failed, the outermost context of its chain; the chain itself
    /// goes to the log.
    fn message(&self) -> String {
        match self {
            ApiError::Internal(error)
            | ApiError::McpOAuth(McpOAuthError::Internal(error))
            | ApiError::SkillRepoFetch(SkillsFetchError::Internal(error)) => {
                format!("internal error: {error}")
            }
            _ => self.to_string(),
        }
    }

    /// Logs the error where a route handles it: a server error as an error,
    /// a refusal as a warning, and an unknown path or method quietly.
    pub(crate) fn log(&self) {
        let status = self.status();
        let code = self.code();
        let quiet = matches!(
            self,
            ApiError::NotFound { .. } | ApiError::MethodNotAllowed { .. }
        );
        let error = self.display_chain();
        let status_code = status.as_u16();
        if status.is_server_error() {
            tracing::error!(code, status = status_code, %error, "request failed");
        } else if quiet {
            tracing::debug!(code, status = status_code, %error, "request refused");
        } else {
            tracing::warn!(code, status = status_code, %error, "request refused");
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        self.log();
        let body = ErrorBody {
            error: ErrorDetail {
                code: self.code().to_string(),
                message: self.message(),
            },
        };
        (self.status(), Json(body)).into_response()
    }
}

pub struct AppState {
    pub registry: Arc<NodeRegistry>,
    pub commands: Arc<CommandQueue>,
    pub tunnels: Arc<TunnelRegistry>,
    /// The service tables: users, teams and what signs them in, and the
    /// push signing key. A handler reaches a team's rows only through
    /// `Caller`.
    pub directory: Directory,
    /// The key each team's key is derived from, for the team's sealed
    /// values.
    pub master_key: MasterKey,

    /// The GitHub client the skill-repo routes fetch through. Built at boot
    /// from the resolved `github_token` and injected in tests to point at a
    /// stub.
    pub github: GitHubClient,
    /// The session loops, and the model catalogue they call through.
    pub loops: Arc<AgentRegistry>,
    /// Configured personas, keyed by persona name.
    pub personas: HashMap<String, PersonaConfig>,
    /// The persona sessions use when a request names none.
    pub default_persona: Option<String>,
    /// The configured MCP OAuth callback URL, served as the callback route.
    pub oauth_redirect_uri: Option<String>,
    /// The origins other than its own that may call the client API.
    pub cors_origins: Vec<String>,
    /// How many days a quiet tree stays to review before it is parked.
    pub parked_after_days: u64,
    /// The identity providers in service.
    pub identity_providers: IdentityProviders,
    /// The sign-ins in progress through those providers.
    pub sign_in: SignIn,
    /// The OAuth flow context the authorize and callback routes use.
    pub mcp_oauth: McpOAuthContext,
    /// The shared MCP connections of every team: the loops borrow them and
    /// the retry route asks them for an immediate attempt.
    pub mcp: Arc<McpManagers>,
}

impl AppState {
    /// The providers of the configured models, each once.
    fn model_providers(&self) -> BTreeSet<&str> {
        self.loops.models.providers()
    }

    /// Fails with `ProviderKeyMissing` when slot `model` goes to its default
    /// and the team of `store` has no key for the default's provider, and
    /// with `ModelNotSetUp` when the slot has neither a team model nor a
    /// default, so a session that could never call its model is not started.
    async fn check_model_ready(&self, store: &TeamStore, model: &str) -> Result<(), ApiError> {
        match self.loops.models.check_ready(store, model).await {
            Ok(()) => Ok(()),
            Err(ConnectError::NoKey { provider }) => Err(ApiError::ProviderKeyMissing { provider }),
            Err(ConnectError::NotSetUp { slot }) => Err(ApiError::ModelNotSetUp { slot }),
            Err(error) => Err(ApiError::Internal(
                anyhow::Error::from(error).context("failed to check the team's model"),
            )),
        }
    }

    /// Resolves the persona a session request names, falling back to the
    /// configured default, and checks its model is configured. Resolution
    /// is live by name, so an unknown persona is a clear error at session
    /// start. Returns the persona's name and its config.
    fn resolve_persona(
        &self,
        requested: &Option<String>,
    ) -> Result<(String, &PersonaConfig), ApiError> {
        let name = match requested {
            Some(name) => name.clone(),
            None => self.default_persona.clone().ok_or(ApiError::NoPersona)?,
        };
        let persona = self
            .personas
            .get(&name)
            .ok_or_else(|| ApiError::PersonaNotFound {
                persona: name.clone(),
            })?;
        if !self.loops.models.contains(&persona.model) {
            return Err(ApiError::PersonaModelNotFound {
                persona: name.clone(),
                model: persona.model.clone(),
            });
        }
        Ok((name, persona))
    }
}

/// Control-plane boot recovery. A session that was running keeps running: it is
/// woken once, after its node has reconnected, and the work the restart cut off
/// is re-run rather than left for the user to notice. Every surviving session's
/// loop is re-spawned so it rehydrates from the store. A child that was running
/// does not continue on its own: it is parked in `waiting_for_input` and reports
/// the restart to its parent, whose loop wakes and re-decides it with
/// `message_child` or abandons it. A `creating` session ran nothing, and a
/// running session whose model is no longer configured has no loop to run, so
/// both keep the crash rule: marked `interrupted` with a crash cause, and a child
/// among them authors a failure event for its parent to re-decide. A child the
/// user interrupted authors nothing: its cause is `User`, and it stays stopped
/// until the user acts. The events are authored only after every loop is
/// running, so the wakes that carry them are never lost to a loop that has not
/// started yet.
/// The node a session's work runs on, for a waiter that has to know whether the
/// node is reachable again before it resumes the session.
async fn session_node(store: &TeamStore, session_id: &str) -> Option<String> {
    match store.get_session(session_id).await {
        Ok(Some(session)) => Some(session.node),
        Ok(None) => {
            warn!(
                session_id = %session_id,
                "the session is gone before its resume"
            );
            None
        }
        Err(error) => {
            warn!(
                session_id = %session_id,
                error = %error.display_chain(),
                "failed to read the session for its resume"
            );
            None
        }
    }
}

/// How long a resumed session waits for its node to reconnect before the resume
/// is given up for this boot. The nodes re-dial within about a second of the
/// plane listening; the bound covers one that is slow, and one that is gone.
const RESUME_TUNNEL_WAIT: Duration = Duration::from_secs(30);

/// Runs the boot recovery for every team, one team after another.
pub async fn recover(state: &Arc<AppState>) {
    let stores = match team_stores(&state.directory, &state.master_key).await {
        Ok(stores) => stores,
        Err(error) => {
            tracing::error!(
                error = %error.display_chain(),
                "failed to list teams on recovery"
            );
            return;
        }
    };
    for store in &stores {
        recover_team(state, store).await;
    }
}

async fn recover_team(state: &Arc<AppState>, store: &TeamStore) {
    let sessions = match store.list_sessions().await {
        Ok(sessions) => sessions,
        Err(error) => {
            tracing::error!(
                error = %error.display_chain(),
                "failed to list sessions on recovery"
            );
            return;
        }
    };
    // A session that was running when the plane stopped keeps running: nothing
    // is marked, and it is woken once below to re-run what the restart cut off —
    // the calls its thread left unanswered, or the turn itself. A deployment is
    // not an interruption the session has to be told about.
    //
    // A running child does not continue on its own: its interruption is its
    // parent's to decide, so it reports the restart and waits, and the parent's
    // re-decision resumes it or abandons it. A `creating` session ran nothing,
    // and a running session whose model is no longer configured has no loop to
    // run: both keep the crash rule.
    let mut resuming = Vec::new();
    let mut restarted_children = Vec::new();
    let mut crashed_children = Vec::new();
    for session in &sessions {
        let runnable = state.loops.models.contains(&session.model);
        match session.state {
            SessionState::Running if runnable && session.parent_id.is_none() => {
                info!(
                    session_id = %session.id,
                    "resuming the session a restart interrupted"
                );
                resuming.push(session.id.clone());
            }
            SessionState::Running if runnable => {
                if let Err(error) = store
                    .set_state(&session.id, SessionState::WaitingForInput)
                    .await
                {
                    warn!(
                        session_id = %session.id,
                        error = %error.display_chain(),
                        "failed to park the child after a restart"
                    );
                    continue;
                }
                info!(
                    session_id = %session.id,
                    "child reports the restart to its parent"
                );
                restarted_children.push(session.id.clone());
            }
            SessionState::Running | SessionState::Creating => {
                if let Err(error) = store
                    .mark_interrupted(&session.id, InterruptCause::Crash)
                    .await
                {
                    warn!(
                        session_id = %session.id,
                        error = %error.display_chain(),
                        "failed to mark the session interrupted"
                    );
                    continue;
                }
                info!(
                    session_id = %session.id,
                    from = ?session.state,
                    "session interrupted by control-plane restart"
                );
                if session.parent_id.is_some() {
                    crashed_children.push(session.id.clone());
                }
            }
            _ => {}
        }
    }
    for session in &sessions {
        if state.loops.models.contains(&session.model) {
            state.loops.start(
                &session.id,
                store.clone(),
                state.tunnels.clone(),
                &session.model,
            );
        } else {
            warn!(
                session_id = %session.id,
                model = %session.model,
                "skipping loop: model not configured"
            );
        }
    }
    // One wake per session per boot: a session that keeps crashing the plane
    // re-runs on each boot, and nothing else bounds the resume.
    //
    // The resume waits for the session's node. The nodes dial back in after a
    // restart, and the listener that accepts them binds after recovery, so
    // waking a session now would re-issue its call against a control plane that
    // has not heard from the node yet, and record that failure as the call's
    // result. Each wait is its own task, so the boot waits for no node; a node
    // that never comes back leaves its session to the next boot, or to a user
    // message, rather than spending the wake on a call that cannot reach it.
    for session_id in &resuming {
        let state = state.clone();
        let store = store.clone();
        let session_id = session_id.clone();
        tokio::spawn(async move {
            let Some(node) = session_node(&store, &session_id).await else {
                return;
            };
            // The tunnel registry holds a node's tunnel only while it is
            // connected, so this is the same reachability the tool path needs.
            let deadline = tokio::time::Instant::now() + RESUME_TUNNEL_WAIT;
            while !state.tunnels.has_tunnel(store.team_id(), &node) {
                if tokio::time::Instant::now() >= deadline {
                    warn!(
                        session_id = %session_id,
                        node = %node,
                        secs = RESUME_TUNNEL_WAIT.as_secs(),
                        "the node has not reconnected; the session resumes on the next boot or on a user message"
                    );
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            state.loops.resume(store.team_id(), &session_id);
        });
    }
    for child_id in &restarted_children {
        let _ = author_child_event(
            store,
            Some(&*state.loops.mailbox(store.team_id())),
            child_id,
            ChildEventKind::Report,
            RESTART_REPORT_TEXT.to_string(),
            None,
        )
        .await;
    }
    for child_id in &crashed_children {
        // A missing parent and a refused append are handled inside
        // `author_child_event`, which returns Ok for both, so nothing is left
        // to handle here.
        let _ = author_child_event(
            store,
            Some(&*state.loops.mailbox(store.team_id())),
            child_id,
            ChildEventKind::Failure,
            CRASH_FAILURE_TEXT.to_string(),
            None,
        )
        .await;
    }
    info!(
        count = sessions.len(),
        resuming = resuming.len(),
        "recovered sessions"
    );
}

/// The path prefixes the router serves routes below. A path and method the
/// router already serves panics when the router is built, and any other
/// collision leaves the callback unreachable or hides a front-end path.
const RESERVED_PATH_PREFIXES: &[&str] = &["/api/", "/node/", "/assets/"];

/// The `oauth_redirect_uri` names a path the control plane cannot serve as
/// the OAuth callback.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct OauthRedirectUriError(String);

/// The path the OAuth callback registers on: the `oauth_redirect_uri`'s path.
/// A path the router cannot serve, or one it already serves, is an error:
/// registering the callback there would panic or leave it unreachable.
/// `Url::path` returns `"/"` rather than an empty string for a URL with no
/// path, so a bare origin collides on the root route.
pub fn oauth_callback_path(redirect_uri: &str) -> Result<String, OauthRedirectUriError> {
    let url = reqwest::Url::parse(redirect_uri).map_err(|error| {
        OauthRedirectUriError(format!("oauth_redirect_uri is not a valid URL: {error}"))
    })?;
    let path = url.path();
    // A URL that cannot be a base, such as one written without its scheme,
    // has a path with no leading slash; a segment starting with `:` or `*`
    // is axum's parameter syntax. `Router::route` panics on both. Braces need
    // no check: the URL parser percent-encodes `{` and `}`, so a raw brace
    // never reaches the path.
    if !path.starts_with('/')
        || path
            .split('/')
            .any(|segment| segment.starts_with(':') || segment.starts_with('*'))
    {
        return Err(OauthRedirectUriError(format!(
            "oauth_redirect_uri resolves to path {path}, which the router cannot serve"
        )));
    }
    if crate::ui::uses_path(path)
        || RESERVED_PATH_PREFIXES
            .iter()
            .any(|prefix| is_at_or_below(path, prefix))
    {
        return Err(OauthRedirectUriError(format!(
            "oauth_redirect_uri resolves to path {path}, which the control plane already serves"
        )));
    }
    Ok(path.to_string())
}

pub fn router(state: Arc<AppState>) -> Router {
    // A new client route goes in `api_routes` or `team_routes`, not here, so
    // the isolation tests in `tests/isolation.rs` see it.
    let mut api = routes_from(api_routes())
        .nest(TEAM_PREFIX, team_router(state.clone()))
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
        .layer(from_fn(crate::sign_in::refresh_session_cookie));
    // `nest` hands `/api/v1/` to no route of `api`, so it gets its own here.
    let mut api_root = Router::new().route("/api/v1/", any(not_found));
    // Only the client API takes the layer: nodes are not browsers, and the
    // node routes never answer another origin.
    match crate::cors::cors_layer(&state.cors_origins) {
        Ok(Some(cors)) => {
            api = api.layer(cors.clone());
            api_root = api_root.layer(cors);
        }
        Ok(None) => {}
        Err(error) => {
            tracing::error!(error = %error, "the client API allows no other origin");
        }
    }
    let node = Router::new()
        .route("/enrol", post(enrol))
        .route("/poll", post(poll))
        .route("/tunnel/{node}", get(tunnel))
        .method_not_allowed_fallback(method_not_allowed);
    let mut app = Router::new()
        .nest("/api/v1", api)
        .merge(api_root)
        .nest("/node/v1", node);

    // The callback registers before the version-header layer, so its responses
    // carry `X-Bosun-Version` like every other response.
    if let Some(uri) = state.oauth_redirect_uri.as_deref() {
        match oauth_callback_path(uri) {
            Ok(path) => app = app.route(&path, get(mcp_oauth_callback)),
            Err(error) => {
                tracing::error!(error = %error, "the OAuth callback route was not registered");
            }
        }
    }

    app = app
        .fallback(not_found_or_front_end)
        .layer(from_fn(add_version_header));
    app.with_state(state)
}

/// The routes that read or change one team's data, below
/// `/api/v1/teams/{team}`. Each handler takes `Caller`.
fn team_router(state: Arc<AppState>) -> Router<Arc<AppState>> {
    members_only(routes_from(team_routes()), state)
}

/// `routes` with a check that the signed-in user is a member of the path's
/// team before any of them runs.
fn members_only(routes: Router<Arc<AppState>>, state: Arc<AppState>) -> Router<Arc<AppState>> {
    routes
        .route_layer(from_fn_with_state(state, crate::extract::require_member))
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
}

/// One client route: its method, its path, and its handler. `router` serves
/// the routes of `api_routes` and `team_routes` and no other client route, so
/// `client_routes` lists exactly what it serves.
struct ClientRoute {
    method: Method,
    path: &'static str,
    endpoint: MethodRouter<Arc<AppState>>,
}

fn route<H, T>(method: Method, path: &'static str, handler: H) -> ClientRoute
where
    H: Handler<T, Arc<AppState>>,
    T: 'static,
{
    let filter = MethodFilter::try_from(method.clone())
        .unwrap_or_else(|_| panic!("no route can take {method}"));
    ClientRoute {
        method,
        path,
        endpoint: on(filter, handler),
    }
}

fn routes_from(routes: Vec<ClientRoute>) -> Router<Arc<AppState>> {
    routes.into_iter().fold(Router::new(), |router, route| {
        router.route(route.path, route.endpoint)
    })
}

/// Where the team routes sit below `/api/v1`.
const TEAM_PREFIX: &str = "/teams/{team}";

/// Every client route `router` serves, as its method and its path template
/// below `/api/v1`, such as `GET /teams/{team}/sessions/{id}`. The isolation
/// tests check each one against a caller from another team.
pub fn client_routes() -> Vec<(Method, String)> {
    let api = api_routes()
        .into_iter()
        .map(|route| (route.method, route.path.to_string()));
    let team = team_routes()
        .into_iter()
        .map(|route| (route.method, format!("{TEAM_PREFIX}{}", route.path)));
    api.chain(team).collect()
}

/// The client routes outside a team, below `/api/v1`.
fn api_routes() -> Vec<ClientRoute> {
    vec![
        route(Method::GET, "/push/key", push_key),
        route(Method::GET, "/auth/providers", auth_providers),
        route(Method::GET, "/auth/start/{provider}", crate::sign_in::start),
        route(
            Method::GET,
            "/auth/callback/{provider}",
            crate::sign_in::callback,
        ),
        route(Method::POST, "/auth/signout", crate::sign_in::sign_out),
        route(Method::GET, "/me", crate::sign_in::me),
        route(
            Method::GET,
            "/invitations/{code}",
            crate::sign_in::invitation,
        ),
        route(Method::GET, "/schema.json", schema),
    ]
}

/// The routes below `/api/v1/teams/{team}`.
fn team_routes() -> Vec<ClientRoute> {
    vec![
        route(Method::POST, "/push/subscriptions", add_push_subscription),
        route(
            Method::DELETE,
            "/push/subscriptions",
            remove_push_subscription,
        ),
        route(Method::GET, "/nodes", nodes),
        route(Method::POST, "/nodes/enrolment", create_enrolment),
        route(Method::DELETE, "/nodes/{name}", remove_node),
        route(Method::GET, "/nodes/{name}/dirs", dirs),
        route(Method::POST, "/nodes/{name}/update", node_update),
        route(Method::GET, "/sessions", sessions),
        route(Method::POST, "/sessions", create_session),
        route(Method::GET, "/sessions/{id}", session_detail),
        route(Method::PATCH, "/sessions/{id}", update_session),
        route(Method::DELETE, "/sessions/{id}", stop_session),
        route(Method::POST, "/sessions/{id}/messages", add_message),
        route(Method::POST, "/sessions/{id}/reject", reject_ask),
        route(Method::POST, "/sessions/{id}/fork", fork),
        route(Method::POST, "/sessions/{id}/clear", clear),
        route(Method::POST, "/sessions/{id}/interrupt", interrupt),
        route(
            Method::GET,
            "/sessions/{id}/model-calls",
            session_model_calls,
        ),
        route(Method::GET, "/sessions/{id}/events", events),
        route(Method::GET, "/sessions/{id}/events/history", history),
        route(Method::GET, "/sessions/{id}/crew", crate::crew::crew),
        route(
            Method::GET,
            "/sessions/{id}/crew/stream",
            crate::crew::crew_stream,
        ),
        route(Method::GET, "/trees", trees),
        route(Method::PUT, "/reader", set_reader),
        route(Method::GET, "/reader/since", reader_since),
        route(Method::GET, "/sessions/{id}/decisions", session_decisions),
        route(Method::PATCH, "/decisions/{id}", update_decision),
        route(Method::POST, "/decisions/{id}/change", change_decision),
        route(Method::POST, "/decisions/{id}/messages", decision_message),
        route(Method::GET, "/sessions/{id}/changes", crate::edits::changes),
        route(
            Method::GET,
            "/sessions/{id}/changes/diff",
            crate::edits::diff,
        ),
        route(
            Method::POST,
            "/sessions/{id}/changes/messages",
            crate::edits::edit_message_route,
        ),
        route(
            Method::GET,
            "/sessions/{id}/pull-request",
            crate::edits::pull_request,
        ),
        route(
            Method::POST,
            "/sessions/{id}/pull-request",
            crate::edits::open_pull_request,
        ),
        route(Method::POST, "/sessions/{id}/push", crate::edits::push),
        route(Method::GET, "/skills/repos", skill_repos),
        route(Method::POST, "/skills/repos", add_skill_repo),
        route(Method::PATCH, "/skills/repos/{repo}", patch_skill_repo),
        route(Method::DELETE, "/skills/repos/{repo}", remove_skill_repo),
        route(
            Method::POST,
            "/skills/repos/{repo}/update",
            update_skill_repo,
        ),
        route(Method::GET, "/mcp/servers", mcp_servers),
        route(Method::POST, "/mcp/servers", add_mcp_server),
        route(Method::PATCH, "/mcp/servers/{name}", update_mcp_server),
        route(Method::DELETE, "/mcp/servers/{name}", remove_mcp_server),
        route(
            Method::POST,
            "/mcp/servers/{name}/authorize",
            authorize_mcp_server,
        ),
        route(Method::POST, "/mcp/servers/{name}/retry", retry_mcp_server),
        route(Method::GET, "/secrets", secrets),
        route(Method::PUT, "/secrets/{name}", set_secret),
        route(Method::DELETE, "/secrets/{name}", remove_secret),
        route(Method::GET, "/keys", provider_keys),
        route(Method::PUT, "/keys/{provider}", set_provider_key),
        route(Method::DELETE, "/keys/{provider}", remove_provider_key),
        route(Method::GET, "/connections", connections),
        route(Method::PUT, "/connections/{name}", set_connection),
        route(Method::DELETE, "/connections/{name}", remove_connection),
        route(Method::GET, "/models", team_models),
        route(Method::PUT, "/models/{slot}", set_team_model),
        route(Method::DELETE, "/models/{slot}", remove_team_model),
        route(Method::GET, "/personas", personas),
    ]
}

/// Puts the control plane's version on every response, so a client learns it
/// is outdated from any command, with no extra roundtrip.
async fn add_version_header(request: Request<Body>, next: Next) -> Response {
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        bosun_common::types::X_BOSUN_VERSION,
        HeaderValue::from_static(bosun_common::version::VERSION),
    );
    response
}

/// The path prefixes whose errors answer in the API's error format.
const API_PATH_PREFIXES: &[&str] = &["/api/", "/node/"];

/// Whether `path` is below `prefix`, or is `prefix` without its trailing slash.
fn is_at_or_below(path: &str, prefix: &str) -> bool {
    path.starts_with(prefix) || path == prefix.trim_end_matches('/')
}

/// A path no route serves. Below the API's prefixes the answer is
/// `not_found` in the error format; any other path belongs to the web front
/// end.
async fn not_found_or_front_end(method: Method, OriginalUri(uri): OriginalUri) -> Response {
    let path = uri.path();
    if API_PATH_PREFIXES
        .iter()
        .any(|prefix| is_at_or_below(path, prefix))
    {
        ApiError::NotFound {
            path: path.to_string(),
        }
        .into_response()
    } else {
        crate::ui::serve(&method, path)
    }
}

/// A client API path no route serves. The client API answers it itself, so
/// the answer passes through the CORS layer like any other.
async fn not_found(OriginalUri(uri): OriginalUri) -> ApiError {
    ApiError::NotFound {
        path: uri.path().to_string(),
    }
}

async fn method_not_allowed(method: Method, OriginalUri(uri): OriginalUri) -> ApiError {
    ApiError::MethodNotAllowed {
        method: method.to_string(),
        path: uri.path().to_string(),
    }
}

/// The `{id}` segment of a team route's path. The `{team}` segment is
/// `Caller`'s.
#[derive(Deserialize)]
pub(crate) struct IdPath<T> {
    pub(crate) id: T,
}

/// The `{name}` segment of a team route's path.
#[derive(Deserialize)]
pub(crate) struct NamePath {
    name: String,
}

/// The `{repo}` segment of a team route's path.
#[derive(Deserialize)]
pub(crate) struct RepoPath {
    repo: String,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct PushPublicKey {
    public_key: String,
}

/// The JSON Schema of every type the client routes take or send.
async fn schema() -> Json<serde_json::Value> {
    Json(crate::schema::client_api_schema())
}

/// The public key a browser subscribes to push notifications with.
#[instrument(skip_all, fields(user_id = %signed_in.user_id))]
async fn push_key(
    State(state): State<Arc<AppState>>,
    signed_in: SignedIn,
) -> Result<Json<PushPublicKey>, ApiError> {
    let key = crate::push::PushKey::load(&state.directory).await?;
    Ok(Json(PushPublicKey {
        public_key: key.public_key(),
    }))
}

/// Keeps a browser's push subscription, so it gets the trees' notifications.
/// The front end's origin becomes the contact the control plane signs each
/// message with.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id))]
async fn add_push_subscription(
    caller: Caller,
    headers: HeaderMap,
    ApiJson(body): ApiJson<crate::push::SubscriptionBody>,
) -> Result<StatusCode, ApiError> {
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let subscription = crate::push::subscription(body, origin)?;
    caller
        .store
        .add_push_subscription(&caller.user_id, &subscription)
        .await?;
    tracing::info!(origin = %subscription.origin, "push subscription added");
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct PushEndpoint {
    endpoint: String,
}

/// Forgets the caller's push subscription for a browser. Forgetting one that
/// is not kept, or that another member added, succeeds too and removes
/// nothing.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id))]
async fn remove_push_subscription(
    caller: Caller,
    ApiJson(body): ApiJson<PushEndpoint>,
) -> Result<StatusCode, ApiError> {
    caller
        .store
        .remove_push_subscription(&caller.user_id, &body.endpoint)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The answer to `POST /api/v1/teams/{team}/nodes/enrolment`.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct NodeEnrolment {
    /// The enrolment token. It is shown once: the store keeps only its hash.
    token: String,
    expires_at_secs: i64,
    /// The command that enrols a machine with the token.
    command: String,
}

/// Makes a single-use enrolment token for the team, valid for one hour.
#[instrument(skip_all, fields(team_id = %admin.team_id.as_str(), user_id = %admin.user_id))]
async fn create_enrolment(
    State(state): State<Arc<AppState>>,
    Admin(admin): Admin,
) -> Result<Json<NodeEnrolment>, ApiError> {
    let expires_at_secs = now_secs() + ENROLMENT_TOKEN_SECS;
    let token = state
        .directory
        .create_enrolment_token(&admin.team_id, &admin.user_id, expires_at_secs)
        .await?;
    info!(team_id = %admin.team_id.as_str(), "enrolment token made");
    Ok(Json(NodeEnrolment {
        command: format!("bosun node --config node.toml --join {}", token.as_str()),
        token: token.as_str().to_string(),
        expires_at_secs,
    }))
}

/// Enrols a node with an enrolment token and answers its node token.
#[instrument(skip_all)]
async fn enrol(
    State(state): State<Arc<AppState>>,
    ApiJson(req): ApiJson<EnrolRequest>,
) -> Result<Json<EnrolResponse>, ApiError> {
    if !node_name_is_valid(&req.node_name) {
        return Err(ApiError::NodeNameInvalid {
            node: req.node_name,
        });
    }
    match state
        .directory
        .enrol(&req.token, &req.node_name, now_secs())
        .await?
    {
        Enrolment::Enrolled {
            team_id,
            node_token,
        } => {
            info!(team_id = %team_id.as_str(), node = %req.node_name, "node enrolled");
            Ok(Json(EnrolResponse {
                node_token: node_token.as_str().to_string(),
                team_id: team_id.as_str().to_string(),
            }))
        }
        Enrolment::TokenInvalid => Err(ApiError::EnrolmentTokenInvalid),
        Enrolment::NameTaken => Err(ApiError::NodeNameTaken {
            node: req.node_name,
        }),
    }
}

/// Whether `name` can name a node: 1 to `MAX_NODE_NAME_BYTES` of A to Z,
/// a to z, 0 to 9, `.`, `_` and `-`.
fn node_name_is_valid(name: &str) -> bool {
    (1..=MAX_NODE_NAME_BYTES).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

/// Removes one of the team's nodes: its token stops working, and its
/// registry entry and tunnel go.
#[instrument(skip_all, fields(team_id = %admin.team_id.as_str(), user_id = %admin.user_id, node = %name))]
async fn remove_node(
    State(state): State<Arc<AppState>>,
    Admin(admin): Admin,
    ApiPath(NamePath { name }): ApiPath<NamePath>,
) -> Result<StatusCode, ApiError> {
    if !state.directory.delete_node(&admin.team_id, &name).await? {
        return Err(ApiError::NodeNotFound { node: name });
    }
    state.registry.remove(&admin.team_id, &name);
    state.tunnels.close(&admin.team_id, &name);
    info!(team_id = %admin.team_id.as_str(), node = %name, "node removed");
    Ok(StatusCode::NO_CONTENT)
}

/// The node's one outbound control request: it reports its heartbeat payload,
/// delivers the previous command's result, and takes the next command. The
/// node's token names the node; a poll that names another node is refused.
#[instrument(skip_all, fields(team_id = %node.team_id.as_str(), node = %node.name))]
async fn poll(
    State(state): State<Arc<AppState>>,
    AuthenticatedNode(node): AuthenticatedNode,
    ApiJson(poll): ApiJson<PollRequest>,
) -> Result<Json<PollResponse>, ApiError> {
    if poll.node_name != node.name {
        return Err(ApiError::Unauthenticated);
    }
    state.registry.upsert(
        &node.team_id,
        &poll.node_name,
        &poll.version,
        poll.update_status,
        SystemTime::now(),
    );
    ensure_still_enrolled(&state, &node).await?;
    if let Some(result) = poll.result {
        state
            .commands
            .report(&node.team_id, &poll.node_name, result);
    }
    let command = state.commands.next(&node.team_id, &poll.node_name).await;
    // The node can be removed while the poll is held. A command taken for it
    // is dropped, and the handler that queued it times out.
    ensure_still_enrolled(&state, &node).await?;
    Ok(Json(PollResponse {
        command,
        version: bosun_common::version::VERSION.to_string(),
    }))
}

/// Answers `unauthenticated` when the node was removed after its token was
/// checked, and forgets its registry entry. A removal deletes the row before
/// it forgets the entry, so a check after an upsert finds every removal that
/// the upsert could have undone.
async fn ensure_still_enrolled(state: &AppState, node: &EnrolledNode) -> Result<(), ApiError> {
    if state.directory.has_node(&node.team_id, &node.name).await? {
        return Ok(());
    }
    state.registry.remove(&node.team_id, &node.name);
    Err(ApiError::Unauthenticated)
}

#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id))]
async fn nodes(
    State(state): State<Arc<AppState>>,
    caller: Caller,
) -> Result<Json<Vec<NodeHealth>>, ApiError> {
    Ok(Json(nodes_with_sessions(&state, &caller.store).await?))
}

/// The store's team's enrolled nodes, each with its liveness, version and
/// update status from the registry and the count of the team's sessions on
/// it that have not stopped. An enrolled node that is down still shows, so
/// an administrator can remove it.
async fn nodes_with_sessions(
    state: &AppState,
    store: &TeamStore,
) -> Result<Vec<NodeHealth>, ApiError> {
    let team_id = store.team_id();
    let enrolled = state.directory.team_nodes(team_id).await?;
    let sessions = store.list_work_sessions().await?;
    let mut polled: HashMap<String, NodeHealth> = state
        .registry
        .list(team_id, SystemTime::now())
        .into_iter()
        .map(|node| (node.name.clone(), node))
        .collect();
    let nodes = enrolled
        .into_iter()
        .map(|enrolled| {
            let mut node = polled
                .remove(&enrolled.name)
                .unwrap_or_else(|| NodeHealth::not_polled(enrolled.name));
            let live = sessions
                .iter()
                .filter(|session| {
                    session.node == node.name && session.state != SessionState::Stopped
                })
                .count();
            node.sessions = u32::try_from(live).unwrap_or(u32::MAX);
            node
        })
        .collect();
    Ok(nodes)
}

/// The node a new session runs on: the one the request names, which must be
/// one of the store's team's nodes and up, or else the team's least busy up
/// node. Another team's node is refused as a name that does not exist.
async fn node_for(
    state: &AppState,
    store: &TeamStore,
    req: &CreateSessionRequest,
) -> Result<String, ApiError> {
    match &req.node {
        Some(node) => {
            if !state.directory.has_node(store.team_id(), node).await? {
                return Err(ApiError::NodeNotFound { node: node.clone() });
            }
            if state
                .registry
                .node(store.team_id(), node, SystemTime::now())
                .is_none()
            {
                return Err(ApiError::NodeNotUp { node: node.clone() });
            }
            Ok(node.clone())
        }
        None if matches!(req.source, SessionSource::Dir { .. }) => Err(ApiError::FolderNeedsNode),
        None => least_busy(&nodes_with_sessions(state, store).await?)
            .map(|node| node.name.clone())
            .ok_or(ApiError::NoNodeAvailable),
    }
}

/// The identity providers in service, for the sign-in page. It needs no
/// sign-in.
#[instrument(skip_all)]
async fn auth_providers(State(state): State<Arc<AppState>>) -> Json<Vec<IdentityProviderSummary>> {
    Json(state.identity_providers.summaries())
}

/// One configured persona as the clients need it: the name for the dropdown
/// value, the description to show beside it, the model and permission its
/// sessions run with, whether it is the default, and the state of its
/// model's slot for the team.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PersonaSummary {
    pub name: String,
    pub description: String,
    pub model: String,
    pub permission: Permission,
    pub default: bool,
    pub state: SlotState,
}

/// The configured personas for the persona dropdowns, by name, with the
/// default persona marked. The personas are the operator's; the states are
/// the team's, so the route is a team route.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id))]
async fn personas(
    State(state): State<Arc<AppState>>,
    caller: Caller,
) -> Result<Json<Vec<PersonaSummary>>, ApiError> {
    let slot_states: HashMap<&str, SlotState> = state
        .loops
        .models
        .team_slots(&caller.store)
        .await?
        .into_iter()
        .map(|slot| (slot.name, slot.state))
        .collect();
    let default = state.default_persona.as_deref();
    let mut names: Vec<&String> = state.personas.keys().collect();
    names.sort();
    Ok(Json(
        names
            .into_iter()
            .map(|name| {
                let persona = &state.personas[name];
                PersonaSummary {
                    name: name.clone(),
                    description: persona.description.clone(),
                    model: persona.model.clone(),
                    permission: persona.permission,
                    default: Some(name.as_str()) == default,
                    // Boot refuses a persona whose model is not a slot.
                    state: slot_states
                        .get(persona.model.as_str())
                        .copied()
                        .unwrap_or(SlotState::NotSetUp),
                }
            })
            .collect(),
    ))
}

async fn session_views(store: &TeamStore) -> Result<Vec<SessionView>, ApiError> {
    let sessions = store.list_work_sessions().await?;
    let mut views = Vec::with_capacity(sessions.len());
    for session in sessions {
        views.push(session_view(store, session).await?);
    }
    Ok(views)
}

/// Every session with its overview and its status, ready to draw.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id))]
async fn sessions(
    State(state): State<Arc<AppState>>,
    caller: Caller,
) -> Result<Json<Vec<SessionWithStatus>>, ApiError> {
    let views = session_views(&caller.store).await?;
    let questions = root_questions(&caller.store, &views).await?;
    Ok(Json(sessions_with_status(
        views,
        state.default_persona.as_deref(),
        &questions,
    )))
}

/// The query of `GET /api/v1/teams/{team}/trees`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct TreesQuery {
    /// Text the summary or prompt of any session of a tree contains,
    /// ignoring case. Absent or blank lists every tree.
    #[serde(default)]
    q: Option<String>,
}

/// One card per session tree, newest first, as Work draws them.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id))]
async fn trees(
    State(state): State<Arc<AppState>>,
    caller: Caller,
    ApiQuery(query): ApiQuery<TreesQuery>,
) -> Result<Json<Vec<TreeCard>>, ApiError> {
    let (views, cards) = cards_now(&state, &caller.store).await?;
    let query = query.q.unwrap_or_default();
    let matching_trees: HashSet<&str> = views
        .iter()
        .filter(|view| session_matches(&view.session, &query))
        .map(|view| view.session.owner_id.as_str())
        .collect();
    Ok(Json(
        cards
            .into_iter()
            .filter(|card| matching_trees.contains(card.root.id.as_str()))
            .collect(),
    ))
}

/// Every session with its overview, and one card per tree as of now.
async fn cards_now(
    state: &AppState,
    store: &TeamStore,
) -> Result<(Vec<SessionView>, Vec<TreeCard>), ApiError> {
    let views = session_views(store).await?;
    let questions = root_questions(store, &views).await?;
    let open_decisions = open_decisions_by_root(store.all_decisions().await?);
    let now = SystemTime::now();
    let nodes_up: HashSet<String> = state
        .registry
        .list(store.team_id(), now)
        .into_iter()
        .filter(|node| node.up)
        .map(|node| node.name)
        .collect();
    let cards = tree_cards(
        &views,
        state.default_persona.as_deref(),
        &questions,
        &open_decisions,
        &nodes_up,
        bosun_common::time::unix_ms(now),
        state.parked_after_days.saturating_mul(MS_PER_DAY),
    );
    Ok((views, cards))
}

const MS_PER_DAY: u64 = 24 * 60 * 60 * 1000;

/// How many of each tree's decisions need the reader, by root id, counted as
/// the tree's crew counts them.
fn open_decisions_by_root(decisions: Vec<Decision>) -> HashMap<String, usize> {
    let mut by_root: HashMap<String, Vec<Decision>> = HashMap::new();
    for decision in decisions {
        by_root
            .entry(decision.root_id.clone())
            .or_default()
            .push(decision);
    }
    by_root
        .into_iter()
        .map(|(root, decisions)| (root, tree_decisions(decisions).need_you))
        .collect()
}

/// What `PUT /api/v1/teams/{team}/reader` answers.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub(crate) struct Reader {
    /// When the reader last left the Work list, in unix milliseconds.
    seen_at_ms: u64,
}

/// Records that the reader leaves the Work list now. The control plane's
/// clock sets the time, so every count `since` makes uses one clock.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id))]
async fn set_reader(caller: Caller) -> Result<Json<Reader>, ApiError> {
    let seen_at_ms = bosun_common::time::unix_ms(SystemTime::now());
    caller
        .store
        .set_reader_seen_at_ms(&caller.user_id, seen_at_ms)
        .await?;
    Ok(Json(Reader { seen_at_ms }))
}

/// What changed since the reader last left the Work list.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id))]
async fn reader_since(
    State(state): State<Arc<AppState>>,
    caller: Caller,
) -> Result<Json<SinceYouLeft>, ApiError> {
    let seen_at_ms = caller.store.reader_seen_at_ms(&caller.user_id).await?;
    let since = seen_at_ms.unwrap_or(0);
    let cost = caller.store.cost_since_ms(since).await?;
    let decisions_alone = caller.store.decisions_alone_since_ms(since).await?;
    let (_, cards) = cards_now(&state, &caller.store).await?;
    Ok(Json(since_you_left(
        &cards,
        seen_at_ms,
        cost,
        decisions_alone,
        state.parked_after_days,
    )))
}

/// The decisions of the tree session `id` belongs to, newest first, with
/// their counts.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, session_id = %id))]
async fn session_decisions(
    caller: Caller,
    ApiPath(IdPath { id }): ApiPath<IdPath<String>>,
) -> Result<Json<TreeDecisions>, ApiError> {
    let Some(session) = caller.store.get_session(&id).await? else {
        return Err(ApiError::SessionNotFound { id });
    };
    Ok(Json(tree_decisions(
        caller.store.tree_decisions(&session.owner_id).await?,
    )))
}

/// The body of `PATCH /api/v1/teams/{team}/decisions/{id}`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct UpdateDecisionRequest {
    /// The state the reader moves the decision to. Only `kept` is taken
    /// here: a change goes through `POST /api/v1/teams/{team}/decisions/{id}/change`,
    /// which also tells the root what to change.
    state: DecisionState,
}

/// The reader keeps a decision.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, decision_id = id))]
async fn update_decision(
    caller: Caller,
    ApiPath(IdPath { id }): ApiPath<IdPath<i64>>,
    ApiJson(req): ApiJson<UpdateDecisionRequest>,
) -> Result<Json<Decision>, ApiError> {
    if req.state != DecisionState::Kept {
        let Some(decision) = caller.store.get_decision(id).await? else {
            return Err(ApiError::DecisionNotFound { id });
        };
        return Err(ApiError::DecisionStateInvalid {
            id,
            from: decision.state,
            to: req.state,
        });
    }
    Ok(Json(keep_decision(&caller.store, id).await?))
}

/// The body of `POST /api/v1/teams/{team}/decisions/{id}/change`.
#[derive(Deserialize, JsonSchema)]
pub(crate) struct ChangeDecisionRequest {
    /// What the root should do instead.
    instruction: String,
}

// Lengths, not text, so a log line cannot hold what the reader wrote.
impl fmt::Debug for ChangeDecisionRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChangeDecisionRequest")
            .field("instruction_len", &self.instruction.len())
            .finish()
    }
}

/// The reader changes a decision: it becomes `changed`, and the tree's root
/// receives the instruction with the decision named and the decision's chat,
/// which ends.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, decision_id = id))]
async fn change_decision(
    State(state): State<Arc<AppState>>,
    caller: Caller,
    ApiPath(IdPath { id }): ApiPath<IdPath<i64>>,
    ApiJson(req): ApiJson<ChangeDecisionRequest>,
) -> Result<Json<Decision>, ApiError> {
    let instruction = req.instruction.trim();
    if instruction.is_empty() {
        return Err(ApiError::MessageEmpty);
    }
    // The chat's loop stops only once the change is written: stopping it
    // first would leave an open chat with no loop when the change is refused.
    match caller.store.change_decision(id, instruction).await? {
        DecisionStateChange::Changed(decision) => {
            info!(decision_id = id, "the reader changed a decision");
            state
                .loops
                .send(&caller.team_id, &decision.root_id, LoopEvent::UserMessage);
            if let Some(chat_id) = &decision.chat_session_id {
                state.loops.stop(&caller.team_id, chat_id);
                // The change is written, so a failure here leaves the node's
                // executor running, not the change undone.
                match caller.store.get_session(chat_id).await {
                    Ok(Some(chat)) => enqueue_stop(&state, &caller.team_id, &chat.node, chat_id),
                    Ok(None) => {}
                    Err(error) => warn!(
                        session_id = %chat_id,
                        error = %error.display_chain(),
                        "failed to read the ended chat to stop its executor"
                    ),
                }
            }
            Ok(Json(decision))
        }
        DecisionStateChange::Refused { from } => Err(ApiError::DecisionStateInvalid {
            id,
            from,
            to: DecisionState::Changed,
        }),
        DecisionStateChange::NotFound => Err(ApiError::DecisionNotFound { id }),
    }
}

/// The body of `POST /api/v1/teams/{team}/decisions/{id}/messages`.
#[derive(Deserialize, JsonSchema)]
pub(crate) struct DecisionMessageRequest {
    content: String,
}

// Lengths, not text, so a log line cannot hold what the reader wrote.
impl fmt::Debug for DecisionMessageRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecisionMessageRequest")
            .field("content_len", &self.content.len())
            .finish()
    }
}

/// The reader writes in the chat about a decision. The first message opens
/// the chat; every message wakes it. The decision's state stays.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, decision_id = id))]
async fn decision_message(
    State(state): State<Arc<AppState>>,
    caller: Caller,
    ApiPath(IdPath { id }): ApiPath<IdPath<i64>>,
    ApiJson(req): ApiJson<DecisionMessageRequest>,
) -> Result<Json<Decision>, ApiError> {
    let content = req.content.trim();
    if content.is_empty() {
        return Err(ApiError::MessageEmpty);
    }
    let Some(decision) = caller.store.get_decision(id).await? else {
        return Err(ApiError::DecisionNotFound { id });
    };
    if decision.state == DecisionState::Changed {
        return Err(ApiError::DecisionChanged { id });
    }
    match &decision.chat_session_id {
        Some(chat_id) => {
            message_root(&state, &caller.store, chat_id, content.to_string()).await?;
            Ok(Json(decision))
        }
        None => Ok(Json(
            open_decision_chat(&state, &caller.store, &caller.user_id, id, content).await?,
        )),
    }
}

/// Opens the chat about decision `id` with the reader's first message: a
/// read-only session of its own, on the node and in the working copy of the
/// session that made the decision, with that session's thread up to the
/// decision. It is no tree's member and no tree of its own in Work: it
/// belongs to the decision, which names it. `created_by` is the user who
/// opens it.
async fn open_decision_chat(
    state: &Arc<AppState>,
    store: &TeamStore,
    created_by: &str,
    id: i64,
    content: &str,
) -> Result<Decision, ApiError> {
    let Some(source) = store.decision_chat_source(id).await? else {
        return Err(ApiError::DecisionNotFound { id });
    };
    let maker = source.maker;
    if !state.loops.models.contains(&maker.model) {
        return Err(ApiError::ChatModelNotConfigured {
            id,
            model: maker.model.clone(),
        });
    }
    state.check_model_ready(store, &maker.model).await?;
    if state
        .registry
        .node(store.team_id(), &maker.node, SystemTime::now())
        .is_none()
    {
        return Err(ApiError::NodeNotUp {
            node: maker.node.clone(),
        });
    }

    let chat_id = uuid::Uuid::new_v4().to_string();
    // The chat reads the maker's working copy as it is now; its executor is
    // read-only, so it changes nothing there.
    let command = NodeCommand::Start {
        id: state.commands.next_id(),
        session_id: chat_id.clone(),
        dir: Some(PathBuf::from(&maker.dir)),
        permission: Permission::ReadOnly,
    };
    let started = enqueue_and_await(state, store.team_id(), &maker.node, command)
        .await
        .and_then(|result| match result {
            CommandResult::Session { session, .. } => Ok(session),
            CommandResult::Error { message, .. } => Err(ApiError::NodeRejected {
                node: maker.node.clone(),
                detail: message,
            }),
            _ => Err(ApiError::Internal(anyhow::anyhow!(
                "node answered start with a non-session result"
            ))),
        })
        .and_then(|session| {
            session
                .dir
                .map(|dir| dir.display().to_string())
                .ok_or_else(|| {
                    ApiError::Internal(anyhow::anyhow!(
                        "node did not report a directory for the decision's chat"
                    ))
                })
        });
    let dir = match started {
        Ok(dir) => dir,
        Err(error) => {
            // A node that timed out or answered badly may still run the
            // executor.
            enqueue_stop(state, store.team_id(), &maker.node, &chat_id);
            return Err(error);
        }
    };
    let chat = Session {
        id: chat_id.clone(),
        node: maker.node.clone(),
        repo_url: maker.repo_url.clone(),
        git_ref: maker.git_ref.clone(),
        dir,
        model: maker.model.clone(),
        persona: maker.persona.clone(),
        parent_id: None,
        owner_id: chat_id.clone(),
        permission: Permission::ReadOnly,
        allowed_tools: decision_chat_tools(&maker.allowed_tools),
        mcp_servers: String::new(),
        state: SessionState::Creating,
        interrupt_cause: None,
        created_at_secs: now_secs(),
        prompt: None,
        summary: None,
    };
    let opened = store
        .open_decision_chat(id, &chat, created_by, &source.window, content)
        .await;
    if let Ok(DecisionChatOpen::Opened(decision)) = opened {
        state
            .loops
            .start(&chat.id, store.clone(), state.tunnels.clone(), &chat.model);
        state.loops.wake(store.team_id(), &chat.id);
        info!(
            decision_id = id,
            session_id = %chat.id,
            maker = %maker.id,
            messages = source.window.len(),
            "the reader opened a chat about a decision"
        );
        return Ok(decision);
    }
    // The executor is up on the node for a chat that does not exist.
    enqueue_stop(state, store.team_id(), &chat.node, &chat.id);
    match opened? {
        DecisionChatOpen::Opened(_) => unreachable!("handled above"),
        // Another first message opened the chat while this one waited for the
        // node.
        DecisionChatOpen::Exists { chat_id } => {
            message_root(state, store, &chat_id, content.to_string()).await?;
            store
                .get_decision(id)
                .await?
                .ok_or(ApiError::DecisionNotFound { id })
        }
        DecisionChatOpen::Changed => Err(ApiError::DecisionChanged { id }),
        DecisionChatOpen::NotFound => Err(ApiError::DecisionNotFound { id }),
    }
}

/// Asks `node` to stop the executor of session `id`, without waiting for the
/// answer.
fn enqueue_stop(state: &AppState, team_id: &TeamId, node: &str, id: &str) {
    state.commands.enqueue(
        team_id,
        node,
        NodeCommand::Stop {
            id: state.commands.next_id(),
            session_id: id.to_string(),
        },
        None,
    );
}

async fn keep_decision(store: &TeamStore, id: i64) -> Result<Decision, ApiError> {
    let to = DecisionState::Kept;
    match store.set_decision_state(id, to).await? {
        DecisionStateChange::Changed(decision) => {
            info!(decision_id = id, "the reader kept a decision");
            Ok(decision)
        }
        DecisionStateChange::Refused { from } => {
            Err(ApiError::DecisionStateInvalid { id, from, to })
        }
        DecisionStateChange::NotFound => Err(ApiError::DecisionNotFound { id }),
    }
}

/// Appends the reader's `text` to root `root_id`'s thread and wakes its loop,
/// as a message the reader sends the root.
pub(crate) async fn message_root(
    state: &AppState,
    store: &TeamStore,
    root_id: &str,
    text: String,
) -> Result<(), ApiError> {
    store
        .append_message(root_id, Role::User, &Block::Text { text })
        .await?;
    // A user message resumes an interrupted owner: it is the user acting, so
    // the wake must reach the loop even while the owner's own interrupt holds.
    state
        .loops
        .send(store.team_id(), root_id, LoopEvent::UserMessage);
    Ok(())
}

/// The open question of each root in `views` that asks the reader, by root
/// id.
async fn root_questions(
    store: &TeamStore,
    views: &[SessionView],
) -> Result<HashMap<String, RootQuestion>, ApiError> {
    let mut questions = HashMap::new();
    for view in views {
        let root = &view.session.id;
        if view.session.parent_id.is_some() || !view.overview.asking {
            continue;
        }
        if let Some(question) = crate::push::question(store, root).await? {
            questions.insert(root.clone(), question);
        }
    }
    Ok(questions)
}

/// A session with its overview. A session removed between the list and its
/// overview is served with an empty one rather than failing the whole list.
pub(crate) async fn session_view(
    store: &TeamStore,
    session: Session,
) -> Result<SessionView, ApiError> {
    let overview = match store.session_overview(&session.id).await {
        Ok(overview) => overview,
        Err(StoreError::SessionNotFound { .. }) => SessionOverview::default(),
        Err(error) => return Err(error.into()),
    };
    Ok(SessionView { session, overview })
}

#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, session_id = %id))]
async fn session_detail(
    caller: Caller,
    ApiPath(IdPath { id }): ApiPath<IdPath<String>>,
) -> Result<Json<SessionView>, ApiError> {
    let session = caller
        .store
        .get_session(&id)
        .await?
        .ok_or_else(|| ApiError::SessionNotFound { id: id.clone() })?;
    Ok(Json(session_view(&caller.store, session).await?))
}

/// One session's recorded model calls, oldest first, with their aggregates.
/// Token and cost fields are summed with None counted as zero.
#[derive(Serialize, JsonSchema)]
pub struct ModelCallSummary {
    pub calls: Vec<ModelCall>,
    pub total_input_tokens: u64,
    /// How many of `total_input_tokens` the provider read from its prompt
    /// cache, over the calls that reported it.
    pub total_cached_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_cost: f64,
    /// How many calls have no cost, because their team model has no prices.
    pub unknown_cost_calls: u64,
    pub completion_calls: u64,
    pub compaction_calls: u64,
}

#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, session_id = %id))]
async fn session_model_calls(
    caller: Caller,
    ApiPath(IdPath { id }): ApiPath<IdPath<String>>,
) -> Result<Json<ModelCallSummary>, ApiError> {
    if caller.store.get_session(&id).await?.is_none() {
        return Err(ApiError::SessionNotFound { id });
    }
    let calls = caller.store.model_calls(&id).await?;
    Ok(Json(ModelCallSummary {
        total_input_tokens: calls
            .iter()
            .map(|call| call.input_tokens.unwrap_or(0))
            .sum(),
        total_cached_input_tokens: calls
            .iter()
            .map(|call| call.cached_input_tokens.unwrap_or(0))
            .sum(),
        total_output_tokens: calls
            .iter()
            .map(|call| call.output_tokens.unwrap_or(0))
            .sum(),
        total_cost: calls.iter().map(|call| call.cost.unwrap_or(0.0)).sum(),
        unknown_cost_calls: calls.iter().filter(|call| call.cost.is_none()).count() as u64,
        completion_calls: calls
            .iter()
            .filter(|call| call.kind == "completion")
            .count() as u64,
        compaction_calls: calls
            .iter()
            .filter(|call| call.kind == "compaction")
            .count() as u64,
        calls,
    }))
}

/// Creates a root session: the node clones the repository or opens the
/// directory the source names, and the session's loop starts there.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id))]
async fn create_session(
    State(state): State<Arc<AppState>>,
    caller: Caller,
    ApiJson(req): ApiJson<CreateSessionRequest>,
) -> Result<Json<Session>, ApiError> {
    let node = node_for(&state, &caller.store, &req).await?;
    // Resolve the persona before the node does any work, so an unconfigured
    // persona rejects without leaving a cloned dir, executor, or tunnel
    // behind. The MCP selection resolves before the node sees a command too,
    // so a bad server name also fails cleanly.
    let (persona, config) = state.resolve_persona(&req.persona)?;
    state
        .check_model_ready(&caller.store, &config.model)
        .await?;
    let mcp_servers = resolve_mcp_servers(&caller.store, &req.mcp_servers).await?;
    let session_id = uuid::Uuid::new_v4().to_string();

    let command = match &req.source {
        SessionSource::Clone { repo_url, git_ref } => NodeCommand::Clone {
            id: state.commands.next_id(),
            session_id: session_id.clone(),
            repo_url: repo_url.clone(),
            git_ref: git_ref.clone(),
            permission: config.permission,
        },
        SessionSource::Dir { path } => NodeCommand::Dev {
            id: state.commands.next_id(),
            session_id: session_id.clone(),
            dir: path.clone(),
            permission: config.permission,
        },
    };
    let node_session = enqueue_and_await(&state, &caller.team_id, &node, command)
        .await
        .and_then(|result| match result {
            CommandResult::Session { session, .. } => Ok(session),
            CommandResult::Error { message, .. } => Err(ApiError::NodeRejected {
                node: node.clone(),
                detail: message,
            }),
            _ => Err(ApiError::Internal(anyhow::anyhow!(
                "node answered a session command with a non-session result"
            ))),
        })?;

    let dir = node_session
        .dir
        .map(|dir| dir.display().to_string())
        .ok_or_else(|| {
            ApiError::Internal(anyhow::anyhow!(
                "node did not report a directory for the new session"
            ))
        })?;
    let session = Session {
        id: session_id.clone(),
        node: node.clone(),
        repo_url: node_session.repo_url.clone(),
        git_ref: node_session.git_ref.clone(),
        dir,
        model: config.model.clone(),
        persona: Some(persona),
        parent_id: None,
        owner_id: session_id,
        permission: config.permission,
        allowed_tools: config.allowed_tools.clone(),
        mcp_servers,
        state: SessionState::Creating,
        interrupt_cause: None,
        created_at_secs: now_secs(),
        prompt: req.prompt.clone(),
        summary: None,
    };
    start_session(&state, &caller.store, &caller.user_id, &session).await?;

    let session = caller
        .store
        .get_session(&session.id)
        .await?
        .expect("the session was just created");
    info!(session_id = %session.id, node = %node, dir = %session.dir, "session created");
    Ok(Json(session))
}

/// Forks a session's conversation into a new root session: a fresh clone of the
/// original's recorded repository and ref on the same node, the original's
/// persona, model, MCP selection and permission, and a copy of its active
/// thread up to now as the fork's own. The original is not written to and keeps
/// no note of it; the fork waits for the user, like any session created without
/// a prompt.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, session_id = %id))]
async fn fork(
    State(state): State<Arc<AppState>>,
    caller: Caller,
    ApiPath(IdPath { id }): ApiPath<IdPath<String>>,
) -> Result<Json<Session>, ApiError> {
    // The row and the window come from one read, and the fork copies exactly
    // those rows: the clone below can take seconds, and the original can run a
    // turn in them.
    let source = caller
        .store
        .fork_source(&id)
        .await?
        .ok_or_else(|| ApiError::SessionNotFound { id: id.clone() })?;
    let original = source.session;
    if original.parent_id.is_some() {
        return Err(ApiError::ChildNotForkable { id });
    }
    if original.state != SessionState::WaitingForInput {
        return Err(ApiError::NotForkable {
            id,
            state: original.state.as_str().to_string(),
        });
    }
    let Some(repo_url) = original.repo_url.clone() else {
        return Err(ApiError::NoRepositoryToFork { id });
    };
    if !state.loops.models.contains(&original.model) {
        return Err(ApiError::ForkModelNotConfigured {
            id: id.clone(),
            model: original.model.clone(),
        });
    }
    state
        .check_model_ready(&caller.store, &original.model)
        .await?;
    if state
        .registry
        .node(&caller.team_id, &original.node, SystemTime::now())
        .is_none()
    {
        return Err(ApiError::NodeNotUp {
            node: original.node.clone(),
        });
    }

    let fork_id = uuid::Uuid::new_v4().to_string();
    // The fork gets its own working copy: a clone of what the original recorded,
    // on the node the original runs on. Two sessions editing one directory would
    // collide, and a clone is what every other session starts from.
    let command = NodeCommand::Clone {
        id: state.commands.next_id(),
        session_id: fork_id.clone(),
        repo_url,
        git_ref: original.git_ref.clone(),
        permission: original.permission,
    };
    let node_session = enqueue_and_await(&state, &caller.team_id, &original.node, command)
        .await
        .and_then(|result| match result {
            CommandResult::Session { session, .. } => Ok(session),
            CommandResult::Error { message, .. } => Err(ApiError::NodeRejected {
                node: original.node.clone(),
                detail: message,
            }),
            _ => Err(ApiError::Internal(anyhow::anyhow!(
                "node answered clone with a non-session result"
            ))),
        })?;
    let dir = node_session
        .dir
        .map(|dir| dir.display().to_string())
        .ok_or_else(|| {
            ApiError::Internal(anyhow::anyhow!(
                "node did not report a directory for the forked session"
            ))
        })?;

    let fork = Session {
        id: fork_id.clone(),
        node: original.node.clone(),
        repo_url: node_session.repo_url.clone(),
        git_ref: node_session.git_ref.clone(),
        dir,
        model: original.model.clone(),
        persona: original.persona.clone(),
        parent_id: None,
        owner_id: fork_id.clone(),
        permission: original.permission,
        allowed_tools: original.allowed_tools.clone(),
        mcp_servers: original.mcp_servers.clone(),
        state: SessionState::Creating,
        interrupt_cause: None,
        created_at_secs: now_secs(),
        prompt: None,
        summary: None,
    };
    let copied = match caller
        .store
        .fork_session(&fork, &caller.user_id, &id, &source.window)
        .await
    {
        Ok(copied) => copied,
        Err(error) => {
            // The clone is already on the node. Leaving it keeps a working copy,
            // a persisted session and a boot restore for a fork that does not
            // exist, and every retry that loses the same race leaks another.
            state.commands.enqueue(
                &caller.team_id,
                &original.node,
                NodeCommand::Stop {
                    id: state.commands.next_id(),
                    session_id: fork.id.clone(),
                },
                None,
            );
            return Err(error.into());
        }
    };

    state.loops.start(
        &fork.id,
        caller.store.clone(),
        state.tunnels.clone(),
        &fork.model,
    );
    // A fork carries no prompt: it waits for the user to take it somewhere,
    // exactly as a session created without one does.
    caller
        .store
        .set_state(&fork.id, SessionState::WaitingForInput)
        .await?;

    let stored = caller
        .store
        .get_session(&fork.id)
        .await?
        .expect("the fork was just created");
    info!(
        session_id = %fork.id,
        original = %id,
        messages = copied,
        node = %fork.node,
        "session forked"
    );
    Ok(Json(stored))
}

/// The reason recorded on a clear the reader asked for from the pane. The
/// `clear_context` tool takes its reason from the model; the reader's clear
/// has none to take, and the marker still has to say why the thread breaks.
const READER_CLEAR_REASON: &str = "the reader started fresh";

/// Clears a session's context for its reader: the marker row and the archive
/// cut at it, and no instructions row, so the session waits for the reader's
/// next message and starts the new thread from it. Nothing is appended and no
/// wake is sent — the session keeps its state, and its next turn reads the
/// fresh window. Any session may be cleared: a child's context is its own.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, session_id = %id))]
async fn clear(
    caller: Caller,
    ApiPath(IdPath { id }): ApiPath<IdPath<String>>,
) -> Result<StatusCode, ApiError> {
    let Some(session) = caller.store.get_session(&id).await? else {
        return Err(ApiError::SessionNotFound { id });
    };
    match session.state {
        // The loop holds the window a running session reads, and it writes the
        // turn's own rows back after a clear; a clear from outside the turn
        // would race it.
        SessionState::Running => {
            return Err(ApiError::SessionRunning { id });
        }
        // A session being created has no thread to read yet.
        SessionState::Creating => {
            return Err(ApiError::SessionCreating { id });
        }
        _ => {}
    }
    // A question the session raised lives in the rows the cut archives, while
    // the `pending_asks` binding survives: the question would leave the model's
    // window and the next `ask` would still be refused.
    if caller.store.get_pending_ask(&id).await?.is_some() {
        return Err(ApiError::QuestionPending { id });
    }
    caller
        .store
        .clear_context_by_reader(&id, READER_CLEAR_REASON)
        .await?;
    info!(session_id = %id, "the reader cleared the context");
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct DirsQuery {
    path: Option<PathBuf>,
}

#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, node = %node))]
async fn dirs(
    State(state): State<Arc<AppState>>,
    caller: Caller,
    ApiPath(NamePath { name: node }): ApiPath<NamePath>,
    ApiQuery(query): ApiQuery<DirsQuery>,
) -> Result<Json<DirListing>, ApiError> {
    if state
        .registry
        .node(&caller.team_id, &node, SystemTime::now())
        .is_none()
    {
        return Err(ApiError::NodeNotUp { node });
    }

    let command = NodeCommand::Dirs {
        id: state.commands.next_id(),
        path: query.path,
    };
    let listing = enqueue_and_await(&state, &caller.team_id, &node, command)
        .await
        .and_then(|result| match result {
            CommandResult::Dirs { listing, .. } => Ok(listing),
            CommandResult::Error { message, .. } => Err(ApiError::NodeRejected {
                node,
                detail: message,
            }),
            _ => Err(ApiError::Internal(anyhow::anyhow!(
                "node answered dirs with a non-listing result"
            ))),
        })?;
    Ok(Json(listing))
}

/// Queues an `Update` command for a node, carrying the control plane's
/// version. The command is fire-and-forget: a successful update restarts the
/// node, so its result never arrives; the node reports the outcome through
/// its poll's update status instead.
///
/// The version handshake and the `Update` command ship in the same release,
/// so a node that reports a parsable version understands the command. A node
/// with no version or an unparsable one predates the handshake and cannot
/// parse an `Update` command at all: enqueuing one would wedge it, because
/// every poll returns the same command and every parse fails. Those nodes
/// must be upgraded out of band.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, node = %name))]
async fn node_update(
    State(state): State<Arc<AppState>>,
    caller: Caller,
    ApiPath(NamePath { name }): ApiPath<NamePath>,
    ApiJson(req): ApiJson<NodeUpdateRequest>,
) -> Result<StatusCode, ApiError> {
    let Some(node) = state
        .registry
        .node(&caller.team_id, &name, SystemTime::now())
    else {
        return Err(ApiError::NodeNotUp { node: name.clone() });
    };
    if !parses_as_semver(&node.version) {
        return Err(ApiError::NodePredatesAutoUpdate { node: name.clone() });
    }
    state.commands.enqueue(
        &caller.team_id,
        &name,
        NodeCommand::Update {
            id: state.commands.next_id(),
            version: bosun_common::version::VERSION.to_string(),
            force: req.force,
        },
        None,
    );
    info!(node = %name, force = req.force, "update command queued");
    Ok(StatusCode::ACCEPTED)
}

/// Whether a version string parses as semver. Old nodes report an empty
/// version, and anything unparsable predates the version handshake.
fn parses_as_semver(version: &str) -> bool {
    bosun_common::version::compare(version, version).is_some()
}

/// Refuses a user action aimed at a child session: children are watch-only,
/// and messages, interrupts, permission changes and persona switches reach
/// only the tree owner. A stop is not refused: stopping a child cascades
/// its subtree.
fn ensure_root(session: &Session) -> Result<(), ApiError> {
    if session.parent_id.is_some() {
        return Err(ApiError::ChildIsWatchOnly {
            id: session.id.clone(),
        });
    }
    Ok(())
}

/// The sessions `top` covers — itself first, then every session below it —
/// in breadth-first order. `top` need not be a tree root: `stop` calls it
/// with a child id to cascade that child's subtree.
async fn subtree_sessions(store: &TeamStore, top: &str) -> Result<Vec<Session>, ApiError> {
    let mut subtree =
        vec![
            store
                .get_session(top)
                .await?
                .ok_or_else(|| ApiError::SessionNotFound {
                    id: top.to_string(),
                })?,
        ];
    let mut index = 0;
    while index < subtree.len() {
        let mut children = store.child_sessions(&subtree[index].id).await?;
        subtree.append(&mut children);
        index += 1;
    }
    Ok(subtree)
}

/// Stops a session and every session below it in its tree. A stop on the
/// owner cascades to the whole tree; on a child it cascades that child's
/// subtree. Each stopped session's executor is torn down on its node and its
/// loop task is dropped, and its rows are removed, so a stopped subtree is
/// gone — completed children keep no executor behind (S4's note). The node's
/// tunnel stays: it carries the node's other sessions, and only the node
/// tears it down. Teardown runs leaves-first so the topmost row disappears
/// last.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, session_id = %id))]
async fn stop_session(
    State(state): State<Arc<AppState>>,
    caller: Caller,
    ApiPath(IdPath { id }): ApiPath<IdPath<String>>,
) -> Result<StatusCode, ApiError> {
    let subtree = match subtree_sessions(&caller.store, &id).await {
        Ok(subtree) => subtree,
        Err(ApiError::SessionNotFound { .. }) => return Ok(StatusCode::NO_CONTENT),
        Err(error) => return Err(error),
    };

    for session in subtree.iter().rev() {
        if state
            .registry
            .node(&caller.team_id, &session.node, SystemTime::now())
            .is_some()
        {
            let command = NodeCommand::Stop {
                id: state.commands.next_id(),
                session_id: session.id.clone(),
            };
            enqueue_and_await(&state, &caller.team_id, &session.node, command)
                .await
                .and_then(|result| match result {
                    CommandResult::Stop { .. } => Ok(()),
                    CommandResult::Error { message, .. } => Err(ApiError::NodeRejected {
                        node: session.node.clone(),
                        detail: message,
                    }),
                    _ => Err(ApiError::Internal(anyhow::anyhow!(
                        "node answered stop with a non-stop result"
                    ))),
                })?;
        } else {
            // The node is down: still enqueue the stop so it runs on the
            // node's next poll. Without it a restarted node would keep this
            // session's executor alive while the control plane forgets the
            // session, and nothing would ever stop it.
            let (reply, _reply_rx) = oneshot::channel();
            state.commands.enqueue(
                &caller.team_id,
                &session.node,
                NodeCommand::Stop {
                    id: state.commands.next_id(),
                    session_id: session.id.clone(),
                },
                Some(reply),
            );
        }
    }

    for session in subtree.iter().rev() {
        state.loops.stop(&caller.team_id, &session.id);
        // The chats about the session's decisions go with the decisions,
        // including a chat the reader opened during the stops above.
        for chat_id in caller.store.remove_session(&session.id).await? {
            state.loops.stop(&caller.team_id, &chat_id);
            if let Some(chat) = caller.store.get_session(&chat_id).await? {
                enqueue_stop(&state, &caller.team_id, &chat.node, &chat_id);
            }
            caller.store.remove_session(&chat_id).await?;
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

// Skill-repo management: the store is the source of truth for the repo list,
// and the GitHub client fetches and indexes a repo when it is added or
// updated. A fetch failure becomes an ApiError through From<SkillsFetchError>
// and is recorded on the repo row by fetch_and_index, so the pane can show it.
// The repo path param carries `owner/name` percent-encoded (`%2F`) and is
// decoded by the Path extractor.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id))]
async fn skill_repos(caller: Caller) -> Result<Json<Vec<SkillRepo>>, ApiError> {
    Ok(Json(caller.store.list_skill_repos().await?))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct AddSkillRepoRequest {
    repo: String,

    /// The branch, tag, or sha to track; the host's default branch when
    /// absent.
    #[serde(default)]
    r#ref: Option<String>,
}

#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id))]
async fn add_skill_repo(
    State(state): State<Arc<AppState>>,
    caller: Caller,
    ApiJson(req): ApiJson<AddSkillRepoRequest>,
) -> Result<Json<SkillRepo>, ApiError> {
    caller
        .store
        .insert_skill_repo(&req.repo, "github.com", req.r#ref.as_deref())
        .await?;
    let _ = fetch_and_index(
        &state.github,
        &caller.store,
        &req.repo,
        req.r#ref.as_deref(),
    )
    .await?;
    Ok(Json(skill_repo_row(&caller.store, &req.repo).await?))
}

#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, repo = %repo))]
async fn update_skill_repo(
    State(state): State<Arc<AppState>>,
    caller: Caller,
    ApiPath(RepoPath { repo }): ApiPath<RepoPath>,
) -> Result<Json<SkillRepo>, ApiError> {
    let row = skill_repo_row(&caller.store, &repo).await?;
    let _ = fetch_and_index(&state.github, &caller.store, &repo, row.r#ref.as_deref()).await?;
    Ok(Json(skill_repo_row(&caller.store, &repo).await?))
}

/// The fields `PATCH /api/v1/teams/{team}/skills/repos/{repo}` changes. A field left out
/// keeps its stored value.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct PatchSkillRepoRequest {
    #[serde(default)]
    enabled: Option<bool>,
}

#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, repo = %repo))]
async fn patch_skill_repo(
    caller: Caller,
    ApiPath(RepoPath { repo }): ApiPath<RepoPath>,
    ApiJson(req): ApiJson<PatchSkillRepoRequest>,
) -> Result<StatusCode, ApiError> {
    skill_repo_row(&caller.store, &repo).await?;
    if let Some(enabled) = req.enabled {
        caller.store.set_skill_repo_enabled(&repo, enabled).await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, repo = %repo))]
async fn remove_skill_repo(
    caller: Caller,
    ApiPath(RepoPath { repo }): ApiPath<RepoPath>,
) -> Result<StatusCode, ApiError> {
    caller.store.remove_skill_repo(&repo).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// One stored skill repo row, or a 404 when the repo is not tracked. The
/// update route reads the stored ref through this, so an unknown repo never
/// reaches the GitHub client.
async fn skill_repo_row(store: &TeamStore, repo: &str) -> Result<SkillRepo, ApiError> {
    let row = store
        .get_skill_repo(repo)
        .await?
        .ok_or_else(|| ApiError::RepoNotFound {
            repo: repo.to_string(),
        })?;
    Ok(row)
}

// MCP server registry management: the store is the source of truth for the
// server list, and the web pane is the only management surface. Routes mirror
// the skill-repo ones. A row change also drives the connection manager: a
// server that is added, edited, enabled, or authorized connects now, and a
// server that is disabled or deleted is stopped. The manager owns
// `last_error` and the connections themselves.
// The name path param is a plain server name percent-encoded by the client,
// decoded by the Path extractor exactly like the skill repo routes.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id))]
async fn secrets(caller: Caller) -> Result<Json<Vec<SecretInfo>>, ApiError> {
    Ok(Json(caller.store.list_secrets().await?))
}

/// The body of `PUT /api/v1/teams/{team}/secrets/{name}`.
#[derive(Deserialize, JsonSchema)]
pub(crate) struct SetSecretRequest {
    value: String,
}

// The value is never logged: the span records the name only.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, secret = %name))]
async fn set_secret(
    caller: Caller,
    ApiPath(NamePath { name }): ApiPath<NamePath>,
    ApiJson(req): ApiJson<SetSecretRequest>,
) -> Result<Json<SecretInfo>, ApiError> {
    if !secret_name_is_valid(&name) {
        return Err(ApiError::SecretNameInvalid { name });
    }
    if !secret_value_is_valid(&req.value) {
        return Err(ApiError::SecretValueInvalid);
    }
    let now = bosun_common::time::unix_secs(SystemTime::now());
    caller.store.set_secret(&name, &req.value, now).await?;
    let secret = caller
        .store
        .list_secrets()
        .await?
        .into_iter()
        .find(|secret| secret.name == name)
        .ok_or(ApiError::SecretNotFound { name })?;
    Ok(Json(secret))
}

#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, secret = %name))]
async fn remove_secret(
    caller: Caller,
    ApiPath(NamePath { name }): ApiPath<NamePath>,
) -> Result<StatusCode, ApiError> {
    caller.store.delete_secret(&name).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The longest provider key value, in bytes. Real keys are far shorter.
pub(crate) const MAX_PROVIDER_KEY_BYTES: usize = 4096;
/// The longest provider key label, in characters.
pub(crate) const MAX_PROVIDER_KEY_LABEL_CHARS: usize = 200;

/// The `{provider}` segment of a team route's path.
#[derive(Deserialize)]
pub(crate) struct ProviderPath {
    provider: String,
}

/// The answer of `GET /api/v1/teams/{team}/keys`.
#[derive(Serialize, JsonSchema)]
pub(crate) struct ProviderKeys {
    /// The providers of the configured models, in order: the providers a
    /// team needs a key for.
    providers: Vec<String>,
    /// The team's stored keys, by provider.
    keys: Vec<ProviderKeyInfo>,
}

#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id))]
async fn provider_keys(
    State(state): State<Arc<AppState>>,
    caller: Caller,
) -> Result<Json<ProviderKeys>, ApiError> {
    Ok(Json(ProviderKeys {
        providers: state
            .model_providers()
            .into_iter()
            .map(str::to_string)
            .collect(),
        keys: caller.store.list_provider_keys().await?,
    }))
}

/// The body of `PUT /api/v1/teams/{team}/keys/{provider}`.
#[derive(Deserialize, JsonSchema)]
pub(crate) struct SetProviderKeyRequest {
    label: String,
    value: String,
}

// The value is never logged: the span records the provider only.
#[instrument(skip_all, fields(team_id = %admin.team_id.as_str(), user_id = %admin.user_id, provider = %provider))]
async fn set_provider_key(
    State(state): State<Arc<AppState>>,
    Admin(admin): Admin,
    ApiPath(ProviderPath { provider }): ApiPath<ProviderPath>,
    ApiJson(req): ApiJson<SetProviderKeyRequest>,
) -> Result<Json<ProviderKeyInfo>, ApiError> {
    if !state.model_providers().contains(provider.as_str()) {
        return Err(ApiError::ProviderUnknown { provider });
    }
    if req.value.trim().is_empty()
        || req.value.len() > MAX_PROVIDER_KEY_BYTES
        || req.label.chars().count() > MAX_PROVIDER_KEY_LABEL_CHARS
    {
        return Err(ApiError::ProviderKeyInvalid);
    }
    let now = bosun_common::time::unix_secs(SystemTime::now());
    let key = admin
        .store
        .set_provider_key(&provider, &req.label, &req.value, &admin.user_id, now)
        .await?;
    Ok(Json(key))
}

// A key whose provider no configured model uses any more can still be
// removed, so this does not check the provider.
#[instrument(skip_all, fields(team_id = %admin.team_id.as_str(), user_id = %admin.user_id, provider = %provider))]
async fn remove_provider_key(
    Admin(admin): Admin,
    ApiPath(ProviderPath { provider }): ApiPath<ProviderPath>,
) -> Result<StatusCode, ApiError> {
    admin.store.delete_provider_key(&provider).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The longest model name a team model sends, in characters. Real names
/// are far shorter.
pub(crate) const MAX_MODEL_NAME_CHARS: usize = 200;

#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id))]
async fn connections(caller: Caller) -> Result<Json<Vec<ConnectionInfo>>, ApiError> {
    Ok(Json(caller.store.list_connections().await?))
}

/// The body of `PUT /api/v1/teams/{team}/connections/{name}`. A `key` left
/// out keeps the stored key.
#[derive(Deserialize, JsonSchema)]
pub(crate) struct SetConnectionRequest {
    /// One of the supported provider kinds, such as `openai`.
    kind: String,
    /// Empty for the kind's public API.
    base_url: String,
    label: String,
    #[serde(default)]
    key: Option<String>,
}

// The key and the base URL are never logged: the span records the name only.
#[instrument(skip_all, fields(team_id = %admin.team_id.as_str(), user_id = %admin.user_id, connection = %name))]
async fn set_connection(
    State(state): State<Arc<AppState>>,
    Admin(admin): Admin,
    ApiPath(NamePath { name }): ApiPath<NamePath>,
    ApiJson(req): ApiJson<SetConnectionRequest>,
) -> Result<Json<ConnectionInfo>, ApiError> {
    if !node_name_is_valid(&name) {
        return Err(ApiError::ConnectionNameInvalid { name });
    }
    if !SUPPORTED_PROVIDERS.contains(&req.kind.as_str()) {
        return Err(ApiError::ConnectionKindUnknown { kind: req.kind });
    }
    if req
        .key
        .as_deref()
        .is_some_and(|key| key.trim().is_empty() || key.len() > MAX_PROVIDER_KEY_BYTES)
        || req.label.chars().count() > MAX_PROVIDER_KEY_LABEL_CHARS
    {
        return Err(ApiError::ConnectionKeyInvalid);
    }
    // The store refuses this too; checking first saves a name lookup.
    if req.key.is_none() && admin.store.connection(&name).await?.is_none() {
        return Err(ApiError::ConnectionKeyMissing { name });
    }
    let base_url = checked_base_url(&req.base_url, state.loops.models.allow_private_urls()).await?;
    let now = bosun_common::time::unix_secs(SystemTime::now());
    let connection = admin
        .store
        .set_connection(
            &name,
            &ConnectionFields {
                kind: &req.kind,
                base_url: &base_url,
                label: &req.label,
                key: req.key.as_deref(),
            },
            &admin.user_id,
            now,
        )
        .await?;
    Ok(Json(connection))
}

/// `base_url` normalised, once it passes the form check and, unless private
/// URLs are allowed, resolves only to public addresses. Empty means the
/// kind's public API and needs no check.
async fn checked_base_url(base_url: &str, allow_private: bool) -> Result<String, ModelUrlRefused> {
    if base_url.is_empty() {
        return Ok(String::new());
    }
    let url = check_form(base_url, allow_private)?;
    if !allow_private {
        check_resolves_public(&url).await?;
    }
    Ok(url.into())
}

#[instrument(skip_all, fields(team_id = %admin.team_id.as_str(), user_id = %admin.user_id, connection = %name))]
async fn remove_connection(
    Admin(admin): Admin,
    ApiPath(NamePath { name }): ApiPath<NamePath>,
) -> Result<StatusCode, ApiError> {
    admin.store.delete_connection(&name).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The `{slot}` segment of a team route's path.
#[derive(Deserialize)]
pub(crate) struct SlotPath {
    slot: String,
}

/// One configured slot as a team has it, in the answer of
/// `GET /api/v1/teams/{team}/models`.
#[derive(Serialize, JsonSchema)]
pub(crate) struct TeamModelSlot {
    slot: String,
    description: String,
    /// Where the slot's calls go when the team maps nothing, if anywhere.
    default: Option<SlotDefault>,
    /// The team's mapping of the slot, if it has one.
    team_model: Option<TeamModelChoice>,
    state: SlotState,
}

/// The operator's default endpoint and model of a slot.
#[derive(Serialize, JsonSchema)]
pub(crate) struct SlotDefault {
    provider: String,
    name: String,
    /// None for the provider's public API.
    base_url: Option<String>,
}

/// A team's mapping of a slot. A price of None is unknown; a budget of None
/// comes from the slot's default.
#[derive(Serialize, JsonSchema)]
pub(crate) struct TeamModelChoice {
    connection: String,
    /// The model name sent to the connection's endpoint.
    model_name: String,
    price_input_per_mtok: Option<f64>,
    price_output_per_mtok: Option<f64>,
    max_output_tokens: Option<u32>,
    thinking_budget_tokens: Option<u32>,
}

impl From<TeamSlot<'_>> for TeamModelSlot {
    fn from(slot: TeamSlot<'_>) -> Self {
        TeamModelSlot {
            slot: slot.name.to_string(),
            description: slot.slot.description.clone(),
            default: slot.slot.default.as_ref().map(|default| SlotDefault {
                provider: default.provider.clone(),
                name: default.name.clone(),
                base_url: default.base_url.clone(),
            }),
            team_model: slot.team_model.map(|model| TeamModelChoice {
                connection: model.connection,
                model_name: model.model_name,
                price_input_per_mtok: model.price_input_per_mtok,
                price_output_per_mtok: model.price_output_per_mtok,
                max_output_tokens: model.max_output_tokens,
                thinking_budget_tokens: model.thinking_budget_tokens,
            }),
            state: slot.state,
        }
    }
}

#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id))]
async fn team_models(
    State(state): State<Arc<AppState>>,
    caller: Caller,
) -> Result<Json<Vec<TeamModelSlot>>, ApiError> {
    let slots = state.loops.models.team_slots(&caller.store).await?;
    Ok(Json(slots.into_iter().map(TeamModelSlot::from).collect()))
}

/// The body of `PUT /api/v1/teams/{team}/models/{slot}`. Who changed it and
/// when come from the request, not from the body.
#[derive(Deserialize, JsonSchema)]
pub(crate) struct SetTeamModelRequest {
    /// The name of one of the team's connections.
    connection: String,
    /// The model name sent to the connection's endpoint.
    model_name: String,
    #[serde(default)]
    price_input_per_mtok: Option<f64>,
    #[serde(default)]
    price_output_per_mtok: Option<f64>,
    #[serde(default)]
    max_output_tokens: Option<u32>,
    #[serde(default)]
    thinking_budget_tokens: Option<u32>,
}

impl SetTeamModelRequest {
    fn is_valid(&self) -> bool {
        let price_is_valid = |price: Option<f64>| price.is_none_or(|p| p.is_finite() && p >= 0.0);
        !self.model_name.is_empty()
            && self.model_name.trim() == self.model_name
            && !self.model_name.chars().any(char::is_control)
            && self.model_name.chars().count() <= MAX_MODEL_NAME_CHARS
            && price_is_valid(self.price_input_per_mtok)
            && price_is_valid(self.price_output_per_mtok)
            && self.max_output_tokens != Some(0)
    }
}

/// Fails with `ModelNotFound` unless `slot` is a configured slot.
fn check_slot(state: &AppState, slot: &str) -> Result<(), ApiError> {
    match state.loops.models.slot(slot) {
        Some(_) => Ok(()),
        None => Err(ApiError::ModelNotFound {
            slot: slot.to_string(),
        }),
    }
}

#[instrument(skip_all, fields(team_id = %admin.team_id.as_str(), user_id = %admin.user_id, slot = %slot))]
async fn set_team_model(
    State(state): State<Arc<AppState>>,
    Admin(admin): Admin,
    ApiPath(SlotPath { slot }): ApiPath<SlotPath>,
    ApiJson(req): ApiJson<SetTeamModelRequest>,
) -> Result<Json<TeamModelSlot>, ApiError> {
    check_slot(&state, &slot)?;
    if !req.is_valid() {
        return Err(ApiError::TeamModelInvalid);
    }
    let now = bosun_common::time::unix_secs(SystemTime::now());
    admin
        .store
        .set_team_model(&TeamModel {
            slot: slot.clone(),
            connection: req.connection,
            model_name: req.model_name,
            price_input_per_mtok: req.price_input_per_mtok,
            price_output_per_mtok: req.price_output_per_mtok,
            max_output_tokens: req.max_output_tokens,
            thinking_budget_tokens: req.thinking_budget_tokens,
            updated_by: admin.user_id.clone(),
            updated_at_secs: now,
        })
        .await?;
    let mapped = state
        .loops
        .models
        .team_slots(&admin.store)
        .await?
        .into_iter()
        .find(|each| each.name == slot)
        .ok_or(ApiError::ModelNotFound { slot })?;
    Ok(Json(mapped.into()))
}

/// Puts the slot back on its default. A slot without a team model is left
/// as it is. A team model of a slot the operator has since removed is
/// removed too, so it does not keep its connection in use.
#[instrument(skip_all, fields(team_id = %admin.team_id.as_str(), user_id = %admin.user_id, slot = %slot))]
async fn remove_team_model(
    State(state): State<Arc<AppState>>,
    Admin(admin): Admin,
    ApiPath(SlotPath { slot }): ApiPath<SlotPath>,
) -> Result<StatusCode, ApiError> {
    let deleted = admin.store.delete_team_model(&slot).await?;
    if !deleted {
        check_slot(&state, &slot)?;
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn mcp_servers(
    State(state): State<Arc<AppState>>,
    caller: Caller,
) -> Result<Json<Vec<McpServer>>, ApiError> {
    let listed = caller.store.list_mcp_servers().await?;
    // A step-up URL lives in the manager, not the store. Asking for it can
    // also drop a step-up whose flow is gone, which clears the error its row
    // records, so the rows are read again once the manager has answered.
    let mut reauthorize_urls = HashMap::new();
    for server in &listed {
        let url = state
            .mcp
            .for_team(&caller.store)
            .reauthorize_url(&server.name)
            .await;
        reauthorize_urls.insert(server.name.clone(), url);
    }
    let mut servers = caller.store.list_mcp_servers().await?;
    for server in &mut servers {
        server.reauthorize_url = reauthorize_urls.remove(&server.name).unwrap_or_default();
    }
    Ok(Json(servers))
}

// No `Debug`, so its token and client secret cannot reach a log line.
#[derive(Deserialize, JsonSchema)]
pub(crate) struct AddMcpServerRequest {
    name: String,
    url: String,
    auth: McpAuth,
    #[serde(default)]
    bearer_token: Option<String>,
    #[serde(default)]
    oauth_client_id: Option<String>,
    #[serde(default)]
    oauth_client_secret: Option<String>,
}

#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id))]
async fn add_mcp_server(
    State(state): State<Arc<AppState>>,
    caller: Caller,
    ApiJson(req): ApiJson<AddMcpServerRequest>,
) -> Result<Json<McpServer>, ApiError> {
    let name = req.name.trim();
    if name.is_empty() {
        return Err(ApiError::McpServerNameRequired);
    }
    if caller.store.get_mcp_server(name).await?.is_some() {
        return Err(ApiError::McpServerAlreadyExists {
            name: name.to_string(),
        });
    }
    validate_mcp_url(&req.url)?;
    refuse_env_credentials(
        req.bearer_token.as_deref(),
        req.oauth_client_id.as_deref(),
        req.oauth_client_secret.as_deref(),
    )?;
    let now = bosun_common::time::unix_secs(SystemTime::now());
    let server = McpServerSecret {
        name: name.to_string(),
        url: req.url.clone(),
        enabled: true,
        auth: req.auth,
        bearer_token: req.bearer_token,
        oauth_client_id: req.oauth_client_id,
        oauth_client_secret: req.oauth_client_secret,
        oauth_access_token: None,
        oauth_refresh_token: None,
        oauth_expires_at_secs: None,
        oauth_scope: None,
        added_at_secs: now,
        updated_at_secs: None,
        last_error: None,
    };
    caller.store.insert_mcp_server(&server).await?;
    // A server added later than boot is connected now, so a session that
    // chose it is not told it is down until an operator clicks retry.
    state.mcp.for_team(&caller.store).connect(name).await;
    Ok(Json(mcp_server_row(&state, &caller.store, name).await?))
}

/// Refuses an MCP credential a team entered in the `env:VAR` form. Every team
/// shares the control plane's environment, so resolving it would let a team
/// read the operator's variables, such as the master key.
fn refuse_env_credentials(
    bearer_token: Option<&str>,
    oauth_client_id: Option<&str>,
    oauth_client_secret: Option<&str>,
) -> Result<(), ApiError> {
    let fields = [
        ("bearer_token", bearer_token),
        ("oauth_client_id", oauth_client_id),
        ("oauth_client_secret", oauth_client_secret),
    ];
    match fields
        .into_iter()
        .find(|(_, value)| value.is_some_and(names_env_var))
    {
        Some((field, _)) => Err(ApiError::CredentialEnvNotAllowed { field }),
        None => Ok(()),
    }
}

/// The fields `PATCH /api/v1/teams/{team}/mcp/servers/{name}` changes. A field left out
/// keeps its stored value.
// No `Debug`, so its token and client secret cannot reach a log line.
#[derive(Deserialize, JsonSchema)]
pub(crate) struct UpdateMcpServerRequest {
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    auth: Option<McpAuth>,
    #[serde(default)]
    bearer_token: Option<String>,
    #[serde(default)]
    oauth_client_id: Option<String>,
    #[serde(default)]
    oauth_client_secret: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
}

impl UpdateMcpServerRequest {
    fn changes_connection(&self) -> bool {
        self.url.is_some()
            || self.auth.is_some()
            || self.bearer_token.is_some()
            || self.oauth_client_id.is_some()
            || self.oauth_client_secret.is_some()
    }
}

#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, server = %name))]
async fn update_mcp_server(
    State(state): State<Arc<AppState>>,
    caller: Caller,
    ApiPath(NamePath { name }): ApiPath<NamePath>,
    ApiJson(req): ApiJson<UpdateMcpServerRequest>,
) -> Result<Json<McpServer>, ApiError> {
    // The public row never returns secret columns, so the pane cannot prefill
    // them; a field left absent means "keep the stored value", not "clear it".
    let existing = caller
        .store
        .load_mcp_server(&name)
        .await?
        .ok_or_else(|| ApiError::McpServerNotFound { name: name.clone() })?;
    if let Some(url) = &req.url {
        validate_mcp_url(url)?;
    }
    refuse_env_credentials(
        req.bearer_token.as_deref(),
        req.oauth_client_id.as_deref(),
        req.oauth_client_secret.as_deref(),
    )?;
    let enabled = req.enabled.unwrap_or(existing.enabled);
    let fields_changed = req.changes_connection();
    let connection_changed = fields_changed || req.enabled.is_some();
    if fields_changed {
        let url = req.url.unwrap_or(existing.url);
        let auth = req.auth.unwrap_or(existing.auth);
        let bearer_token = req.bearer_token.or(existing.bearer_token);
        let oauth_client_id = req.oauth_client_id.or(existing.oauth_client_id);
        let oauth_client_secret = req.oauth_client_secret.or(existing.oauth_client_secret);
        caller
            .store
            .update_mcp_server(
                &name,
                &url,
                auth,
                bearer_token.as_deref(),
                oauth_client_id.as_deref(),
                oauth_client_secret.as_deref(),
            )
            .await?;
    }
    if let Some(enabled) = req.enabled {
        caller.store.set_mcp_server_enabled(&name, enabled).await?;
    }
    if connection_changed {
        if enabled {
            // The URL or the credential may have changed, so the live
            // connection no longer describes this server.
            state.mcp.for_team(&caller.store).connect(&name).await;
        } else {
            // A disabled server is served to no session, so its task ends and
            // its connection goes with it.
            state.mcp.for_team(&caller.store).stop(&name);
        }
    }
    Ok(Json(mcp_server_row(&state, &caller.store, &name).await?))
}

#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, server = %name))]
async fn remove_mcp_server(
    State(state): State<Arc<AppState>>,
    caller: Caller,
    ApiPath(NamePath { name }): ApiPath<NamePath>,
) -> Result<StatusCode, ApiError> {
    caller.store.remove_mcp_server(&name).await?;
    // A deleted server must not keep a connection behind.
    state.mcp.for_team(&caller.store).stop(&name);
    Ok(StatusCode::NO_CONTENT)
}

#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, server = %name))]
async fn retry_mcp_server(
    State(state): State<Arc<AppState>>,
    caller: Caller,
    ApiPath(NamePath { name }): ApiPath<NamePath>,
) -> Result<StatusCode, ApiError> {
    // A disabled server is not connected by design, so there is nothing to
    // retry; the operator enables it first.
    let server = mcp_server_row(&state, &caller.store, &name).await?;
    if !server.enabled {
        return Err(ApiError::McpServerUnavailable { name });
    }
    state.mcp.for_team(&caller.store).connect(&name).await;
    // The attempt runs in the server's task, so the row's state and error are
    // where its outcome lands.
    Ok(StatusCode::ACCEPTED)
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct McpAuthorization {
    /// The URL the browser must navigate to.
    authorize_url: String,
}

/// Starts the OAuth auth-code flow for an OAuth server and returns the URL
/// the browser must navigate to.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, server = %name))]
async fn authorize_mcp_server(
    State(state): State<Arc<AppState>>,
    caller: Caller,
    ApiPath(NamePath { name }): ApiPath<NamePath>,
) -> Result<Json<McpAuthorization>, ApiError> {
    let server = caller
        .store
        .load_mcp_server(&name)
        .await?
        .ok_or_else(|| ApiError::McpServerNotFound { name: name.clone() })?;
    if server.auth != McpAuth::OAuth {
        return Err(ApiError::McpServerNotOAuth { name });
    }
    let authorize_url = state
        .mcp_oauth
        .start_authorization(&caller.team_id, &server)
        .await?;
    Ok(Json(McpAuthorization { authorize_url }))
}

/// The OAuth callback: the authorization server redirects the operator's
/// browser here with `code`, `state`, `error`, and `iss`. Its path names no
/// team: the flow `state` names holds the team it was started for. Only a
/// member of that team completes it, so a user who opens another team's
/// authorize URL cannot store their provider tokens in that team.
#[instrument(skip_all)]
async fn mcp_oauth_callback(
    State(state): State<Arc<AppState>>,
    signed_in: Result<SignedIn, ApiError>,
    ApiQuery(query): ApiQuery<OAuthCallbackQuery>,
) -> Result<Response, ApiError> {
    // The flow is taken before the user is checked, so a refused callback
    // still uses up its state. A failed callback becomes an `ApiError`, whose
    // response logs the full chain and maps the status like every other
    // route.
    let pending = state.mcp_oauth.take_flow(&query).await?;
    let SignedIn { user_id } = signed_in?;
    let team = pending.team().as_str().to_string();
    if state
        .directory
        .member_role(&team, &user_id)
        .await?
        .is_none()
    {
        return Err(ApiError::TeamNotFound { team });
    }
    let (store, name) = state
        .mcp_oauth
        .complete_authorization(&state.directory, &state.master_key, pending, &query)
        .await?;
    // The tokens are stored, so the server connects now rather than at its
    // task's next backoff.
    state.mcp.for_team(&store).connect(&name).await;
    // The browser left Setup to sign in, so it goes back there. A failure
    // above answers with the error instead, which the reader can read.
    Ok(Redirect::to(&crate::ui::setup_path(&team)).into_response())
}

/// One stored MCP server row, or a 404 when the server is unknown. The row
/// carries the manager's step-up URL when one is pending. The manager answers
/// first, because dropping a step-up whose flow is gone clears the error the
/// row records.
async fn mcp_server_row(
    state: &AppState,
    store: &TeamStore,
    name: &str,
) -> Result<McpServer, ApiError> {
    let reauthorize_url = state.mcp.for_team(store).reauthorize_url(name).await;
    let mut row = store
        .get_mcp_server(name)
        .await?
        .ok_or_else(|| ApiError::McpServerNotFound {
            name: name.to_string(),
        })?;
    row.reauthorize_url = reauthorize_url;
    Ok(row)
}

/// Accepts only a URL reqwest can parse with an http or https scheme. A
/// malformed URL is a 400 before the row is written.
fn validate_mcp_url(url: &str) -> Result<(), ApiError> {
    let parsed = reqwest::Url::parse(url).map_err(|_| ApiError::McpServerUrlInvalid)?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ApiError::McpServerUrlInvalid);
    }
    Ok(())
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct AddMessageRequest {
    /// The message, or a text answer to the open question. Ignored when
    /// `answers` is given.
    #[serde(default)]
    content: String,
    /// The reader's answer to each question of the open question, one per
    /// question.
    #[serde(default)]
    answers: Option<Vec<ReaderAnswer>>,
    /// A new instruction rather than an answer: while a surfaced child ask
    /// is pending, an answer routes mechanically to the origin leaf, and a
    /// redirect wakes the root model to decide the pending ask's fate. With
    /// no pending ask the flag changes nothing. Ignored when `answers` is
    /// given.
    #[serde(default)]
    redirect: bool,
}

// Lengths, not text, so a log line cannot hold what the reader wrote.
impl fmt::Debug for AddMessageRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AddMessageRequest")
            .field("content_len", &self.content.len())
            .field("answers", &self.answers)
            .field("redirect", &self.redirect)
            .finish()
    }
}

/// Accepts a user message for a session. Only the owner of a tree accepts
/// input: attaching to a child session is watch-only, so a message aimed at
/// a child is refused.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, session_id = %id))]
async fn add_message(
    State(state): State<Arc<AppState>>,
    caller: Caller,
    ApiPath(IdPath { id }): ApiPath<IdPath<String>>,
    ApiJson(req): ApiJson<AddMessageRequest>,
) -> Result<StatusCode, ApiError> {
    let Some(session) = caller.store.get_session(&id).await? else {
        return Err(ApiError::SessionNotFound { id });
    };
    ensure_root(&session)?;
    // Answers to each question are checked against the open question, and
    // the session whose question it is receives them as one text.
    let (content, answers) = match &req.answers {
        Some(answers) => {
            let Some(ask) = caller.store.open_ask(&id).await? else {
                return Err(ApiError::NoQuestionOnScreen { id });
            };
            let answers = answer_texts(&ask.questions, answers)?;
            (delivered_text(&ask.questions, &answers), answers)
        }
        None if req.content.trim().is_empty() => return Err(ApiError::MessageEmpty),
        None => (req.content, Vec::new()),
    };
    // A passed-up question whose leaf is gone keeps no answer: the root's
    // model reads the answer once, as its next message.
    let mut record_answers = !answers.is_empty();
    // An answer to a surfaced child ask is routed by the control plane, not
    // by the root model: the text goes verbatim to the origin leaf and that
    // leaf's loop is woken, exactly like a `message_child` message, while the
    // root is left out of the turn entirely.
    if !req.redirect || req.answers.is_some() {
        match caller.store.route_answer(&id, &content, &answers).await? {
            RouteAnswer::Routed { leaf_id } => {
                state
                    .loops
                    .send(&caller.team_id, &leaf_id, LoopEvent::ParentMessage);
                info!(
                    session_id = %id,
                    leaf_id = %leaf_id,
                    "routed the user's answer to the origin leaf"
                );
                return Ok(StatusCode::NO_CONTENT);
            }
            RouteAnswer::LeafGone { leaf_id } => {
                warn!(
                    session_id = %id,
                    leaf_id = %leaf_id,
                    "the pending ask's origin leaf is gone; treating the answer as a root message"
                );
                record_answers = false;
            }
            // A message with no pending ask is an ordinary root message.
            RouteAnswer::NoBinding => {}
        }
    }
    if !record_answers {
        message_root(&state, &caller.store, &id, content).await?;
    } else if caller
        .store
        .answer_open_ask(&id, &content, &answers)
        .await?
    {
        state
            .loops
            .send(&caller.team_id, &id, LoopEvent::UserMessage);
    } else {
        return Err(ApiError::NoQuestionOnScreen { id });
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Records that the user rejected the question on screen rather than
/// answering it. The rejection marker is appended to the session's thread and
/// the session keeps waiting for input; its model is not woken, so no turn
/// runs until the user sends their next message. When the user does, the
/// marker precedes it in the thread and in the transcript. 409 when the
/// session has no unanswered question on screen.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, session_id = %id))]
async fn reject_ask(
    caller: Caller,
    ApiPath(IdPath { id }): ApiPath<IdPath<String>>,
) -> Result<StatusCode, ApiError> {
    let Some(session) = caller.store.get_session(&id).await? else {
        return Err(ApiError::SessionNotFound { id });
    };
    ensure_root(&session)?;
    if caller.store.reject_ask(&id, USER_REJECTED_TEXT).await? {
        info!(session_id = %id, "the user rejected the question on screen");
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::NoQuestionOnScreen { id })
    }
}

/// The interrupt ladder is root-only. While the root's own session is
/// mid-flight a press stops only it — children keep working; once the root
/// has nothing in flight, the next press stops every other session in the
/// owner's tree. The ladder is derived from the root's state: `running` and
/// `creating` route the press to the root's own loop, which stops it only
/// when a wake is queued or a turn is in flight — an idle `creating` root
/// with no queued wake is not stopped — while `waiting_for_input` and
/// `interrupted` mean the root's own session is already parked, so the press
/// stops the rest of the tree.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, session_id = %id))]
async fn interrupt(
    State(state): State<Arc<AppState>>,
    caller: Caller,
    ApiPath(IdPath { id }): ApiPath<IdPath<String>>,
) -> Result<StatusCode, ApiError> {
    let Some(session) = caller.store.get_session(&id).await? else {
        return Err(ApiError::SessionNotFound { id });
    };
    ensure_root(&session)?;
    if matches!(
        session.state,
        SessionState::Running | SessionState::Creating
    ) {
        state.loops.interrupt(&caller.team_id, &id);
    } else {
        interrupt_tree(&state, &caller.store, &id).await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Stops every non-stopped session below `owner` in its tree: each is marked
/// interrupted by the user and its loop is interrupted, so an in-flight turn
/// is cancelled and a parked session stays parked. Stopped descendants are
/// untouched — they already completed and are archived. The collection below
/// is a snapshot, so each descendant's state is re-read before it is marked:
/// a child its own loop stopped after the collection is not re-marked. The
/// marks are written first and the loops interrupted after, so the trailing
/// interrupt loop cancels any resume a mid-wake parent dispatched after the
/// mark — a `message_child` that would otherwise start a turn in a child
/// that is supposed to hold.
async fn interrupt_tree(state: &AppState, store: &TeamStore, owner: &str) -> Result<(), ApiError> {
    let mut descendants = Vec::new();
    let mut stack = vec![owner.to_string()];
    while let Some(id) = stack.pop() {
        let children = store.child_sessions(&id).await?;
        for child in children {
            stack.push(child.id.clone());
            descendants.push(child);
        }
    }
    for child in &descendants {
        let Some(child) = store.get_session(&child.id).await? else {
            continue;
        };
        if matches!(child.state, SessionState::Stopped) {
            continue;
        }
        store
            .mark_interrupted(&child.id, InterruptCause::User)
            .await?;
    }
    for child in &descendants {
        let Some(child) = store.get_session(&child.id).await? else {
            continue;
        };
        if matches!(child.state, SessionState::Stopped) {
            continue;
        }
        state.loops.interrupt(store.team_id(), &child.id);
        info!(
            session_id = %child.id,
            owner_id = %owner,
            "session stopped by the owner's interrupt"
        );
    }
    Ok(())
}

/// The fields `PATCH /api/v1/teams/{team}/sessions/{id}` changes.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct UpdateSessionRequest {
    #[serde(default)]
    persona: Option<String>,
    #[serde(default)]
    permission: Option<Permission>,
}

/// Changes a root session's persona, then its permission, so a request that
/// names both ends on the permission it names.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, session_id = %id))]
async fn update_session(
    State(state): State<Arc<AppState>>,
    caller: Caller,
    ApiPath(IdPath { id }): ApiPath<IdPath<String>>,
    ApiJson(req): ApiJson<UpdateSessionRequest>,
) -> Result<StatusCode, ApiError> {
    let Some(session) = caller.store.get_session(&id).await? else {
        return Err(ApiError::SessionNotFound { id: id.clone() });
    };
    ensure_root(&session)?;
    if let Some(persona) = req.persona {
        switch_persona(&state, &caller.store, &session, persona).await?;
    }
    if let Some(permission) = req.permission {
        set_permission(&state, &caller.store, &session, permission).await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn set_permission(
    state: &AppState,
    store: &TeamStore,
    session: &Session,
    permission: Permission,
) -> Result<(), ApiError> {
    store.set_permission(&session.id, permission).await?;
    // The forward is best-effort: the store is authoritative and the loop
    // gates the tool schema per turn, so a node restart reverting the
    // executor to its persisted permission is not a safety hole.
    if let Err(error) = set_executor_permission(
        &state.tunnels,
        store.team_id(),
        &session.node,
        &session.id,
        permission,
    )
    .await
    {
        warn!(
            msg = "failed to forward the permission change to the executor",
            session_id = %session.id,
            error = %error.display_chain()
        );
    }
    Ok(())
}

/// Switches a session to another persona: the stored session's persona,
/// model, permission and allowed-tool spec are replaced in one store
/// transaction and the switch is recorded on the event stream. The loop
/// re-resolves the session's model at every turn, so the switch applies to
/// the next model call; a turn in flight is not aborted. When the persona's
/// permission differs from the stored one, the executor's permission is
/// toggled best-effort with a typed permission operation, exactly like
/// `set_permission`.
async fn switch_persona(
    state: &AppState,
    store: &TeamStore,
    session: &Session,
    persona: String,
) -> Result<(), ApiError> {
    let (name, config) = state.resolve_persona(&Some(persona))?;
    state.check_model_ready(store, &config.model).await?;
    let permission_changed = session.permission != config.permission;
    store
        .switch_persona(
            &session.id,
            &name,
            &config.model,
            config.permission,
            &config.allowed_tools,
        )
        .await?;
    // The toggle is best-effort like `set_permission`: the store is
    // authoritative and the loop gates the tool schema per turn.
    if permission_changed
        && let Err(error) = set_executor_permission(
            &state.tunnels,
            store.team_id(),
            &session.node,
            &session.id,
            config.permission,
        )
        .await
    {
        warn!(
            msg = "failed to forward the permission change to the executor",
            session_id = %session.id,
            error = %error.display_chain()
        );
    }
    Ok(())
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct EventsQuery {
    after: Option<i64>,
    /// Replay only the newest this-many messages, with the events between
    /// them, when the request carries no cursor. The stream then opens with a
    /// `history` frame saying where the replay starts, so the client can ask
    /// `/api/v1/teams/{team}/sessions/{id}/events/history` for what came before it.
    tail: Option<usize>,
}

/// The most messages one history page may carry: a client asking for more
/// gets this many, so one request cannot read a whole long session.
pub(crate) const HISTORY_PAGE_MAX: usize = 500;

/// How many messages a history page carries when the request names none.
const HISTORY_PAGE_DEFAULT: usize = 50;

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct HistoryQuery {
    before: i64,
    messages: Option<usize>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct HistoryPage {
    /// The page's events, oldest first.
    events: Vec<EventFrame>,
    /// Whether the session has events older than the page.
    more: bool,
}

/// The session's events before `before`, a page of messages at a time, for a
/// client that opened the stream with `tail=` and is reading back.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, session_id = %id))]
async fn history(
    caller: Caller,
    ApiPath(IdPath { id }): ApiPath<IdPath<String>>,
    ApiQuery(query): ApiQuery<HistoryQuery>,
) -> Result<Json<HistoryPage>, ApiError> {
    if caller.store.get_session(&id).await?.is_none() {
        return Err(ApiError::SessionNotFound { id });
    }
    let messages = query
        .messages
        .unwrap_or(HISTORY_PAGE_DEFAULT)
        .min(HISTORY_PAGE_MAX);
    let page = caller
        .store
        .events_page(&id, Some(query.before), messages)
        .await?;
    Ok(Json(HistoryPage {
        events: page
            .events
            .into_iter()
            .map(|(seq, event)| EventFrame { seq, event })
            .collect(),
        more: page.more,
    }))
}

/// SSE stream for a session: durable store events replayed from `after`, then
/// live text deltas from the loop's broadcast channel. While the stream is
/// open the store is polled for new durable events, so a client that joined
/// mid-turn still sees the terminal state.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, session_id = %id))]
async fn events(
    State(state): State<Arc<AppState>>,
    caller: Caller,
    ApiPath(IdPath { id }): ApiPath<IdPath<String>>,
    ApiQuery(query): ApiQuery<EventsQuery>,
    headers: HeaderMap,
) -> Result<Sse<impl Stream<Item = Result<SseEvent, Infallible>>>, ApiError> {
    if caller.store.get_session(&id).await?.is_none() {
        return Err(ApiError::SessionNotFound { id });
    }
    session_stream(state, caller.store, id, query, &headers).await
}

/// The stream `events` serves: session `id`'s durable events, then live
/// deltas from its loop.
async fn session_stream(
    state: Arc<AppState>,
    store: TeamStore,
    id: String,
    query: EventsQuery,
    headers: &HeaderMap,
) -> Result<Sse<impl Stream<Item = Result<SseEvent, Infallible>> + use<>>, ApiError> {
    let scope = EventScope::Session(id.clone());
    // The explicit `after=` cursor wins; otherwise resume from the
    // `Last-Event-ID` header, which EventSource sends automatically on
    // reconnect with the seq of the last durable frame it received.
    let cursor = query.after.or_else(|| {
        headers
            .get("last-event-id")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse().ok())
    });

    // A cursor always wins over `tail`: a reconnect resumes where it left off
    // rather than replaying the tail again.
    let (history, replayed, read_to) = match (cursor, query.tail) {
        (None, Some(tail)) => {
            let page = store
                .scoped_events_page(scope.clone(), None, tail.min(HISTORY_PAGE_MAX))
                .await?;
            let before = page.events.first().map(|event| event.seq);
            (
                Some(history_frame(before, page.more)),
                page.events,
                page.last_seq,
            )
        }
        _ => {
            let read = store
                .scoped_events_after(scope.clone(), cursor.unwrap_or(0))
                .await?;
            (None, read.events, read.last_seq)
        }
    };
    let last_seq = read_to.unwrap_or(cursor.unwrap_or(0));
    let replay = stream::iter(history.into_iter().map(Ok))
        .chain(stream::iter(replayed.into_iter().map(durable_frame)))
        .boxed();

    // Polls the store for durable events past the last emitted seq. Events
    // at or below the cursor are skipped, so a replay that overlaps a poll
    // never duplicates a frame.
    let live = match state.loops.subscribe(store.team_id(), &id) {
        Some(receiver) => live_output(receiver)
            .map(|text| Ok(events_frame(SessionEventsFrame::Delta(LiveDelta { text }))))
            .boxed(),
        None => stream::empty().boxed(),
    };
    let poll = stream::unfold(
        (store, scope, last_seq),
        move |(store, scope, mut last_seq)| async move {
            tokio::time::sleep(EVENTS_POLL_INTERVAL).await;
            let mut frames = Vec::new();
            if let Ok(read) = store.scoped_events_after(scope.clone(), last_seq).await {
                for event in read.events {
                    if event.seq > last_seq {
                        frames.push(durable_frame(event));
                    }
                }
                last_seq = read.last_seq.unwrap_or(last_seq).max(last_seq);
            }
            Some((stream::iter(frames), (store, scope, last_seq)))
        },
    )
    .flatten()
    .boxed();

    Ok(Sse::new(stream::select(replay.chain(poll), live))
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15))))
}

/// Where a tail replay starts: `before` is the seq of its first event, and
/// `more` says whether the session has older events to ask for. The frame has
/// no SSE id, so a reconnect's `Last-Event-ID` never points at it.
fn history_frame(before: Option<i64>, more: bool) -> SseEvent {
    events_frame(SessionEventsFrame::History(HistoryMarker { before, more }))
}

/// One durable frame: the seq in the SSE id and in the payload, so a client
/// reconnecting with `after=` or `Last-Event-ID` resumes exactly where it
/// left off.
fn durable_frame(event: ScopedEvent) -> Result<SseEvent, Infallible> {
    let ScopedEvent { seq, event, .. } = event;
    Ok(events_frame(SessionEventsFrame::Event(EventFrame { seq, event })).id(seq.to_string()))
}

fn events_frame(frame: SessionEventsFrame) -> SseEvent {
    let event = SseEvent::default().event(frame.name());
    match &frame {
        SessionEventsFrame::Event(body) => event.json_data(body),
        SessionEventsFrame::Delta(body) => event.json_data(body),
        SessionEventsFrame::History(body) => event.json_data(body),
    }
    .expect("a session events frame serializes")
}

/// Enqueues a command for the node and waits for its result, delivered in the
/// node's next poll.
async fn enqueue_and_await(
    state: &Arc<AppState>,
    team_id: &TeamId,
    node: &str,
    command: NodeCommand,
) -> Result<CommandResult, ApiError> {
    let (reply, reply_rx) = oneshot::channel();
    state.commands.enqueue(team_id, node, command, Some(reply));
    match tokio::time::timeout(Duration::from_secs(SPAWN_TIMEOUT_SECS), reply_rx).await {
        Ok(Ok(result)) => Ok(result),
        Ok(Err(_)) => Err(ApiError::Internal(anyhow::anyhow!(
            "node {node} dropped the command reply"
        ))),
        Err(_) => Err(ApiError::NodeUnreachable {
            node: node.to_string(),
        }),
    }
}

/// Accepts a node's outbound tunnel. The node keeps the connection; tool
/// calls addressed to its sessions open logical connections on it per
/// request. The node's token names the node; a tunnel for another node is
/// refused.
async fn tunnel(
    State(state): State<Arc<AppState>>,
    AuthenticatedNode(enrolled): AuthenticatedNode,
    ApiPath(node): ApiPath<String>,
    mut req: Request<Body>,
) -> Response {
    if node != enrolled.name {
        return ApiError::Unauthenticated.into_response();
    }
    // The node opens its tunnel at boot, before any session exists. A tunnel
    // for a node the store has no sessions on is inert: no loop dispatches
    // tools on it.
    let upgrade = match req.extensions_mut().remove::<OnUpgrade>() {
        Some(upgrade) if wants_tunnel_upgrade(&req) => upgrade,
        _ => return ApiError::TunnelUpgradeRequired { node }.into_response(),
    };

    let tunnels = state.tunnels.clone();
    let directory = state.directory.clone();
    tokio::spawn(async move {
        let stream = match upgrade.await {
            Ok(stream) => stream,
            Err(error) => {
                warn!(node = %node, error = %error, "node tunnel upgrade failed");
                return;
            }
        };
        let (tunnel, _opens) = Tunnel::new(TokioIo::new(stream));
        tunnels.register(&enrolled.team_id, &node, tunnel.clone());
        // A removal deletes the row before it closes the tunnel, so a check
        // after the register finds every removal that missed this tunnel.
        match directory.has_node(&enrolled.team_id, &enrolled.name).await {
            Ok(true) => tunnel.closed().await,
            Ok(false) => {}
            Err(error) => {
                warn!(node = %node, error = %error, "failed to check the node is enrolled; closing its tunnel");
            }
        }
        tunnels.unregister_if_current(&enrolled.team_id, &node, &tunnel);
        tunnel.close();
    });

    Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(header::CONNECTION, "upgrade")
        .header(header::UPGRADE, "bosun-tunnel")
        .body(Body::empty())
        .unwrap_or_else(|error| {
            ApiError::Internal(
                anyhow::Error::from(error).context("failed to build the 101 response"),
            )
            .into_response()
        })
}

fn wants_tunnel_upgrade(req: &Request<Body>) -> bool {
    let connection = req
        .headers()
        .get(header::CONNECTION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let upgrade = req
        .headers()
        .get(header::UPGRADE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    connection
        .split(',')
        .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
        && upgrade.eq_ignore_ascii_case("bosun-tunnel")
}

fn now_secs() -> i64 {
    bosun_common::time::unix_secs(SystemTime::now())
}

/// Resolves the requested MCP server names to a deterministic comma-separated
/// string for the session row. Each name is trimmed, duplicates keep their
/// first occurrence, and empty entries are dropped. A name that is unknown or
/// disabled fails before any node work or store write. Preserves the request
/// order so the stored value reads exactly as the user picked it.
async fn resolve_mcp_servers(store: &TeamStore, requested: &[String]) -> Result<String, ApiError> {
    let mut seen = std::collections::HashSet::new();
    let mut resolved = Vec::new();
    for name in requested {
        let name = name.trim();
        if name.is_empty() || !seen.insert(name.to_string()) {
            continue;
        }
        let server =
            store
                .get_mcp_server(name)
                .await?
                .ok_or_else(|| ApiError::McpServerUnavailable {
                    name: name.to_string(),
                })?;
        if !server.enabled {
            return Err(ApiError::McpServerUnavailable {
                name: name.to_string(),
            });
        }
        resolved.push(name.to_string());
    }
    Ok(resolved.join(","))
}

/// Creates the session in the store, starts its loop, and kicks off the first
/// turn when a prompt is present.
async fn start_session(
    state: &AppState,
    store: &TeamStore,
    created_by: &str,
    session: &Session,
) -> Result<(), ApiError> {
    store.create_session(session, created_by).await?;
    state.loops.start(
        &session.id,
        store.clone(),
        state.tunnels.clone(),
        &session.model,
    );
    match &session.prompt {
        Some(prompt) => {
            store
                .append_message(
                    &session.id,
                    Role::User,
                    &Block::Text {
                        text: prompt.clone(),
                    },
                )
                .await?;
            state.loops.wake(store.team_id(), &session.id);
        }
        None => {
            store
                .set_state(&session.id, SessionState::WaitingForInput)
                .await?;
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::VecDeque;
    use std::net::SocketAddr;
    use std::ops::Deref;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use bosun_agent::adapters::Models;
    use bosun_agent::adapters::provider_for;
    use bosun_agent::agent_loop::McpConnections;
    use bosun_agent::provider::Provider;
    use bosun_agent::provider::ProviderCall;
    use bosun_agent::provider::ProviderError;
    use bosun_agent::provider::StopReason;
    use bosun_agent::provider::StreamEvent;
    use bosun_common::ask::Ask;
    use bosun_common::ask::Question;
    use bosun_common::config::ModelDefault;
    use bosun_common::config::ModelSlot;
    use bosun_common::session::Event;
    use bosun_common::tool::ToolMsg;
    use bosun_common::tool::ToolOp;
    use bosun_common::tool::read_tool_frame;
    use bosun_common::tool::write_tool_frame;
    use bosun_common::types::SessionInfo;
    use bosun_common::types::UpdateStatus;
    use bosun_store::team_models::TeamModel;
    use bosun_store::team_store::TeamId;
    use bosun_store::testing::TEST_TEAM;
    use bosun_store::testing::TEST_USER;
    use bosun_store::testing::TestStore;
    use bosun_store::testing::enrol_test_node;
    use bosun_store::testing::signed_in_user;
    use bosun_store::testing::test_master_key;
    use bosun_store::testing::test_store;
    use bosun_test_support::capture_logs;
    use bosun_test_support::stub_backend;
    use bosun_test_support::wait_for;
    use bytes::Bytes;
    use futures_util::stream::BoxStream;
    use hyper::client::conn::http1;
    use hyper_util::rt::TokioIo;
    use serde_json::Value;
    use serde_json::json;
    use tokio::net::TcpListener;
    use tokio::net::TcpStream;
    use tokio::sync::mpsc;

    use super::*;
    use crate::mcp_test_support::discover_ok;
    use crate::mcp_test_support::empty_log;
    use crate::mcp_test_support::json_ok;
    use crate::mcp_test_support::oauth_stub;
    use crate::mcp_test_support::result_message;
    use crate::mcp_test_support::sse_ok;
    use crate::mcp_test_support::stub_endpoint;
    use crate::mcp_test_support::text_status;
    use crate::tunnel::TunnelError;

    /// A provider that answers every turn with one text delta and a stop and
    /// records each request's system prompt, so a test can see what the loop
    /// sent under a session's persona. `model` is the name the loop records
    /// on the session's model calls.
    struct RecordingProvider {
        systems: Arc<Mutex<Vec<String>>>,
        model: String,
    }

    impl RecordingProvider {
        fn new(systems: Arc<Mutex<Vec<String>>>, model: &str) -> Self {
            Self {
                systems,
                model: model.to_string(),
            }
        }
    }

    impl Provider for RecordingProvider {
        fn name(&self) -> &str {
            "recording"
        }

        fn model(&self) -> &str {
            &self.model
        }

        fn chat_stream<'a>(
            &'a self,
            call: ProviderCall<'a>,
        ) -> Result<BoxStream<'static, Result<StreamEvent, ProviderError>>, ProviderError> {
            self.systems.lock().unwrap().push(call.system.to_string());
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

    /// The test store's team, the one `TestState` signs its user in to.
    pub(crate) fn test_team() -> TeamId {
        TeamId::trusted(TEST_TEAM.to_string()).unwrap()
    }

    /// The token of the user every `TestState` signs in. `client` sends it.
    pub(crate) const TEST_SESSION_TOKEN: &str = "test-session-token";

    /// A control-plane state, the test database its store reads, and the
    /// store of the team its user is signed in to. The database lives as
    /// long as the state.
    pub(crate) struct TestState {
        state: Arc<AppState>,
        pub(crate) store: TeamStore,
        pub(crate) team: TeamId,
        pub(crate) test_store: TestStore,
    }

    impl TestState {
        /// A state with `TEST_USER` signed in with `TEST_SESSION_TOKEN`, as
        /// the only admin of `TEST_TEAM`, the test store's team.
        async fn new(state: AppState, test_store: TestStore) -> Self {
            let state = Self::signed_out(state, test_store);
            state.sign_in_test_user().await;
            state
        }

        /// A state with no user and no sign-in.
        fn signed_out(state: AppState, test_store: TestStore) -> Self {
            Self {
                state: Arc::new(state),
                store: test_store.store.clone(),
                team: test_store.team_id().clone(),
                test_store,
            }
        }

        async fn sign_in_test_user(&self) {
            // The test routes name the team in their paths.
            assert_eq!(TEST_TEAM, "team-a");
            signed_in_user(
                &self.test_store.database.pool,
                TEST_USER,
                TEST_TEAM,
                TEST_SESSION_TOKEN,
            )
            .await;
        }
    }

    /// The `Cookie` header value that signs a request in with `token`.
    pub(crate) fn session_cookie(token: &str) -> String {
        format!("{}={token}", crate::sign_in::SESSION_COOKIE)
    }

    /// A client whose every request is signed in as `TestState`'s user.
    pub(crate) fn client() -> reqwest::Client {
        client_builder().build().unwrap()
    }

    /// A client builder whose every request is signed in as `TestState`'s
    /// user.
    pub(crate) fn client_builder() -> reqwest::ClientBuilder {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            header::COOKIE,
            HeaderValue::from_str(&session_cookie(TEST_SESSION_TOKEN)).unwrap(),
        );
        reqwest::Client::builder().default_headers(headers)
    }

    /// A GET signed in as `TestState`'s user.
    pub(crate) async fn signed_get(
        url: impl reqwest::IntoUrl,
    ) -> reqwest::Result<reqwest::Response> {
        client().get(url).send().await
    }

    /// A client whose every request carries `token` as the node token.
    pub(crate) fn node_client(token: &str) -> reqwest::Client {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        );
        reqwest::Client::builder()
            .default_headers(headers)
            .build()
            .unwrap()
    }

    /// A client for the node named `name`, enrolled in `TEST_TEAM`.
    pub(crate) async fn enrolled_node_client(state: &AppState, name: &str) -> reqwest::Client {
        node_client(&enrol_test_node(state.directory.pool(), TEST_TEAM, name).await)
    }

    impl Deref for TestState {
        type Target = Arc<AppState>;

        fn deref(&self) -> &Arc<AppState> {
            &self.state
        }
    }

    /// A control-plane state backed by a fresh test database, with no models
    /// configured and a GitHub client aimed at a dead port: tests that never
    /// fetch use this.
    pub(crate) async fn test_state() -> TestState {
        test_state_with_redirect_uri(None).await
    }

    /// The same state as [`test_state`], with the OAuth callback configured at
    /// `redirect_uri`. The manager and the routes share one OAuth context, as
    /// the control plane does, so a step-up flow the manager starts is the one
    /// the callback completes.
    async fn test_state_with_redirect_uri(redirect_uri: Option<&str>) -> TestState {
        let state = test_state_with(
            redirect_uri,
            IdentityProviders::default(),
            SignIn::default(),
        )
        .await;
        state.sign_in_test_user().await;
        state
    }

    /// [`test_state`] whose loops call `models`.
    pub(crate) async fn test_state_with_models(models: Models) -> TestState {
        let state = test_state_on(
            None,
            IdentityProviders::default(),
            SignIn::default(),
            models,
        )
        .await;
        state.sign_in_test_user().await;
        state
    }

    /// A state with no user signed in, for the sign-in tests.
    pub(crate) async fn test_state_with(
        redirect_uri: Option<&str>,
        identity_providers: IdentityProviders,
        sign_in: SignIn,
    ) -> TestState {
        test_state_on(
            redirect_uri,
            identity_providers,
            sign_in,
            Models::fixed(HashMap::new(), None),
        )
        .await
    }

    async fn test_state_on(
        redirect_uri: Option<&str>,
        identity_providers: IdentityProviders,
        sign_in: SignIn,
        models: Models,
    ) -> TestState {
        let store = test_store().await;
        let oauth = McpOAuthContext::new(client(), redirect_uri.map(str::to_string));
        let state = AppState {
            registry: Arc::new(NodeRegistry::new(Duration::from_secs(30))),
            commands: Arc::new(CommandQueue::new(Duration::from_secs(30))),
            tunnels: Arc::new(TunnelRegistry::new()),
            directory: Directory::new(store.database.pool.clone()),
            master_key: test_master_key(),
            github: dead_github(),
            loops: Arc::new(AgentRegistry::new(models, HashMap::new())),
            personas: HashMap::new(),
            default_persona: None,
            oauth_redirect_uri: redirect_uri.map(str::to_string),
            cors_origins: Vec::new(),
            parked_after_days: 3,
            identity_providers,
            sign_in,
            mcp: Arc::new(McpManagers::new(oauth.clone(), client())),
            mcp_oauth: oauth,
        };
        TestState::signed_out(state, store)
    }

    /// The `code` of an error response's body.
    pub(crate) async fn error_code(response: reqwest::Response) -> String {
        let body: ErrorBody = response.json().await.unwrap();
        body.error.code
    }

    pub(crate) async fn serve(state: Arc<AppState>) -> SocketAddr {
        let app = router(state);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        addr
    }

    /// One parsed SSE frame: the `event:` name, the `id:` line (None for
    /// frames that are not durable events) and the JSON `data:` payload.
    struct SseFrame {
        event: Option<String>,
        id: Option<String>,
        data: Value,
    }

    /// Reads SSE frames from a response until `done` is satisfied. The stream
    /// stays open once the loop is running, so reading stops on the condition
    /// rather than on end-of-body.
    async fn read_sse_frames<F>(response: reqwest::Response, mut done: F) -> Vec<SseFrame>
    where
        F: FnMut(&[SseFrame]) -> bool,
    {
        read_sse_frames_until(response, Duration::from_secs(5), &mut done)
            .await
            .expect("timed out waiting for sse frames")
    }

    /// Reads SSE frames for a fixed window and returns whatever arrived, so a
    /// test can assert that nothing was emitted without waiting for the stream
    /// to end.
    async fn read_sse_frames_for(response: reqwest::Response, duration: Duration) -> Vec<SseFrame> {
        read_sse_frames_until(response, duration, &mut |_| false)
            .await
            .unwrap_or_default()
    }

    async fn read_sse_frames_until<F>(
        response: reqwest::Response,
        duration: Duration,
        done: &mut F,
    ) -> Option<Vec<SseFrame>>
    where
        F: FnMut(&[SseFrame]) -> bool,
    {
        let mut frames = Vec::new();
        let mut buffer = String::new();
        let mut stream = response.bytes_stream();
        let deadline = tokio::time::Instant::now() + duration;
        loop {
            if done(&frames) {
                return Some(frames);
            }
            let chunk = match tokio::time::timeout_at(deadline, stream.next()).await {
                Ok(Some(Ok(chunk))) => chunk,
                Ok(Some(Err(error))) => panic!("failed to read an sse chunk: {error}"),
                Ok(None) | Err(_) => return None,
            };
            buffer.push_str(&String::from_utf8_lossy(&chunk));
            while let Some(end) = buffer.find("\n\n") {
                let frame = buffer[..end].to_string();
                buffer = buffer[end + 2..].to_string();
                let field = |name: &str| {
                    frame
                        .lines()
                        .find_map(|line| line.strip_prefix(name).map(str::trim))
                        .map(ToString::to_string)
                };
                let event = field("event:");
                let id = field("id:");
                let data = frame
                    .lines()
                    .find_map(|line| line.strip_prefix("data:"))
                    .unwrap_or_default();
                if let Ok(value) = serde_json::from_str::<Value>(data.trim()) {
                    frames.push(SseFrame {
                        event,
                        id,
                        data: value,
                    });
                }
            }
        }
    }

    pub(crate) fn session(id: &str) -> Session {
        Session {
            id: id.to_string(),
            node: "n1".into(),
            repo_url: None,
            git_ref: None,
            dir: "/tmp/x".into(),
            model: "test".into(),
            persona: Some("coder".into()),
            parent_id: None,
            owner_id: id.to_string(),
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

    /// A child of `session(owner)`: born on its parent's node and directory.
    pub(crate) fn child_session(id: &str, owner: &str) -> Session {
        let mut child = session(id);
        child.repo_url = None;
        child.persona = Some("reviewer".into());
        child.parent_id = Some(owner.to_string());
        child.owner_id = owner.to_string();
        child.state = SessionState::Creating;
        child
    }

    /// A provider that only exists to fill the providers map; model resolution
    /// checks keys, not calls.
    struct DummyProvider;

    impl Provider for DummyProvider {
        fn name(&self) -> &str {
            "dummy"
        }

        fn model(&self) -> &str {
            "dummy"
        }

        fn chat_stream<'a>(
            &'a self,
            _call: bosun_agent::provider::ProviderCall<'a>,
        ) -> Result<
            futures_util::stream::BoxStream<
                'static,
                Result<bosun_agent::provider::StreamEvent, bosun_agent::provider::ProviderError>,
            >,
            bosun_agent::provider::ProviderError,
        > {
            Ok(stream::empty().boxed())
        }
    }

    /// A state whose providers map holds one dummy provider per model and
    /// whose persona catalog holds one persona per `(name, model)` pair, all
    /// read-write with every tool allowed.
    async fn state_with_personas(
        providers: &[&str],
        personas: &[(&str, &str)],
        default_persona: Option<&str>,
    ) -> TestState {
        let store = test_store().await;
        let state = AppState {
            registry: Arc::new(NodeRegistry::new(Duration::from_secs(30))),
            commands: Arc::new(CommandQueue::new(Duration::from_secs(30))),
            tunnels: Arc::new(TunnelRegistry::new()),
            directory: Directory::new(store.database.pool.clone()),
            master_key: test_master_key(),
            github: dead_github(),
            loops: Arc::new(AgentRegistry::new(
                Models::fixed(
                    providers
                        .iter()
                        .map(|name| {
                            (
                                name.to_string(),
                                Arc::new(DummyProvider) as Arc<dyn Provider>,
                            )
                        })
                        .collect(),
                    None,
                ),
                HashMap::new(),
            )),
            personas: personas
                .iter()
                .map(|(name, model)| {
                    (
                        name.to_string(),
                        PersonaConfig {
                            model: model.to_string(),
                            permission: Permission::ReadWrite,
                            allowed_tools: "*".into(),
                            description: String::new(),
                            system_prompt: None,
                        },
                    )
                })
                .collect(),
            default_persona: default_persona.map(ToString::to_string),
            oauth_redirect_uri: None,
            cors_origins: Vec::new(),
            parked_after_days: 3,
            identity_providers: IdentityProviders::default(),
            sign_in: SignIn::default(),
            mcp: idle_mcp(),
            mcp_oauth: McpOAuthContext::new(client(), None),
        };
        TestState::new(state, store).await
    }

    fn persona_for<'a>(state: &'a AppState, name: &str) -> (&'a PersonaConfig, String) {
        let requested = Some(name.to_string());
        let (_name, persona) = state.resolve_persona(&requested).unwrap();
        (persona, persona.model.clone())
    }

    /// A persona config with the given surface, used by the switch tests.
    fn persona_config(
        model: &str,
        permission: Permission,
        allowed_tools: &str,
        system_prompt: Option<&str>,
    ) -> PersonaConfig {
        PersonaConfig {
            model: model.to_string(),
            permission,
            allowed_tools: allowed_tools.to_string(),
            description: String::new(),
            system_prompt: system_prompt.map(ToString::to_string),
        }
    }

    /// A state built the way main() builds one: the loop registry and the
    /// request path share the same provider and persona maps, so a persona
    /// switch re-resolves the loop's provider from the session's new model.
    async fn state_with_catalog(
        providers: HashMap<String, Arc<dyn Provider>>,
        personas: HashMap<String, PersonaConfig>,
        default_persona: Option<&str>,
    ) -> TestState {
        state_with_catalog_on(test_store().await, providers, personas, default_persona).await
    }

    /// [`state_with_catalog`] on `store`, for a test that writes rows before
    /// it builds the state.
    async fn state_with_catalog_on(
        store: TestStore,
        providers: HashMap<String, Arc<dyn Provider>>,
        personas: HashMap<String, PersonaConfig>,
        default_persona: Option<&str>,
    ) -> TestState {
        state_with_models_on(
            store,
            Models::fixed(providers, None),
            personas,
            default_persona,
        )
        .await
    }

    /// [`state_with_catalog_on`] with `models` as they are.
    async fn state_with_models_on(
        store: TestStore,
        models: Models,
        personas: HashMap<String, PersonaConfig>,
        default_persona: Option<&str>,
    ) -> TestState {
        let state = AppState {
            registry: Arc::new(NodeRegistry::new(Duration::from_secs(30))),
            commands: Arc::new(CommandQueue::new(Duration::from_secs(30))),
            tunnels: Arc::new(TunnelRegistry::new()),
            directory: Directory::new(store.database.pool.clone()),
            master_key: test_master_key(),
            github: dead_github(),
            loops: Arc::new(AgentRegistry::new(models, personas.clone())),
            personas,
            default_persona: default_persona.map(ToString::to_string),
            oauth_redirect_uri: None,
            cors_origins: Vec::new(),
            parked_after_days: 3,
            identity_providers: IdentityProviders::default(),
            sign_in: SignIn::default(),
            mcp: idle_mcp(),
            mcp_oauth: McpOAuthContext::new(client(), None),
        };
        TestState::new(state, store).await
    }

    #[tokio::test]
    async fn resolve_persona_prefers_the_requested_name() {
        let state = state_with_personas(
            &["alpha", "beta"],
            &[("coder", "beta"), ("reviewer", "alpha")],
            Some("reviewer"),
        )
        .await;
        let (persona, model) = persona_for(&state, "coder");
        assert_eq!(persona.model, "beta");
        assert_eq!(model, "beta");
    }

    #[tokio::test]
    async fn resolve_persona_uses_the_default_when_none_is_requested() {
        let state = state_with_personas(
            &["alpha", "beta"],
            &[("coder", "beta"), ("reviewer", "alpha")],
            Some("reviewer"),
        )
        .await;
        let (_name, persona) = state.resolve_persona(&None).unwrap();
        assert_eq!(persona.model, "alpha", "the default persona wins");
    }

    #[tokio::test]
    async fn resolve_persona_without_a_default_is_no_persona() {
        let state = state_with_personas(&["alpha"], &[("coder", "alpha")], None).await;
        assert!(matches!(
            state.resolve_persona(&None),
            Err(ApiError::NoPersona)
        ));
    }

    #[tokio::test]
    async fn resolve_persona_rejects_an_unknown_requested_name() {
        let state = state_with_personas(&["alpha"], &[("coder", "alpha")], Some("coder")).await;
        let requested = Some("ghost".to_string());
        assert!(matches!(
            state.resolve_persona(&requested),
            Err(ApiError::PersonaNotFound { persona }) if persona == "ghost"
        ));
    }

    #[tokio::test]
    async fn resolve_persona_rejects_an_unknown_default() {
        let state = state_with_personas(&["alpha"], &[("coder", "alpha")], Some("ghost")).await;
        assert!(matches!(
            state.resolve_persona(&None),
            Err(ApiError::PersonaNotFound { persona }) if persona == "ghost"
        ));
    }

    #[tokio::test]
    async fn resolve_persona_rejects_a_persona_whose_model_has_no_provider() {
        let state = state_with_personas(&[], &[("coder", "ghost")], Some("coder")).await;
        assert!(matches!(
            state.resolve_persona(&None),
            Err(ApiError::PersonaModelNotFound { persona, model })
                if persona == "coder" && model == "ghost"
        ));
    }

    #[tokio::test]
    async fn recover_starts_loops_for_sessions_with_a_configured_model() {
        let state = state_with_personas(&["test"], &[("coder", "test")], None).await;
        let mut ghost = session("ghost");
        ghost.model = "ghost".into();
        state
            .store
            .create_session(&session("s1"), TEST_USER)
            .await
            .unwrap();
        state.store.create_session(&ghost, TEST_USER).await.unwrap();

        recover(&state).await;

        assert!(
            state.loops.subscribe(&state.team, "s1").is_some(),
            "a session with a configured model gets a loop"
        );
        assert!(
            state.loops.subscribe(&state.team, "ghost").is_none(),
            "a session without a configured model gets no loop"
        );
    }

    #[tokio::test]
    async fn recover_restores_the_sessions_of_every_team() {
        let state = state_with_personas(&["test"], &[("coder", "test")], None).await;
        let team_b = TeamId::trusted("team-b".into()).unwrap();
        state.directory.ensure_team(&team_b, "B").await.unwrap();
        let other = TeamStore::for_team(state.directory.pool().clone(), &test_master_key(), team_b);
        let mut waiting = session("b-waiting");
        waiting.state = SessionState::WaitingForInput;
        other.create_session(&waiting, TEST_USER).await.unwrap();
        other
            .create_session(&session("b-creating"), TEST_USER)
            .await
            .unwrap();
        state
            .store
            .create_session(&session("a-creating"), TEST_USER)
            .await
            .unwrap();

        recover(&state).await;

        assert!(
            state
                .loops
                .subscribe(other.team_id(), "b-waiting")
                .is_some(),
            "the second team's session gets a loop"
        );
        let a = state
            .store
            .get_session("a-creating")
            .await
            .unwrap()
            .unwrap();
        let b = other.get_session("b-creating").await.unwrap().unwrap();
        assert_eq!(a.state, SessionState::Interrupted);
        assert_eq!(b.state, SessionState::Interrupted);
    }

    #[tokio::test]
    async fn the_sessions_api_reports_parent_and_owner_for_clients_to_render_the_tree() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        let client = client();
        store
            .create_session(&session("root-1"), TEST_USER)
            .await
            .unwrap();
        store
            .create_session(&child_session("child-1", "root-1"), TEST_USER)
            .await
            .unwrap();

        let sessions: Value = client
            .get(format!("http://{addr}/api/v1/teams/team-a/sessions"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let sessions = sessions.as_array().unwrap();
        let root = sessions
            .iter()
            .find(|s| s["id"] == "root-1")
            .expect("the root session is listed");
        assert_eq!(root["parent_id"], serde_json::Value::Null);
        assert_eq!(root["owner_id"], "root-1", "a root session owns itself");
        let child = sessions
            .iter()
            .find(|s| s["id"] == "child-1")
            .expect("the child session is listed");
        assert_eq!(child["parent_id"], "root-1");
        assert_eq!(child["owner_id"], "root-1");

        let detail: Value = client
            .get(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/child-1"
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(detail["parent_id"], "root-1");
        assert_eq!(detail["owner_id"], "root-1");
    }

    #[tokio::test]
    async fn a_child_session_accepts_no_user_messages() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        let client = client();
        store
            .create_session(&session("root-1"), TEST_USER)
            .await
            .unwrap();
        store
            .create_session(&child_session("child-1", "root-1"), TEST_USER)
            .await
            .unwrap();

        let response = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/child-1/messages"
            ))
            .json(&json!({ "content": "hello" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(error_code(response).await, "child_is_watch_only");
        assert!(
            store.messages("child-1", true).await.unwrap().is_empty(),
            "a refused message records nothing"
        );

        // The owner keeps accepting input.
        let response = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/root-1/messages"
            ))
            .json(&json!({ "content": "hello" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(store.messages("root-1", true).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn mutating_endpoints_refuse_a_child_session() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        let client = client();
        store
            .create_session(&session("root-1"), TEST_USER)
            .await
            .unwrap();
        store
            .create_session(&child_session("child-1", "root-1"), TEST_USER)
            .await
            .unwrap();

        // interrupt, permission, and persona are user actions, and a child
        // is watch-only: every one is refused. Stop is not in the set: S8's
        // cascade lets a stop remove a child's subtree.
        let refused: Vec<(&str, reqwest::Response)> = vec![
            ("interrupt", {
                client
                    .post(format!(
                        "http://{addr}/api/v1/teams/team-a/sessions/child-1/interrupt"
                    ))
                    .send()
                    .await
                    .unwrap()
            }),
            ("permission", {
                client
                    .patch(format!(
                        "http://{addr}/api/v1/teams/team-a/sessions/child-1"
                    ))
                    .json(&json!({ "permission": "read_only" }))
                    .send()
                    .await
                    .unwrap()
            }),
            ("persona", {
                client
                    .patch(format!(
                        "http://{addr}/api/v1/teams/team-a/sessions/child-1"
                    ))
                    .json(&json!({ "persona": "coder" }))
                    .send()
                    .await
                    .unwrap()
            }),
        ];
        for (action, response) in refused {
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "{action} on a child session must be refused"
            );
            assert_eq!(error_code(response).await, "child_is_watch_only");
        }

        let child = store
            .get_session("child-1")
            .await
            .unwrap()
            .expect("the refused actions left the child stored");
        assert_eq!(child.state, SessionState::Creating, "no action touched it");
        assert_eq!(
            child.interrupt_cause, None,
            "a refused interrupt records no cause"
        );

        // Stop cascades: stopping this child (which has no subtree of its
        // own) removes its row.
        let response = client
            .delete(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/child-1"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(
            store.get_session("child-1").await.unwrap().is_none(),
            "stopping a child removes its row"
        );

        // The owner keeps accepting the same actions.
        let response = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/root-1/interrupt"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let response = client
            .patch(format!("http://{addr}/api/v1/teams/team-a/sessions/root-1"))
            .json(&json!({ "permission": "read_only" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }

    #[test]
    fn wants_tunnel_upgrade_accepts_the_bosun_tunnel_protocol() {
        let req = HttpRequest::builder()
            .header(header::CONNECTION, "upgrade")
            .header(header::UPGRADE, "bosun-tunnel")
            .body(Body::empty())
            .unwrap();
        assert!(wants_tunnel_upgrade(&req));

        let plain = HttpRequest::builder().body(Body::empty()).unwrap();
        assert!(!wants_tunnel_upgrade(&plain));

        let ws = HttpRequest::builder()
            .header(header::CONNECTION, "upgrade")
            .header(header::UPGRADE, "websocket")
            .body(Body::empty())
            .unwrap();
        assert!(!wants_tunnel_upgrade(&ws));
    }

    #[tokio::test]
    async fn tunnel_route_carries_the_upgrade() {
        use http_body_util::BodyExt;

        let backend_addr = stub_backend().await;
        let session_id = uuid::Uuid::new_v4().to_string();

        let state = test_state().await;
        state
            .store
            .create_session(
                &Session {
                    id: session_id.clone(),
                    node: "n1".into(),
                    repo_url: None,
                    git_ref: None,
                    dir: "/tmp/x".into(),
                    model: "test".into(),
                    persona: Some("coder".into()),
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
        let token = enrol_test_node(state.directory.pool(), TEST_TEAM, "n1").await;
        let addr = serve(state.clone()).await;

        let stream = TcpStream::connect(addr).await.unwrap();
        let (mut sender, conn) =
            http1::handshake::<_, http_body_util::Empty<bytes::Bytes>>(TokioIo::new(stream))
                .await
                .unwrap();
        tokio::spawn(async move {
            let _ = conn.with_upgrades().await;
        });
        let request = HttpRequest::builder()
            .method("GET")
            .uri("/node/v1/tunnel/n1")
            .header(header::HOST, addr.to_string())
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONNECTION, "upgrade")
            .header(header::UPGRADE, "bosun-tunnel")
            .body(http_body_util::Empty::<bytes::Bytes>::new())
            .unwrap();
        let response = sender.send_request(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);

        // The test owns the node side of the upgraded connection: relay every
        // opened logical connection to the stub backend.
        let upgraded = hyper::upgrade::on(response).await.unwrap();
        let (node_tunnel, mut opens) = Tunnel::new(TokioIo::new(upgraded));
        tokio::spawn(async move {
            while let Some(event) = opens.recv().await {
                let tunnel = node_tunnel.clone();
                tokio::spawn(async move {
                    let mut backend = TcpStream::connect(backend_addr).await.unwrap();
                    let mut logical = tunnel.attach(event.conn_id, event.rx).unwrap();
                    let _ = tokio::io::copy_bidirectional(&mut backend, &mut logical).await;
                });
            }
        });

        // The control plane registers the node's tunnel after the 101; a
        // request opened on it for the session then reaches the relayed
        // backend.
        let tunnels = state.tunnels.clone();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let stream = match tunnels.open(&state.team, "n1", &session_id).await {
                Ok(stream) => stream,
                Err(TunnelError::NoTunnel { .. }) if tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    continue;
                }
                Err(TunnelError::NoTunnel { .. }) => {
                    panic!("the tunnel never registered after the 101");
                }
                Err(TunnelError::TunnelClosed { .. }) => panic!("the tunnel closed"),
            };
            let (mut sender, conn) =
                http1::handshake::<_, http_body_util::Empty<bytes::Bytes>>(TokioIo::new(stream))
                    .await
                    .unwrap();
            tokio::spawn(async move {
                let _ = conn.with_upgrades().await;
            });
            let request = HttpRequest::builder()
                .method("GET")
                .uri("/")
                .header(header::HOST, "executor")
                .body(http_body_util::Empty::<bytes::Bytes>::new())
                .unwrap();
            let response =
                tokio::time::timeout(Duration::from_secs(5), sender.send_request(request))
                    .await
                    .expect("the request through the tunnel timed out")
                    .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = response.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(&body[..], b"ok");
            break;
        }
    }

    const LISTED_ORIGIN: &str = "http://localhost:1420";

    /// Serves a state that allows `origins`, and returns the state with the
    /// address, so its database lives as long as the caller holds it.
    async fn serve_with_cors_origins(origins: &[&str]) -> (SocketAddr, TestState) {
        let mut state = test_state().await;
        Arc::get_mut(&mut state.state)
            .expect("a new state has one owner")
            .cors_origins = origins.iter().map(|origin| origin.to_string()).collect();
        (serve(state.clone()).await, state)
    }

    /// A browser's preflight for a cross-origin POST with a JSON body.
    async fn preflight(addr: SocketAddr, path: &str, origin: &str) -> reqwest::Response {
        client()
            .request(Method::OPTIONS, format!("http://{addr}{path}"))
            .header(header::ORIGIN, origin)
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
            .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "content-type")
            .send()
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_preflight_from_a_listed_origin_is_allowed_on_the_client_api() {
        let (addr, _state) = serve_with_cors_origins(&[LISTED_ORIGIN]).await;
        let response = preflight(addr, "/api/v1/teams/team-a/sessions", LISTED_ORIGIN).await;
        assert_eq!(response.status(), StatusCode::OK);
        let headers = response.headers();
        assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_ORIGIN], LISTED_ORIGIN);
        let methods = headers[header::ACCESS_CONTROL_ALLOW_METHODS]
            .to_str()
            .unwrap();
        for method in ["GET", "POST", "PUT", "PATCH", "DELETE"] {
            assert!(methods.contains(method), "{methods}");
        }
        let allowed = headers[header::ACCESS_CONTROL_ALLOW_HEADERS]
            .to_str()
            .unwrap();
        assert!(allowed.contains("content-type"), "{allowed}");

        // The streams are plain GETs, so an EventSource from the listed
        // origin needs the allow header on the answer itself.
        let response = client()
            .get(format!("http://{addr}/api/v1/teams/team-a/trees"))
            .header(header::ORIGIN, LISTED_ORIGIN)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            LISTED_ORIGIN
        );
    }

    #[tokio::test]
    async fn the_client_api_errors_answer_a_listed_origin() {
        let (addr, _state) = serve_with_cors_origins(&[LISTED_ORIGIN]).await;
        let client = client();
        for (path, code) in [
            ("/api/v1/nope", "not_found"),
            ("/api/v1/", "not_found"),
            ("/api/v1", "not_found"),
            ("/api/v1/teams/team-a/sessions/ghost", "session_not_found"),
        ] {
            let response = client
                .get(format!("http://{addr}{path}"))
                .header(header::ORIGIN, LISTED_ORIGIN)
                .send()
                .await
                .unwrap();
            assert_eq!(
                response.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN),
                Some(&HeaderValue::from_static(LISTED_ORIGIN)),
                "{path}"
            );
            assert_eq!(error_code(response).await, code, "{path}");
        }
        let response = preflight(addr, "/api/v1/nope", LISTED_ORIGIN).await;
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            LISTED_ORIGIN
        );
    }

    #[tokio::test]
    async fn an_event_stream_may_resend_its_last_event_id() {
        let (addr, _state) = serve_with_cors_origins(&[LISTED_ORIGIN]).await;
        let response = client()
            .request(
                Method::OPTIONS,
                format!("http://{addr}/api/v1/teams/team-a/trees"),
            )
            .header(header::ORIGIN, LISTED_ORIGIN)
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
            .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "last-event-id")
            .send()
            .await
            .unwrap();
        let allowed = response.headers()[header::ACCESS_CONTROL_ALLOW_HEADERS]
            .to_str()
            .unwrap();
        assert!(allowed.contains("last-event-id"), "{allowed}");
    }

    #[tokio::test]
    async fn a_preflight_from_an_unlisted_origin_gets_no_allow_headers() {
        let (addr, _state) = serve_with_cors_origins(&[LISTED_ORIGIN]).await;
        let response =
            preflight(addr, "/api/v1/teams/team-a/sessions", "http://evil.example").await;
        assert!(
            !response
                .headers()
                .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        );
    }

    #[tokio::test]
    async fn the_node_routes_never_carry_cors_headers() {
        let (addr, _state) = serve_with_cors_origins(&[LISTED_ORIGIN]).await;
        let response = preflight(addr, "/node/v1/poll", LISTED_ORIGIN).await;
        assert!(
            !response
                .headers()
                .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        );
    }

    #[tokio::test]
    async fn no_cors_origins_means_no_cors_headers() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let response = preflight(addr, "/api/v1/teams/team-a/sessions", LISTED_ORIGIN).await;
        assert!(
            !response
                .headers()
                .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        );
    }

    #[tokio::test]
    async fn the_front_end_serves_outside_the_api_and_the_client_api_still_answers() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let client = client();
        for path in ["/", "/work", "/work/s/abc", "/ui/main.js"] {
            let response = client
                .get(format!("http://{addr}{path}"))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                "text/html; charset=utf-8",
                "{path}"
            );
            assert!(
                response
                    .headers()
                    .contains_key(bosun_common::types::X_BOSUN_VERSION),
                "{path}"
            );
            let page = response.text().await.unwrap();
            assert!(page.contains(r#"name="bosun-version""#), "{path}");
        }
        let response = client
            .post(format!("http://{addr}/api/v1/viewport-report"))
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(error_code(response).await, "not_found");
        for path in [
            "/api/v1/teams/team-a/sessions",
            "/api/v1/teams/team-a/trees",
            "/api/v1/teams/team-a/nodes",
            "/api/v1/push/key",
            "/api/v1/schema.json",
        ] {
            let response = client
                .get(format!("http://{addr}{path}"))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
        }
        let schema: Value = client
            .get(format!("http://{addr}/api/v1/schema.json"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(schema["$defs"]["ViewportReport"].is_null());
    }

    #[tokio::test]
    async fn the_personas_endpoint_lists_the_catalog_with_the_default_marked() {
        let state = state_with_personas(
            &["alpha"],
            &[("coder", "alpha"), ("reviewer", "alpha")],
            Some("coder"),
        )
        .await;
        let addr = serve(state.clone()).await;
        let client = client();

        let personas: Value = client
            .get(format!("http://{addr}/api/v1/teams/team-a/personas"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let personas = personas.as_array().unwrap();
        let names: Vec<&str> = personas
            .iter()
            .map(|p| p["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["coder", "reviewer"], "personas come in name order");
        let coder = personas
            .iter()
            .find(|p| p["name"] == "coder")
            .expect("the coder persona is listed");
        assert_eq!(coder["default"], true, "the default persona is marked");
        assert_eq!(coder["model"], "alpha");
        assert_eq!(coder["permission"], "read_write");
        let reviewer = personas
            .iter()
            .find(|p| p["name"] == "reviewer")
            .expect("the reviewer persona is listed");
        assert_eq!(reviewer["default"], false);
    }

    #[tokio::test]
    async fn the_auth_providers_endpoint_lists_only_providers_in_service() {
        use crate::identity::tests::StubDiscovery;
        use crate::identity::tests::github_settings;
        use crate::identity::tests::oidc_settings;
        use crate::identity::tests::stub_oidc;

        let valid = stub_oidc(StubDiscovery::Valid).await;
        let failing = stub_oidc(StubDiscovery::Failing).await;
        let providers = IdentityProviders::discover(
            &client(),
            vec![
                oidc_settings("corp", &valid),
                oidc_settings("down", &failing),
                github_settings("gh"),
            ],
            crate::identity::GITHUB_WEB_URL,
            crate::identity::GITHUB_API_URL,
        )
        .await;
        let state = test_state_with(None, providers, SignIn::default()).await;
        let addr = serve(state.clone()).await;

        let response = signed_get(format!("http://{addr}/api/v1/auth/providers"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let listed: Value = response.json().await.unwrap();
        assert_eq!(
            listed,
            json!([
                {"id": "corp", "kind": "oidc", "name": "corp name"},
                {"id": "gh", "kind": "github", "name": "GitHub"},
            ])
        );
    }

    #[tokio::test]
    async fn the_personas_endpoint_is_empty_without_a_catalog() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let client = client();

        let response = client
            .get(format!("http://{addr}/api/v1/teams/team-a/personas"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let personas: Value = response.json().await.unwrap();
        assert_eq!(
            personas.as_array().unwrap().len(),
            0,
            "an empty catalog lists no personas"
        );
    }

    #[tokio::test]
    async fn poll_response_carries_the_control_plane_version() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let client = enrolled_node_client(&state, "node-1").await;

        // A queued command makes the poll answer immediately instead of
        // holding for the queue's timeout.
        let (reply, _reply_rx) = oneshot::channel();
        state.commands.enqueue(
            &state.team,
            "node-1",
            NodeCommand::Stop {
                id: 1,
                session_id: "s1".into(),
            },
            Some(reply),
        );

        let response = client
            .post(format!("http://{addr}/node/v1/poll"))
            .json(&json!({
                "node_name": "node-1",
                "status": "up",
                "version": "0.5.5",
                "result": null
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            response
                .headers()
                .get(bosun_common::types::X_BOSUN_VERSION)
                .and_then(|value| value.to_str().ok()),
            Some(bosun_common::version::VERSION),
            "every response carries the control-plane version"
        );
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["version"], bosun_common::version::VERSION);
    }

    #[tokio::test]
    async fn each_node_counts_its_sessions_that_have_not_stopped() {
        let state = test_state().await;
        enrol_test_node(state.directory.pool(), TEST_TEAM, "n1").await;
        enrol_test_node(state.directory.pool(), TEST_TEAM, "n2").await;
        for node in ["n1", "n2"] {
            state.registry.upsert(
                &state.team,
                node,
                "0.5.5",
                UpdateStatus::default(),
                SystemTime::now(),
            );
        }
        let mut stopped = session("s3");
        stopped.state = SessionState::Stopped;
        let mut elsewhere = session("s4");
        elsewhere.node = "gone".into();
        for each in [session("s1"), child_session("s2", "s1"), stopped, elsewhere] {
            state.store.create_session(&each, TEST_USER).await.unwrap();
        }
        let addr = serve(state.clone()).await;

        let nodes: Value = signed_get(format!("http://{addr}/api/v1/teams/team-a/nodes"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(nodes[0]["name"], "n1");
        assert_eq!(nodes[0]["sessions"], 2);
        assert_eq!(nodes[1]["sessions"], 0);
    }

    #[tokio::test]
    async fn poll_records_the_node_version_in_the_registry() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let node = enrolled_node_client(&state, "node-1").await;

        let (reply, _reply_rx) = oneshot::channel();
        state.commands.enqueue(
            &state.team,
            "node-1",
            NodeCommand::Stop {
                id: 1,
                session_id: "s1".into(),
            },
            Some(reply),
        );

        let response = node
            .post(format!("http://{addr}/node/v1/poll"))
            .json(&json!({
                "node_name": "node-1",
                "status": "up",
                "version": "0.9.0",
                "result": null
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let nodes: Value = client()
            .get(format!("http://{addr}/api/v1/teams/team-a/nodes"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(nodes[0]["name"], "node-1");
        assert_eq!(nodes[0]["version"], "0.9.0");
    }

    #[tokio::test]
    async fn poll_records_the_node_update_status_in_the_registry() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let node_1 = enrolled_node_client(&state, "node-1").await;
        let node_2 = enrolled_node_client(&state, "node-2").await;

        let (reply, _reply_rx) = oneshot::channel();
        state.commands.enqueue(
            &state.team,
            "node-1",
            NodeCommand::Stop {
                id: 1,
                session_id: "s1".into(),
            },
            Some(reply),
        );
        node_1
            .post(format!("http://{addr}/node/v1/poll"))
            .json(&json!({
                "node_name": "node-1",
                "status": "up",
                "version": "0.5.5",
                "update_status": {"failed": "checksum mismatch"},
                "result": null
            }))
            .send()
            .await
            .unwrap();

        let (reply, _reply_rx) = oneshot::channel();
        state.commands.enqueue(
            &state.team,
            "node-2",
            NodeCommand::Stop {
                id: 1,
                session_id: "s1".into(),
            },
            Some(reply),
        );
        node_2
            .post(format!("http://{addr}/node/v1/poll"))
            .json(&json!({
                "node_name": "node-2",
                "status": "up",
                "version": "0.5.5",
                "update_status": "disabled",
                "result": null
            }))
            .send()
            .await
            .unwrap();

        let nodes: Value = client()
            .get(format!("http://{addr}/api/v1/teams/team-a/nodes"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(nodes[0]["update_status"]["failed"], "checksum mismatch");
        assert_eq!(nodes[1]["update_status"], "disabled");
    }

    /// A poll from `node_name` that a queued command answers at once.
    async fn poll_once(
        state: &TestState,
        addr: SocketAddr,
        client: &reqwest::Client,
        node_name: &str,
    ) -> reqwest::Response {
        let (reply, _reply_rx) = oneshot::channel();
        state.commands.enqueue(
            &state.team,
            node_name,
            NodeCommand::Stop {
                id: 1,
                session_id: "s1".into(),
            },
            Some(reply),
        );
        client
            .post(format!("http://{addr}/node/v1/poll"))
            .json(&json!({ "node_name": node_name, "status": "up", "result": null }))
            .send()
            .await
            .unwrap()
    }

    /// Opens the tunnel of the node `name` with `token`, as a node does, and
    /// returns the node's end of it.
    async fn open_node_tunnel(addr: SocketAddr, name: &str, token: &str) -> Tunnel {
        dial_node_tunnel(addr, name, token).await.0
    }

    /// Opens the tunnel of the node `name` with `token`, as
    /// [`open_node_tunnel`] does, and answers every tool call on it with
    /// `{"team": team}`, so a test can tell which node a call reached.
    async fn answering_node_tunnel(addr: SocketAddr, name: &str, token: &str, team: &'static str) {
        answering_node_tunnel_with(addr, name, token, json!({ "team": team })).await;
    }

    /// [`answering_node_tunnel`], answering every tool call with `content`.
    async fn answering_node_tunnel_with(addr: SocketAddr, name: &str, token: &str, content: Value) {
        let (tunnel, mut opens) = dial_node_tunnel(addr, name, token).await;
        tokio::spawn(async move {
            while let Some(event) = opens.recv().await {
                let Some(mut conn) = tunnel.attach(event.conn_id, event.rx) else {
                    continue;
                };
                let content = content.clone();
                tokio::spawn(async move {
                    if let Ok(Some(ToolOp::Call { .. })) =
                        read_tool_frame::<_, ToolOp>(&mut conn).await
                    {
                        let reply = ToolMsg::Result { content };
                        let _ = write_tool_frame(&mut conn, &reply).await;
                    }
                });
            }
        });
    }

    /// The node's end of the tunnel of the node `name`, and the connections
    /// the control plane opens on it.
    async fn dial_node_tunnel(
        addr: SocketAddr,
        name: &str,
        token: &str,
    ) -> (
        Tunnel,
        tokio::sync::mpsc::UnboundedReceiver<bosun_common::tunnel::OpenEvent>,
    ) {
        let stream = TcpStream::connect(addr).await.unwrap();
        let (mut sender, conn) =
            http1::handshake::<_, http_body_util::Empty<Bytes>>(TokioIo::new(stream))
                .await
                .unwrap();
        tokio::spawn(async move {
            let _ = conn.with_upgrades().await;
        });
        let request = HttpRequest::builder()
            .method("GET")
            .uri(format!("/node/v1/tunnel/{name}"))
            .header(header::HOST, addr.to_string())
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONNECTION, "upgrade")
            .header(header::UPGRADE, "bosun-tunnel")
            .body(http_body_util::Empty::<Bytes>::new())
            .unwrap();
        let response = sender.send_request(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
        let upgraded = hyper::upgrade::on(response).await.unwrap();
        Tunnel::new(TokioIo::new(upgraded))
    }

    /// Makes `user-2` a member, not an admin, of `TEST_TEAM` and returns the
    /// cookie that signs them in.
    async fn sign_in_a_member(state: &TestState) -> String {
        signed_in_user(
            &state.test_store.database.pool,
            "user-2",
            "team-b",
            "token-b",
        )
        .await;
        state
            .test_store
            .database
            .pool
            .get()
            .await
            .unwrap()
            .execute(
                "INSERT INTO members (team_id, user_id, role) VALUES ('team-a', 'user-2', 'member')",
                &[],
            )
            .await
            .unwrap();
        session_cookie("token-b")
    }

    #[tokio::test]
    async fn an_admin_enrols_a_node_that_then_polls_with_its_token() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;

        let enrolment: Value = client()
            .post(format!("http://{addr}/api/v1/teams/team-a/nodes/enrolment"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let token = enrolment["token"].as_str().unwrap();
        assert_eq!(
            enrolment["command"],
            format!("bosun node --config node.toml --join {token}")
        );
        let expires = enrolment["expires_at_secs"].as_i64().unwrap();
        assert!((expires - now_secs() - ENROLMENT_TOKEN_SECS).abs() <= 5);

        let response = reqwest::Client::new()
            .post(format!("http://{addr}/node/v1/enrol"))
            .json(&json!({ "token": token, "node_name": "alpha" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let enrolled: EnrolResponse = response.json().await.unwrap();
        assert_eq!(enrolled.team_id, TEST_TEAM);

        let response = poll_once(&state, addr, &node_client(&enrolled.node_token), "alpha").await;
        assert_eq!(response.status(), StatusCode::OK);
        let node = state
            .registry
            .node(&state.team, "alpha", SystemTime::now())
            .expect("the enrolled node is up after its poll");
        assert_eq!(node.name, "alpha");
    }

    #[tokio::test]
    async fn an_enrolment_with_a_bad_token_or_a_taken_name_is_refused() {
        let state = test_state().await;
        enrol_test_node(state.directory.pool(), TEST_TEAM, "alpha").await;
        let token = state
            .directory
            .create_enrolment_token(&state.team, TEST_USER, now_secs() + ENROLMENT_TOKEN_SECS)
            .await
            .unwrap();
        let addr = serve(state.clone()).await;
        let enrol = async |token: &str, node_name: &str| {
            let response = reqwest::Client::new()
                .post(format!("http://{addr}/node/v1/enrol"))
                .json(&json!({ "token": token, "node_name": node_name }))
                .send()
                .await
                .unwrap();
            (response.status(), error_code(response).await)
        };

        assert_eq!(
            enrol("unknown-token", "beta").await,
            (StatusCode::FORBIDDEN, "enrolment_token_invalid".to_string())
        );
        assert_eq!(
            enrol(token.as_str(), "alpha").await,
            (StatusCode::CONFLICT, "node_name_taken".to_string())
        );
    }

    #[tokio::test]
    async fn a_poll_without_a_valid_token_for_its_node_is_refused() {
        let state = test_state().await;
        let alpha = enrol_test_node(state.directory.pool(), TEST_TEAM, "alpha").await;
        enrol_test_node(state.directory.pool(), TEST_TEAM, "beta").await;
        let addr = serve(state.clone()).await;

        for (client, node_name) in [
            (reqwest::Client::new(), "alpha"),
            (node_client("unknown-token"), "alpha"),
            (node_client(&alpha), "beta"),
        ] {
            let response = poll_once(&state, addr, &client, node_name).await;
            assert_eq!(
                (response.status(), error_code(response).await),
                (StatusCode::UNAUTHORIZED, "unauthenticated".to_string()),
                "{node_name}"
            );
        }
        assert!(
            state
                .registry
                .list(&state.team, SystemTime::now())
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_tunnel_without_a_valid_token_for_its_node_is_refused() {
        let state = test_state().await;
        let alpha = enrol_test_node(state.directory.pool(), TEST_TEAM, "alpha").await;
        enrol_test_node(state.directory.pool(), TEST_TEAM, "beta").await;
        let addr = serve(state.clone()).await;

        for (client, node_name) in [
            (reqwest::Client::new(), "alpha"),
            (node_client("unknown-token"), "alpha"),
            (node_client(&alpha), "beta"),
        ] {
            let response = client
                .get(format!("http://{addr}/node/v1/tunnel/{node_name}"))
                .header(header::CONNECTION, "upgrade")
                .header(header::UPGRADE, "bosun-tunnel")
                .send()
                .await
                .unwrap();
            assert_eq!(
                (response.status(), error_code(response).await),
                (StatusCode::UNAUTHORIZED, "unauthenticated".to_string()),
                "{node_name}"
            );
        }
        assert!(!state.tunnels.has_tunnel(&state.team, "alpha"));
        assert!(!state.tunnels.has_tunnel(&state.team, "beta"));
    }

    #[tokio::test]
    async fn a_removed_node_loses_its_registry_entry_its_tunnel_and_its_token() {
        let state = test_state().await;
        let token = enrol_test_node(state.directory.pool(), TEST_TEAM, "alpha").await;
        let addr = serve(state.clone()).await;
        let node = node_client(&token);
        let node_tunnel = open_node_tunnel(addr, "alpha", &token).await;
        wait_for("the tunnel to register", || async {
            state.tunnels.has_tunnel(&state.team, "alpha")
        })
        .await;
        assert_eq!(
            poll_once(&state, addr, &node, "alpha").await.status(),
            StatusCode::OK
        );

        let response = client()
            .delete(format!("http://{addr}/api/v1/teams/team-a/nodes/alpha"))
            .send()
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(
            state
                .registry
                .list(&state.team, SystemTime::now())
                .is_empty()
        );
        assert!(!state.tunnels.has_tunnel(&state.team, "alpha"));
        tokio::time::timeout(Duration::from_secs(5), node_tunnel.closed())
            .await
            .expect("the node's end of the tunnel must close");
        let response = poll_once(&state, addr, &node, "alpha").await;
        assert_eq!(
            (response.status(), error_code(response).await),
            (StatusCode::UNAUTHORIZED, "unauthenticated".to_string())
        );
        let response = client()
            .delete(format!("http://{addr}/api/v1/teams/team-a/nodes/alpha"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            (response.status(), error_code(response).await),
            (StatusCode::NOT_FOUND, "node_not_found".to_string())
        );
    }

    #[tokio::test]
    async fn a_node_removed_while_its_poll_is_held_gets_no_command() {
        let state = test_state().await;
        let token = enrol_test_node(state.directory.pool(), TEST_TEAM, "alpha").await;
        let addr = serve(state.clone()).await;
        let held = tokio::spawn(async move {
            node_client(&token)
                .post(format!("http://{addr}/node/v1/poll"))
                .json(&json!({ "node_name": "alpha", "status": "up", "result": null }))
                .send()
                .await
                .unwrap()
        });
        wait_for("the poll to be held", || async {
            state
                .registry
                .node(&state.team, "alpha", SystemTime::now())
                .is_some()
        })
        .await;

        let response = client()
            .delete(format!("http://{addr}/api/v1/teams/team-a/nodes/alpha"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        state.commands.enqueue(
            &state.team,
            "alpha",
            NodeCommand::Stop {
                id: 1,
                session_id: "s1".into(),
            },
            None,
        );

        let response = held.await.unwrap();
        assert_eq!(
            (response.status(), error_code(response).await),
            (StatusCode::UNAUTHORIZED, "unauthenticated".to_string())
        );
        assert!(
            state
                .registry
                .list(&state.team, SystemTime::now())
                .is_empty()
        );
        assert!(!state.commands.pending(&state.team, "alpha"));
    }

    #[tokio::test]
    async fn an_enrolment_with_an_invalid_node_name_is_refused() {
        let state = test_state().await;
        let token = state
            .directory
            .create_enrolment_token(&state.team, TEST_USER, now_secs() + ENROLMENT_TOKEN_SECS)
            .await
            .unwrap();
        let addr = serve(state.clone()).await;
        let too_long = "a".repeat(MAX_NODE_NAME_BYTES + 1);

        for node_name in ["", "has space", "slash/name", "nödé", too_long.as_str()] {
            let response = reqwest::Client::new()
                .post(format!("http://{addr}/node/v1/enrol"))
                .json(&json!({ "token": token.as_str(), "node_name": node_name }))
                .send()
                .await
                .unwrap();
            assert_eq!(
                (response.status(), error_code(response).await),
                (StatusCode::BAD_REQUEST, "node_name_invalid".to_string()),
                "{node_name}"
            );
        }
        let response = reqwest::Client::new()
            .post(format!("http://{addr}/node/v1/enrol"))
            .json(&json!({ "token": token.as_str(), "node_name": "Node_1.example-a" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn a_member_who_is_not_an_admin_cannot_enrol_or_remove_a_node() {
        let state = test_state().await;
        enrol_test_node(state.directory.pool(), TEST_TEAM, "alpha").await;
        let member = sign_in_a_member(&state).await;
        let addr = serve(state.clone()).await;

        for (method, path) in [("POST", "/nodes/enrolment"), ("DELETE", "/nodes/alpha")] {
            assert_eq!(
                team_route(addr, method, TEST_TEAM, path, Some(&member)).await,
                (StatusCode::FORBIDDEN, "forbidden".to_string()),
                "{method} {path}"
            );
        }
        assert_eq!(
            state.directory.team_nodes(&state.team).await.unwrap().len(),
            1
        );
    }

    /// The test state with a second team, `team-b`, whose admin signs in
    /// with the returned cookie, and that team's store.
    async fn with_team_b(state: &TestState) -> (TeamStore, String) {
        signed_in_user(
            &state.test_store.database.pool,
            "user-2",
            "team-b",
            "token-b",
        )
        .await;
        let store = TeamStore::for_team(
            state.directory.pool().clone(),
            &test_master_key(),
            TeamId::trusted("team-b".to_string()).unwrap(),
        );
        (store, session_cookie("token-b"))
    }

    /// The `Dev` directories a fake node was asked to open.
    fn dev_dirs(seen: &Mutex<Vec<NodeCommand>>) -> Vec<PathBuf> {
        seen.lock()
            .unwrap()
            .iter()
            .filter_map(|command| match command {
                NodeCommand::Dev { dir, .. } => Some(dir.clone()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn each_team_runs_its_sessions_only_on_its_own_nodes() {
        let state = state_with_personas(&["test"], &[("coder", "test")], Some("coder")).await;
        let (_, team_b_cookie) = with_team_b(&state).await;
        let addr = serve(state.clone()).await;
        let seen_a = start_fake_node_in(&state, addr, TEST_TEAM, "alpha").await;
        let seen_b = start_fake_node_in(&state, addr, "team-b", "alpha").await;
        let seen_b_beta = start_fake_node_in(&state, addr, "team-b", "beta").await;
        let create = async |cookie: &str, body: Value| {
            reqwest::Client::new()
                .post(format!(
                    "http://{addr}/api/v1/teams/{}/sessions",
                    if cookie == team_b_cookie {
                        "team-b"
                    } else {
                        TEST_TEAM
                    }
                ))
                .header(header::COOKIE, cookie)
                .json(&body)
                .send()
                .await
                .unwrap()
        };
        let team_a_cookie = session_cookie(TEST_SESSION_TOKEN);

        let response = create(
            &team_a_cookie,
            json!({ "node": "alpha", "source": { "dir": { "path": "/work/a" } } }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let response = create(
            &team_b_cookie,
            json!({ "node": "alpha", "source": { "dir": { "path": "/work/b" } } }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(dev_dirs(&seen_a), [PathBuf::from("/work/a")]);
        assert_eq!(dev_dirs(&seen_b), [PathBuf::from("/work/b")]);

        // Team B's `beta` is up and idle, but team A cannot name it.
        let response = create(
            &team_a_cookie,
            json!({ "node": "beta", "source": { "dir": { "path": "/work/a" } } }),
        )
        .await;
        assert_eq!(
            (response.status(), error_code(response).await),
            (StatusCode::NOT_FOUND, "node_not_found".to_string())
        );

        // Team A's `alpha` has a session and team B's `beta` has none, so
        // only a choice among team A's nodes picks `alpha`.
        let response = create(
            &team_a_cookie,
            json!({ "source": { "clone": { "repo_url": "https://example.com/repo" } } }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let session: Session = response.json().await.unwrap();
        assert_eq!(session.node, "alpha");
        assert!(seen_b_beta.lock().unwrap().is_empty());
        assert_eq!(seen_b.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_tool_call_reaches_the_node_of_its_sessions_team() {
        let state = test_state().await;
        let (team_b, _) = with_team_b(&state).await;
        let mut on_alpha = session("s1");
        on_alpha.node = "alpha".into();
        state
            .store
            .create_session(&on_alpha, TEST_USER)
            .await
            .unwrap();
        team_b.create_session(&on_alpha, "user-2").await.unwrap();
        let token_a = enrol_test_node(state.directory.pool(), TEST_TEAM, "alpha").await;
        let token_b = enrol_test_node(state.directory.pool(), "team-b", "alpha").await;
        let addr = serve(state.clone()).await;

        // Team B's node dials in after team A's, so a registry keyed by name
        // alone would hand it team A's calls.
        answering_node_tunnel(addr, "alpha", &token_a, TEST_TEAM).await;
        wait_for("team A's tunnel to register", || async {
            state.tunnels.has_tunnel(&state.team, "alpha")
        })
        .await;
        answering_node_tunnel(addr, "alpha", &token_b, "team-b").await;
        wait_for("team B's tunnel to register", || async {
            state.tunnels.has_tunnel(team_b.team_id(), "alpha")
        })
        .await;
        let reached = async |store: &TeamStore| {
            crate::tools::call_executor(&state.tunnels, store, "s1", "file_read", &json!({}))
                .await
                .map(|outcome| outcome.content["team"].clone())
        };

        assert_eq!(reached(&state.store).await.unwrap(), TEST_TEAM);
        assert_eq!(reached(&team_b).await.unwrap(), "team-b");

        let response = client()
            .delete(format!("http://{addr}/api/v1/teams/team-a/nodes/alpha"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(reached(&state.store).await.is_err());
        assert_eq!(reached(&team_b).await.unwrap(), "team-b");
    }

    #[tokio::test]
    async fn a_node_of_another_team_takes_none_of_the_commands_of_a_node_of_the_same_name() {
        let state = test_state().await;
        let (team_b, _) = with_team_b(&state).await;
        let team_b = team_b.team_id().clone();
        let token_a = enrol_test_node(state.directory.pool(), TEST_TEAM, "alpha").await;
        let token_b = enrol_test_node(state.directory.pool(), "team-b", "alpha").await;
        let addr = serve(state.clone()).await;
        assert_eq!(
            poll_once(&state, addr, &node_client(&token_a), "alpha")
                .await
                .status(),
            StatusCode::OK
        );
        let (reply, _reply_rx) = oneshot::channel();
        state.commands.enqueue(
            &state.team,
            "alpha",
            NodeCommand::Stop {
                id: 1,
                session_id: "team-a-session".into(),
            },
            Some(reply),
        );
        state.commands.enqueue(
            &team_b,
            "alpha",
            NodeCommand::Stop {
                id: 2,
                session_id: "team-b-session".into(),
            },
            None,
        );

        let response: Value = node_client(&token_b)
            .post(format!("http://{addr}/node/v1/poll"))
            .json(&json!({
                "node_name": "alpha",
                "status": "up",
                "result": { "kind": "stop", "id": 1 },
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(response["command"]["session_id"], "team-b-session");
        assert!(
            state.commands.pending(&state.team, "alpha"),
            "team A's command and its reply channel stay for team A's node"
        );
        assert_eq!(state.registry.list(&state.team, SystemTime::now()).len(), 1);
        assert_eq!(state.registry.list(&team_b, SystemTime::now()).len(), 1);

        let response = client()
            .delete(format!("http://{addr}/api/v1/teams/team-a/nodes/alpha"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(
            state
                .registry
                .list(&state.team, SystemTime::now())
                .is_empty()
        );
        assert!(
            state
                .registry
                .node(&team_b, "alpha", SystemTime::now())
                .is_some()
        );
        assert!(state.directory.has_node(&team_b, "alpha").await.unwrap());
    }

    #[tokio::test]
    async fn an_imported_session_runs_its_next_tool_call_on_the_node_enrolled_with_its_node_name() {
        use bosun_store::import::ImportSource;
        use bosun_store::import::OLD_TABLES;
        use bosun_store::import::OldValue;

        let state = test_state().await;
        let text = |value: &str| OldValue::Text(value.to_string());
        let old_session = vec![
            text("s1"),
            text("alpha"),
            OldValue::Null,
            OldValue::Null,
            text("/work/s1"),
            text("m"),
            OldValue::Null,
            // Both stores keep the permission and the state as JSON strings.
            text("\"read_write\""),
            text("*"),
            text(""),
            text("\"waiting_for_input\""),
            OldValue::Integer(0),
            OldValue::Null,
            OldValue::Null,
            text("s1"),
            OldValue::Null,
            OldValue::Null,
            OldValue::Null,
        ];
        let sessions = OLD_TABLES
            .iter()
            .find(|table| table.name == "sessions")
            .unwrap();
        let imported = state
            .directory
            .import_store(
                &test_master_key(),
                &ImportSource {
                    path: "/data/store.db".into(),
                    size_bytes: 4096,
                },
                async |importer| importer.insert_rows(sessions, &[old_session]).await,
            )
            .await
            .unwrap()
            .team_id;
        let store = TeamStore::for_team(
            state.directory.pool().clone(),
            &test_master_key(),
            imported.clone(),
        );
        assert_eq!(
            store.get_session("s1").await.unwrap().unwrap().node,
            "alpha"
        );
        let enrolment = state
            .directory
            .create_enrolment_token(&imported, TEST_USER, now_secs() + ENROLMENT_TOKEN_SECS)
            .await
            .unwrap();
        let addr = serve(state.clone()).await;

        // The operator enrols the machine with the node name it had before
        // the upgrade.
        let enrolled: EnrolResponse = reqwest::Client::new()
            .post(format!("http://{addr}/node/v1/enrol"))
            .json(&json!({ "token": enrolment.as_str(), "node_name": "alpha" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(enrolled.team_id, imported.as_str());
        answering_node_tunnel(addr, "alpha", &enrolled.node_token, "imported").await;
        wait_for("the node's tunnel to register", || async {
            state.tunnels.has_tunnel(&imported, "alpha")
        })
        .await;

        let outcome =
            crate::tools::call_executor(&state.tunnels, &store, "s1", "file_read", &json!({}))
                .await
                .unwrap();
        assert_eq!(outcome.content["team"], "imported");
    }

    #[tokio::test]
    async fn the_nodes_route_lists_the_teams_enrolled_nodes_that_are_down_too() {
        let state = test_state().await;
        let (team_b, _) = with_team_b(&state).await;
        let token = enrol_test_node(state.directory.pool(), TEST_TEAM, "alpha").await;
        enrol_test_node(state.directory.pool(), TEST_TEAM, "beta").await;
        enrol_test_node(state.directory.pool(), "team-b", "gamma").await;
        state.registry.upsert(
            team_b.team_id(),
            "gamma",
            "0.5.5",
            UpdateStatus::default(),
            SystemTime::now(),
        );
        let addr = serve(state.clone()).await;
        assert_eq!(
            poll_once(&state, addr, &node_client(&token), "alpha")
                .await
                .status(),
            StatusCode::OK
        );

        let nodes: Value = signed_get(format!("http://{addr}/api/v1/teams/team-a/nodes"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let names: Vec<&str> = nodes
            .as_array()
            .unwrap()
            .iter()
            .map(|node| node["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["alpha", "beta"]);
        assert_eq!(nodes[0]["up"], true);
        assert!(nodes[0]["last_seen_at_secs"].is_u64());
        assert_eq!(nodes[1]["up"], false);
        assert!(nodes[1]["last_seen_at_secs"].is_null());
        assert_eq!(nodes[1]["version"], "");
    }

    /// A fake OpenAI-compatible provider: answers every chat completion with
    /// one text delta and a stop, so a wake completes a full turn.
    async fn fake_provider() -> SocketAddr {
        fake_provider_with_delay(Duration::ZERO).await
    }

    /// A fake provider that holds the first delta back for `delay`, so a test
    /// can connect to the events stream while a turn is still in flight.
    async fn fake_provider_with_delay(delay: Duration) -> SocketAddr {
        fake_provider_with_delay_and_requests(delay, Arc::new(AtomicUsize::new(0)))
            .await
            .0
    }

    /// The fake provider's address plus a counter of chat requests it has
    /// started, so a test can switch a persona while a turn is in flight.
    async fn fake_provider_with_delay_and_requests(
        delay: Duration,
        requests: Arc<AtomicUsize>,
    ) -> (SocketAddr, Arc<AtomicUsize>) {
        use axum::routing::post;

        let requests_for_server = requests.clone();
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            post(move || {
                let requests = requests_for_server.clone();
                async move { completions(delay, requests).await }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (addr, requests)
    }

    /// A fake OpenAI-compatible provider that serves one scripted completion
    /// per request, in order. Each script holds the JSON chunk payloads of
    /// one streaming answer; the closing `[DONE]` marker is appended here.
    /// Two loops need two providers, because each loop consumes its own
    /// provider's scripts.
    async fn scripted_provider(scripts: Arc<Mutex<VecDeque<Vec<Value>>>>) -> SocketAddr {
        use axum::routing::post;

        let app = axum::Router::new().route(
            "/v1/chat/completions",
            post(move || {
                let scripts = scripts.clone();
                async move { scripted_completions(scripts).await }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        addr
    }

    async fn scripted_completions(
        scripts: Arc<Mutex<VecDeque<Vec<Value>>>>,
    ) -> axum::response::Response {
        let chunks = scripts
            .lock()
            .unwrap()
            .pop_front()
            .expect("no script left for the provider call");
        let mut frames = chunks
            .into_iter()
            .map(|chunk| {
                Ok::<_, Infallible>(
                    SseEvent::default()
                        .json_data(&chunk)
                        .expect("serializing a json value cannot fail"),
                )
            })
            .collect::<Vec<_>>();
        frames.push(Ok(SseEvent::default().data("[DONE]")));
        Sse::new(futures_util::stream::iter(frames)).into_response()
    }

    /// A scripted provider whose first request is held back for `delay`
    /// before streaming, so a test can interrupt a turn while it is in
    /// flight; later requests stream at once. `requests` counts every request
    /// the provider has started.
    pub(crate) async fn delayed_scripted_provider(
        scripts: Arc<Mutex<VecDeque<Vec<Value>>>>,
        delay: Duration,
    ) -> (SocketAddr, Arc<AtomicUsize>, Arc<Mutex<Vec<Value>>>) {
        use axum::routing::post;

        let requests = Arc::new(AtomicUsize::new(0));
        let requests_for_server = requests.clone();
        // The bodies, so a test can read what a turn asked for: the counter
        // alone says a request happened, not what it carried.
        let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let bodies_for_server = bodies.clone();
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            post(move |axum::Json(body): axum::Json<Value>| {
                let scripts = scripts.clone();
                let requests = requests_for_server.clone();
                let bodies = bodies_for_server.clone();
                async move {
                    bodies.lock().unwrap().push(body);
                    let request_number = requests.fetch_add(1, Ordering::Relaxed);
                    let chunks = scripts
                        .lock()
                        .unwrap()
                        .pop_front()
                        .expect("no script left for the provider call");
                    let mut frames = chunks
                        .into_iter()
                        .map(|chunk| {
                            Ok::<_, Infallible>(
                                SseEvent::default()
                                    .json_data(&chunk)
                                    .expect("serializing a json value cannot fail"),
                            )
                        })
                        .collect::<Vec<_>>();
                    frames.push(Ok(SseEvent::default().data("[DONE]")));
                    if request_number == 0 {
                        tokio::time::sleep(delay).await;
                    }
                    Sse::new(futures_util::stream::iter(frames)).into_response()
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (addr, requests, bodies)
    }

    /// One OpenAI text chunk.
    pub(crate) fn text_chunk(text: &str) -> Value {
        json!({ "choices": [{ "index": 0, "delta": { "content": text } }] })
    }

    /// One fragment of a tool call's arguments. The first fragment of a call
    /// carries its id and name, like a real provider stream.
    fn tool_call_fragment(id: &str, name: &str, args_fragment: &str) -> Value {
        json!({ "choices": [{ "index": 0, "delta": { "tool_calls": [{
            "index": 0,
            "id": id,
            "type": "function",
            "function": { "name": name, "arguments": args_fragment },
        }] } }] })
    }

    /// One fragment of the `spawn` tool call's arguments. The first fragment
    /// of a call carries its id and name, like a real provider stream.
    fn spawn_call_fragment(with_id_name: bool, args_fragment: &str) -> Value {
        let mut function = json!({ "arguments": args_fragment });
        if with_id_name {
            function["name"] = json!("spawn");
        }
        let mut tool_call = json!({ "index": 0, "type": "function", "function": function });
        if with_id_name {
            tool_call["id"] = json!("call-1");
        }
        json!({ "choices": [{ "index": 0, "delta": { "tool_calls": [tool_call] } }] })
    }

    /// Records a root session the way creating one does once the node has
    /// prepared its directory, and starts its loop. `request` names `node`,
    /// `dir`, and optionally `persona`, `prompt` and `mcp_servers`, so a test
    /// that needs no node work gets a running session.
    pub(crate) async fn record_session(state: &TestState, request: Value) -> Value {
        let text = |key: &str| request[key].as_str().map(str::to_string);
        let (persona, config) = state.resolve_persona(&text("persona")).unwrap();
        let requested: Vec<String> =
            serde_json::from_value(request["mcp_servers"].clone()).unwrap_or_default();
        let mcp_servers = resolve_mcp_servers(&state.store, &requested).await.unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let session = Session {
            id: id.clone(),
            node: text("node").unwrap(),
            repo_url: None,
            git_ref: None,
            dir: text("dir").unwrap(),
            model: config.model.clone(),
            persona: Some(persona),
            parent_id: None,
            owner_id: id.clone(),
            permission: config.permission,
            allowed_tools: config.allowed_tools.clone(),
            mcp_servers,
            state: SessionState::Creating,
            interrupt_cause: None,
            created_at_secs: now_secs(),
            prompt: text("prompt"),
            summary: None,
        };
        start_session(state, &state.store, TEST_USER, &session)
            .await
            .unwrap();
        serde_json::to_value(state.store.get_session(&id).await.unwrap().unwrap()).unwrap()
    }

    /// A fake node: it polls the control plane, records every command it is
    /// asked to run, and answers a `Start` or a `Dev` by reporting the session
    /// in the directory it was given — or in a directory of its own making when the
    /// caller named none, as a real node does under its work directory.
    fn fake_node(
        state: &AppState,
        addr: SocketAddr,
        node_name: &'static str,
        seen: Arc<Mutex<Vec<NodeCommand>>>,
    ) -> tokio::task::JoinHandle<()> {
        fake_node_with(
            state,
            addr,
            node_name,
            seen,
            Arc::new(|| Box::pin(async {})),
        )
    }

    /// Runs before a fake node answers a `Start`, so a test can change the
    /// store while the control plane waits for the node.
    type BeforeStart = Arc<dyn Fn() -> futures_util::future::BoxFuture<'static, ()> + Send + Sync>;

    /// `fake_node`, running `before_start` before it answers each `Start`.
    fn fake_node_with(
        state: &AppState,
        addr: SocketAddr,
        node_name: &'static str,
        seen: Arc<Mutex<Vec<NodeCommand>>>,
        before_start: BeforeStart,
    ) -> tokio::task::JoinHandle<()> {
        fake_node_in(state, addr, TEST_TEAM, node_name, seen, before_start)
    }

    /// `fake_node_with`, enrolled in `team`.
    fn fake_node_in(
        state: &AppState,
        addr: SocketAddr,
        team: &'static str,
        node_name: &'static str,
        seen: Arc<Mutex<Vec<NodeCommand>>>,
        before_start: BeforeStart,
    ) -> tokio::task::JoinHandle<()> {
        let pool = state.directory.pool().clone();
        tokio::spawn(async move {
            let client = node_client(&enrol_test_node(&pool, team, node_name).await);
            let mut result: Option<CommandResult> = None;
            loop {
                let poll = json!({
                    "node_name": node_name,
                    "status": "up",
                    "version": bosun_common::version::VERSION,
                    "result": result,
                });
                let response: Value = match client
                    .post(format!("http://{addr}/node/v1/poll"))
                    .json(&poll)
                    .send()
                    .await
                {
                    Ok(response) => response.json().await.unwrap(),
                    Err(_) => break,
                };
                let Some(command) = response["command"].clone().as_object().cloned() else {
                    result = None;
                    continue;
                };
                let command: NodeCommand = serde_json::from_value(Value::Object(command)).unwrap();
                seen.lock().unwrap().push(command.clone());
                match command {
                    NodeCommand::Start {
                        ref dir,
                        ref session_id,
                        ..
                    } => {
                        before_start().await;
                        let id = command.id();
                        result = Some(CommandResult::Session {
                            id,
                            session: SessionInfo {
                                id: session_id.clone(),
                                repo_url: None,
                                git_ref: None,
                                dir: Some(dir.clone().unwrap_or_else(|| {
                                    std::path::PathBuf::from("/work").join(session_id)
                                })),
                                status: "running".into(),
                            },
                        });
                    }
                    NodeCommand::Clone {
                        ref repo_url,
                        ref git_ref,
                        ref session_id,
                        ..
                    } => {
                        // A clone lands under the node's work directory, and the
                        // node reports the repository it actually cloned.
                        let id = command.id();
                        result = Some(CommandResult::Session {
                            id,
                            session: SessionInfo {
                                id: session_id.clone(),
                                repo_url: Some(repo_url.clone()),
                                git_ref: git_ref.clone(),
                                dir: Some(std::path::PathBuf::from("/work").join(session_id)),
                                status: "running".into(),
                            },
                        });
                    }
                    NodeCommand::Dev {
                        ref dir,
                        ref session_id,
                        ..
                    } => {
                        let id = command.id();
                        result = Some(CommandResult::Session {
                            id,
                            session: SessionInfo {
                                id: session_id.clone(),
                                repo_url: None,
                                git_ref: None,
                                dir: Some(dir.clone()),
                                status: "running".into(),
                            },
                        });
                    }
                    NodeCommand::Stop { .. } => {
                        result = Some(CommandResult::Stop { id: command.id() });
                    }
                    _ => break,
                }
            }
        })
    }

    async fn completions(delay: Duration, requests: Arc<AtomicUsize>) -> axum::response::Response {
        requests.fetch_add(1, Ordering::Relaxed);
        let stream = futures_util::stream::unfold(0u8, move |step| async move {
            match step {
                0 => {
                    tokio::time::sleep(delay).await;
                    Some((
                        Ok::<_, Infallible>(
                            SseEvent::default()
                                .json_data(json!({
                                    "choices": [{ "index": 0, "delta": { "content": "hi" } }]
                                }))
                                .unwrap(),
                        ),
                        1,
                    ))
                }
                1 => Some((Ok::<_, Infallible>(SseEvent::default().data("[DONE]")), 2)),
                _ => None,
            }
        });
        Sse::new(stream).into_response()
    }

    pub(crate) fn openai_provider(addr: SocketAddr) -> Arc<dyn Provider> {
        openai_provider_with_model(addr, "test")
    }

    fn openai_provider_with_model(addr: SocketAddr, model: &str) -> Arc<dyn Provider> {
        let base_url = format!("http://{addr}");
        Arc::from(
            provider_for(
                "openai",
                model,
                Some(&base_url),
                None,
                None,
                "x",
                &reqwest::Client::new(),
            )
            .unwrap(),
        )
    }

    #[tokio::test]
    async fn create_session_then_messages_drive_the_loop() {
        let provider_addr = fake_provider().await;
        let store = test_store().await;
        let state = AppState {
            registry: Arc::new(NodeRegistry::new(Duration::from_secs(30))),
            commands: Arc::new(CommandQueue::new(Duration::from_secs(30))),
            tunnels: Arc::new(TunnelRegistry::new()),
            directory: Directory::new(store.database.pool.clone()),
            master_key: test_master_key(),
            github: dead_github(),
            loops: Arc::new(AgentRegistry::new(
                Models::fixed(
                    HashMap::from([("test".to_string(), openai_provider(provider_addr))]),
                    None,
                ),
                HashMap::new(),
            )),
            personas: HashMap::from([(
                "test".to_string(),
                PersonaConfig {
                    model: "test".into(),
                    permission: Permission::ReadWrite,
                    allowed_tools: "*".into(),
                    description: String::new(),
                    system_prompt: None,
                },
            )]),
            default_persona: Some("test".into()),
            oauth_redirect_uri: None,
            cors_origins: Vec::new(),
            parked_after_days: 3,
            identity_providers: IdentityProviders::default(),
            sign_in: SignIn::default(),
            mcp: idle_mcp(),
            mcp_oauth: McpOAuthContext::new(client(), None),
        };
        let state = TestState::new(state, store).await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        let client = client();

        let session = record_session(
            &state,
            json!({
                "node": "n1",
                "dir": "/tmp/x",
                "persona": "test",
                "prompt": "hello"
            }),
        )
        .await;
        let id = session["id"].as_str().unwrap().to_string();
        wait_for("the session to wait for input", || {
            let client = client.clone();
            let id = id.clone();
            async move {
                let sessions: Value = client
                    .get(format!("http://{addr}/api/v1/teams/team-a/sessions"))
                    .send()
                    .await
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                sessions.as_array().unwrap().iter().any(|s| {
                    s["id"].as_str() == Some(id.as_str()) && s["state"] == "waiting_for_input"
                })
            }
        })
        .await;

        let frames = read_sse_frames(
            client
                .get(format!(
                    "http://{addr}/api/v1/teams/team-a/sessions/{id}/events?after=0"
                ))
                .send()
                .await
                .unwrap(),
            |frames| {
                let has_assistant_text = frames.iter().any(|frame| {
                    let event = &frame.data["event"];
                    event["kind"] == "message"
                        && event["message"]["role"] == "assistant"
                        && event["message"]["block"]["kind"] == "text"
                        && event["message"]["block"]["text"] == "hi"
                });
                let has_waiting_state = frames.iter().any(|frame| {
                    frame.data["event"]["kind"] == "state"
                        && frame.data["event"]["state"] == "waiting_for_input"
                });
                has_assistant_text && has_waiting_state
            },
        )
        .await;
        let seqs: Vec<i64> = frames
            .iter()
            .map(|frame| frame.data["seq"].as_i64().unwrap())
            .collect();
        assert!(
            seqs.windows(2).all(|pair| pair[0] < pair[1]),
            "event seqs are strictly increasing: {seqs:?}"
        );
        assert!(
            frames.iter().all(|frame| frame.id.is_some()),
            "every durable frame carries its seq as the sse id"
        );

        let response = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/{id}/messages"
            ))
            .json(&json!({ "content": "again" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        wait_for("the second turn to answer", || {
            let store = store.clone();
            let id = id.clone();
            async move { store.messages(&id, true).await.unwrap().len() == 4 }
        })
        .await;

        wait_for("the session to wait for input", || {
            let store = store.clone();
            let id = id.clone();
            async move {
                let stored = store.get_session(&id).await.unwrap().unwrap();
                stored.state == SessionState::WaitingForInput
            }
        })
        .await;

        let response = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/{id}/interrupt"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        // The session is idle at waiting_for_input, so the interrupt is
        // ignored: it is not a killed turn.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let stored = store.get_session(&id).await.unwrap().unwrap();
        assert_eq!(stored.state, SessionState::WaitingForInput);

        let response = client
            .patch(format!("http://{addr}/api/v1/teams/team-a/sessions/{id}"))
            .json(&json!({ "permission": "read_only" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        wait_for("the permission to change", || {
            let store = store.clone();
            let id = id.clone();
            async move {
                let stored = store.get_session(&id).await.unwrap().unwrap();
                stored.permission == Permission::ReadOnly
            }
        })
        .await;

        let response = client
            .delete(format!("http://{addr}/api/v1/teams/team-a/sessions/{id}"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let sessions: Value = client
            .get(format!("http://{addr}/api/v1/teams/team-a/sessions"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(sessions.as_array().unwrap().len(), 0);

        let response = client
            .delete(format!("http://{addr}/api/v1/teams/team-a/sessions/{id}"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn a_session_derives_model_permission_and_allowed_tools_from_its_persona() {
        let provider_addr = fake_provider().await;
        let store = test_store().await;
        let state = AppState {
            registry: Arc::new(NodeRegistry::new(Duration::from_secs(30))),
            commands: Arc::new(CommandQueue::new(Duration::from_secs(30))),
            tunnels: Arc::new(TunnelRegistry::new()),
            directory: Directory::new(store.database.pool.clone()),
            master_key: test_master_key(),
            github: dead_github(),
            loops: Arc::new(AgentRegistry::new(
                Models::fixed(
                    HashMap::from([("test".to_string(), openai_provider(provider_addr))]),
                    None,
                ),
                HashMap::new(),
            )),
            personas: HashMap::from([(
                "reviewer".to_string(),
                PersonaConfig {
                    model: "test".into(),
                    permission: Permission::ReadOnly,
                    allowed_tools: "file_read, grep".into(),
                    description: "Reviews without touching".into(),
                    system_prompt: None,
                },
            )]),
            default_persona: Some("reviewer".into()),
            oauth_redirect_uri: None,
            cors_origins: Vec::new(),
            parked_after_days: 3,
            identity_providers: IdentityProviders::default(),
            sign_in: SignIn::default(),
            mcp: idle_mcp(),
            mcp_oauth: McpOAuthContext::new(client(), None),
        };
        let state = TestState::new(state, store).await;
        let store = state.store.clone();

        // No persona named: the default persona resolves, and the request's
        // permission field no longer exists on the wire.
        let session = record_session(
            &state,
            json!({
                "node": "n1",
                "dir": "/tmp/x",
                "prompt": "hello"
            }),
        )
        .await;
        assert_eq!(session["model"], "test");
        assert_eq!(session["permission"], "read_only");
        assert_eq!(session["allowed_tools"], "file_read, grep");
        assert_eq!(
            session["persona"], "reviewer",
            "the default persona is stored on the session"
        );
        assert_eq!(
            session["parent_id"],
            serde_json::Value::Null,
            "a session the user starts is a root"
        );
        assert_eq!(
            session["owner_id"], session["id"],
            "a root session owns itself"
        );
        assert_eq!(
            session["interrupt_cause"],
            serde_json::Value::Null,
            "a fresh session has not been interrupted"
        );

        // The loop starts and idles once the turn completes.
        let id = session["id"].as_str().unwrap().to_string();
        wait_for("the session to wait for input", || {
            let store = store.clone();
            let id = id.clone();
            async move {
                let stored = store.get_session(&id).await.unwrap().unwrap();
                stored.state == SessionState::WaitingForInput
            }
        })
        .await;
    }

    #[tokio::test]
    async fn spawn_creates_a_child_session_that_runs_concurrently_and_reports() {
        // The root's model answers with a spawn call and then an
        // acknowledgement; the child's model (a separate persona and provider)
        // answers with the review text. The child's completion wakes the root
        // once more, so a third root script reacts to the authored report.
        // Two scripted servers keep the two loops' scripts apart, so the
        // interleaving stays deterministic.
        let root_scripts: Arc<Mutex<VecDeque<Vec<Value>>>> =
            Arc::new(Mutex::new(VecDeque::from(vec![
                vec![spawn_call_fragment(
                    true,
                    r#"{"persona":"reviewer","instructions":"review the change"}"#,
                )],
                vec![text_chunk("acknowledged")],
                vec![text_chunk("thanks for the review")],
            ])));
        let child_scripts: Arc<Mutex<VecDeque<Vec<Value>>>> = Arc::new(Mutex::new(VecDeque::from(
            vec![vec![text_chunk("the change looks good")]],
        )));
        let root_addr = scripted_provider(root_scripts).await;
        let child_addr = scripted_provider(child_scripts).await;

        let store = test_store().await;
        let node_timeout = Duration::from_secs(4);
        let nodes = Arc::new(NodeRegistry::new(node_timeout));
        let commands = Arc::new(CommandQueue::new(node_timeout));
        let tunnels = Arc::new(TunnelRegistry::new());
        let providers = HashMap::from([
            (
                "main-model".to_string(),
                openai_provider_with_model(root_addr, "main-model"),
            ),
            (
                "reviewer-model".to_string(),
                openai_provider_with_model(child_addr, "reviewer-model"),
            ),
        ]);
        let personas = HashMap::from([
            (
                "coder".to_string(),
                PersonaConfig {
                    model: "main-model".into(),
                    permission: Permission::ReadWrite,
                    allowed_tools: "*".into(),
                    description: "Makes changes".into(),
                    system_prompt: None,
                },
            ),
            (
                "reviewer".to_string(),
                PersonaConfig {
                    model: "reviewer-model".into(),
                    permission: Permission::ReadWrite,
                    allowed_tools: "*".into(),
                    description: "Reviews changes".into(),
                    system_prompt: None,
                },
            ),
        ]);
        let loops = Arc::new(AgentRegistry::new(
            Models::fixed(providers.clone(), None),
            personas.clone(),
        ));
        let state = AppState {
            registry: nodes.clone(),
            commands: commands.clone(),
            tunnels: tunnels.clone(),
            directory: Directory::new(store.database.pool.clone()),
            master_key: test_master_key(),
            github: dead_github(),
            loops,
            personas,
            default_persona: Some("coder".into()),
            oauth_redirect_uri: None,
            cors_origins: Vec::new(),
            parked_after_days: 3,
            identity_providers: IdentityProviders::default(),
            sign_in: SignIn::default(),
            mcp: idle_mcp(),
            mcp_oauth: McpOAuthContext::new(client(), None),
        };
        let state = TestState::new(state, store).await;
        let store = state.store.clone();
        state.loops.attach_child_spawner(nodes, commands, tunnels);

        // A node that answers `Start` commands like a real node: it starts an
        // executor on the requested dir and reports the session. The commands
        // it received are captured, so the test can see the child's executor
        // was requested on the parent's working copy.
        let seen: Arc<Mutex<Vec<NodeCommand>>> = Arc::new(Mutex::new(Vec::new()));
        let addr = serve(state.clone()).await;
        let client = enrolled_node_client(&state, "n1").await;
        let seen_for_node = seen.clone();
        let addr_for_node = addr;
        tokio::spawn(async move {
            let mut result: Option<CommandResult> = None;
            loop {
                let poll = json!({
                    "node_name": "n1",
                    "status": "up",
                    "version": bosun_common::version::VERSION,
                    "result": result,
                });
                let response: Value = match client
                    .post(format!("http://{addr_for_node}/node/v1/poll"))
                    .json(&poll)
                    .send()
                    .await
                {
                    Ok(response) => response.json().await.unwrap(),
                    Err(_) => break,
                };
                let Some(command) = response["command"].clone().as_object().cloned() else {
                    result = None;
                    continue;
                };
                let command: NodeCommand = serde_json::from_value(Value::Object(command)).unwrap();
                seen_for_node.lock().unwrap().push(command.clone());
                match command {
                    NodeCommand::Start {
                        ref dir,
                        ref session_id,
                        ..
                    } => {
                        let id = command.id();
                        result = Some(CommandResult::Session {
                            id,
                            session: SessionInfo {
                                id: session_id.clone(),
                                repo_url: None,
                                git_ref: None,
                                dir: Some(dir.clone().unwrap_or_else(|| {
                                    std::path::PathBuf::from("/work").join(session_id)
                                })),
                                status: "running".into(),
                            },
                        });
                    }
                    NodeCommand::Stop { .. } => {
                        result = Some(CommandResult::Stop { id: command.id() });
                    }
                    _ => break,
                }
            }
        });

        // Register the node before the root session exists: the spawn tool
        // call refuses a node that is not up.
        let state_for_ready = state.clone();
        wait_for("the fake node to register", move || {
            let state = state_for_ready.clone();
            async move {
                state
                    .registry
                    .node(&test_team(), "n1", SystemTime::now())
                    .is_some()
            }
        })
        .await;

        let root = record_session(
            &state,
            json!({
                "node": "n1",
                "dir": "/work/repo",
                "persona": "coder",
                "prompt": "review the change for me"
            }),
        )
        .await;
        let root_id = root["id"].as_str().unwrap().to_string();

        // The root's first turn calls spawn; the tool result carries the
        // child's id, and the root's turn continues to its own second answer.
        wait_for("the spawn tool result with the child id to land", || {
            let store = store.clone();
            let root_id = root_id.clone();
            async move {
                let messages = store.messages(&root_id, false).await.unwrap();
                messages.iter().any(|(_, message)| {
                    matches!(&message.block, Block::ToolResult { name, content, .. } if name == "spawn" && content.get("child_id").is_some())
                })
            }
        })
        .await;
        let root_messages = store.messages(&root_id, false).await.unwrap();
        let child_id = root_messages
            .iter()
            .find_map(|(_, message)| match &message.block {
                Block::ToolResult { name, content, .. } if name == "spawn" => {
                    content["child_id"].as_str().map(str::to_string)
                }
                _ => None,
            })
            .expect("the spawn result names the child");

        // The child is a full session on the parent's node and working copy,
        // under its own persona, and its executor was requested through a
        // Start command (the internal executor-in-existing-dir command) for
        // its own session id.
        wait_for("the child to run its assignment and stop", || {
            let store = store.clone();
            let child_id = child_id.clone();
            async move {
                let stored = store.get_session(&child_id).await.unwrap().unwrap();
                stored.state == SessionState::Stopped
            }
        })
        .await;
        let child = store
            .get_session(&child_id)
            .await
            .unwrap()
            .expect("the child session row exists");
        assert_eq!(child.parent_id.as_deref(), Some(root_id.as_str()));
        assert_eq!(child.owner_id, root_id);
        assert_eq!(child.node, "n1");
        assert_eq!(
            child.dir, "/work/repo",
            "the child runs on the parent's working copy"
        );
        assert_eq!(child.persona.as_deref(), Some("reviewer"));
        assert_eq!(child.model, "reviewer-model");
        assert_eq!(child.permission, Permission::ReadWrite);
        assert_eq!(
            child.prompt.as_deref(),
            Some("review the change"),
            "the assignment is stored as the child's prompt"
        );

        let start = seen
            .lock()
            .unwrap()
            .iter()
            .find_map(|command| match command {
                NodeCommand::Start {
                    session_id,
                    dir,
                    permission,
                    ..
                } if session_id == &child_id => Some((dir.clone(), *permission)),
                _ => None,
            });
        let (start_dir, start_permission) =
            start.expect("a Start command for the child's executor was queued");
        assert_eq!(start_dir, Some(std::path::PathBuf::from("/work/repo")));
        assert_eq!(start_permission, Permission::ReadWrite);

        // The child stored its own transcript and model call; the parent's
        // thread shows exactly one authored report, not the child's raw work.
        let child_messages = store.messages(&child_id, false).await.unwrap();
        let texts: Vec<&str> = child_messages
            .iter()
            .filter_map(|(_, message)| match &message.block {
                Block::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            texts,
            ["review the change", "the change looks good"],
            "the child's thread is its assignment followed by its own answer"
        );
        assert_eq!(store.model_calls(&child_id).await.unwrap().len(), 1);

        wait_for("the child report to reach the parent's thread", || {
            let store = store.clone();
            let root_id = root_id.clone();
            let child_id = child_id.clone();
            async move {
                let messages = store.messages(&root_id, false).await.unwrap();
                messages.iter().any(|(_, message)| matches!(
                    &message.block,
                    Block::ChildEvent { child_id: id, text, .. } if id == &child_id && text == "the change looks good"
                ))
            }
        })
        .await;
        let root_messages = store.messages(&root_id, false).await.unwrap();
        let reports: Vec<&str> = root_messages
            .iter()
            .filter_map(|(_, message)| match &message.block {
                Block::ChildEvent { child_id: id, .. } if id == &child_id => Some(id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            reports,
            [child_id.as_str()],
            "one authored report per completion"
        );

        // The root's own turn finished and the session waits for the user.
        wait_for("the root to wait for input", || {
            let store = store.clone();
            let root_id = root_id.clone();
            async move {
                let stored = store.get_session(&root_id).await.unwrap().unwrap();
                stored.state == SessionState::WaitingForInput
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_spawn_named_at_another_node_starts_the_child_there() {
        // Two nodes are up: the root runs on n1, and its spawn names n2 with a
        // directory on it. The child's executor must be requested from n2, its
        // row must carry n2 and the directory n2 reported, and it must stay
        // the root's child, reporting to it as any child does.
        let root_scripts: Arc<Mutex<VecDeque<Vec<Value>>>> = Arc::new(Mutex::new(VecDeque::from(
            vec![
                vec![spawn_call_fragment(
                    true,
                    r#"{"persona":"reviewer","instructions":"review the change","node":"n2","dir":"/work/other"}"#,
                )],
                vec![text_chunk("acknowledged")],
                vec![text_chunk("thanks for the review")],
            ],
        )));
        let child_scripts: Arc<Mutex<VecDeque<Vec<Value>>>> = Arc::new(Mutex::new(VecDeque::from(
            vec![vec![text_chunk("the change looks good")]],
        )));
        let root_addr = scripted_provider(root_scripts).await;
        let child_addr = scripted_provider(child_scripts).await;

        let store = test_store().await;
        let node_timeout = Duration::from_secs(4);
        let nodes = Arc::new(NodeRegistry::new(node_timeout));
        let commands = Arc::new(CommandQueue::new(node_timeout));
        let tunnels = Arc::new(TunnelRegistry::new());
        let providers = HashMap::from([
            (
                "main-model".to_string(),
                openai_provider_with_model(root_addr, "main-model"),
            ),
            (
                "reviewer-model".to_string(),
                openai_provider_with_model(child_addr, "reviewer-model"),
            ),
        ]);
        let personas = HashMap::from([
            (
                "coder".to_string(),
                PersonaConfig {
                    model: "main-model".into(),
                    permission: Permission::ReadWrite,
                    allowed_tools: "*".into(),
                    description: "Makes changes".into(),
                    system_prompt: None,
                },
            ),
            (
                "reviewer".to_string(),
                PersonaConfig {
                    model: "reviewer-model".into(),
                    permission: Permission::ReadWrite,
                    allowed_tools: "*".into(),
                    description: "Reviews changes".into(),
                    system_prompt: None,
                },
            ),
        ]);
        let loops = Arc::new(AgentRegistry::new(
            Models::fixed(providers.clone(), None),
            personas.clone(),
        ));
        let state = AppState {
            registry: nodes.clone(),
            commands: commands.clone(),
            tunnels: tunnels.clone(),
            directory: Directory::new(store.database.pool.clone()),
            master_key: test_master_key(),
            github: dead_github(),
            loops,
            personas,
            default_persona: Some("coder".into()),
            oauth_redirect_uri: None,
            cors_origins: Vec::new(),
            parked_after_days: 3,
            identity_providers: IdentityProviders::default(),
            sign_in: SignIn::default(),
            mcp: idle_mcp(),
            mcp_oauth: McpOAuthContext::new(client(), None),
        };
        let state = TestState::new(state, store).await;
        let store = state.store.clone();
        state.loops.attach_child_spawner(nodes, commands, tunnels);

        let addr = serve(state.clone()).await;
        let seen_n1: Arc<Mutex<Vec<NodeCommand>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_n2: Arc<Mutex<Vec<NodeCommand>>> = Arc::new(Mutex::new(Vec::new()));
        fake_node(&state, addr, "n1", seen_n1.clone());
        fake_node(&state, addr, "n2", seen_n2.clone());

        // Both nodes are up before the root exists: the spawn tool refuses a
        // node that is not.
        wait_for("both fake nodes to register", {
            let state = state.clone();
            move || {
                let state = state.clone();
                async move {
                    let now = SystemTime::now();
                    state.registry.node(&test_team(), "n1", now).is_some()
                        && state.registry.node(&test_team(), "n2", now).is_some()
                }
            }
        })
        .await;

        let root = record_session(
            &state,
            json!({
                "node": "n1",
                "dir": "/work/repo",
                "persona": "coder",
                "prompt": "fan this out to the other machine"
            }),
        )
        .await;
        let root_id = root["id"].as_str().unwrap().to_string();

        wait_for("the child report to reach the parent's thread", {
            let store = store.clone();
            let root_id = root_id.clone();
            move || {
                let store = store.clone();
                let root_id = root_id.clone();
                async move {
                    let messages = store.messages(&root_id, false).await.unwrap();
                    messages.iter().any(|(_, message)| {
                        matches!(
                            &message.block,
                            Block::ChildEvent { text, .. } if text == "the change looks good"
                        )
                    })
                }
            }
        })
        .await;

        let root_messages = store.messages(&root_id, false).await.unwrap();
        let child_id = root_messages
            .iter()
            .find_map(|(_, message)| match &message.block {
                Block::ToolResult { name, content, .. } if name == "spawn" => {
                    content["child_id"].as_str().map(str::to_string)
                }
                _ => None,
            })
            .expect("the spawn result names the child");

        let child = store
            .get_session(&child_id)
            .await
            .unwrap()
            .expect("the child's row exists");
        assert_eq!(
            child.node, "n2",
            "the child runs on the node its caller named"
        );
        assert_eq!(child.dir, "/work/other");
        assert_eq!(
            child.parent_id.as_deref(),
            Some(root_id.as_str()),
            "a child on another node is still the caller's child"
        );
        assert_eq!(
            child.repo_url, None,
            "a child placed in a directory of its own holds no clone of the parent's repository"
        );

        let n2_seen = seen_n2.lock().unwrap().clone();
        assert!(
            n2_seen.iter().any(|command| matches!(
                command,
                NodeCommand::Start { session_id, dir, .. }
                    if session_id == &child_id
                        && dir.as_deref() == Some(std::path::Path::new("/work/other"))
            )),
            "n2 was asked to start the child's executor in the directory the caller named"
        );
        assert!(
            !seen_n1
                .lock()
                .unwrap()
                .iter()
                .any(|command| matches!(command, NodeCommand::Start { .. })),
            "the parent's own node was never asked to start anything"
        );
    }

    #[tokio::test]
    async fn a_spawn_with_no_directory_lands_where_the_node_chose() {
        // The same cross-node placement, with no directory named: the node
        // picks one under its own work directory and reports it back, and the
        // child's row carries that path and no repository.
        let root_scripts: Arc<Mutex<VecDeque<Vec<Value>>>> =
            Arc::new(Mutex::new(VecDeque::from(vec![
                vec![spawn_call_fragment(
                    true,
                    r#"{"persona":"reviewer","instructions":"review the change","node":"n2"}"#,
                )],
                vec![text_chunk("acknowledged")],
                vec![text_chunk("thanks for the review")],
            ])));
        let child_scripts: Arc<Mutex<VecDeque<Vec<Value>>>> = Arc::new(Mutex::new(VecDeque::from(
            vec![vec![text_chunk("the change looks good")]],
        )));
        let root_addr = scripted_provider(root_scripts).await;
        let child_addr = scripted_provider(child_scripts).await;

        let store = test_store().await;
        let node_timeout = Duration::from_secs(4);
        let nodes = Arc::new(NodeRegistry::new(node_timeout));
        let commands = Arc::new(CommandQueue::new(node_timeout));
        let tunnels = Arc::new(TunnelRegistry::new());
        let providers = HashMap::from([
            (
                "main-model".to_string(),
                openai_provider_with_model(root_addr, "main-model"),
            ),
            (
                "reviewer-model".to_string(),
                openai_provider_with_model(child_addr, "reviewer-model"),
            ),
        ]);
        let personas = HashMap::from([
            (
                "coder".to_string(),
                PersonaConfig {
                    model: "main-model".into(),
                    permission: Permission::ReadWrite,
                    allowed_tools: "*".into(),
                    description: "Makes changes".into(),
                    system_prompt: None,
                },
            ),
            (
                "reviewer".to_string(),
                PersonaConfig {
                    model: "reviewer-model".into(),
                    permission: Permission::ReadWrite,
                    allowed_tools: "*".into(),
                    description: "Reviews changes".into(),
                    system_prompt: None,
                },
            ),
        ]);
        let loops = Arc::new(AgentRegistry::new(
            Models::fixed(providers.clone(), None),
            personas.clone(),
        ));
        let state = AppState {
            registry: nodes.clone(),
            commands: commands.clone(),
            tunnels: tunnels.clone(),
            directory: Directory::new(store.database.pool.clone()),
            master_key: test_master_key(),
            github: dead_github(),
            loops,
            personas,
            default_persona: Some("coder".into()),
            oauth_redirect_uri: None,
            cors_origins: Vec::new(),
            parked_after_days: 3,
            identity_providers: IdentityProviders::default(),
            sign_in: SignIn::default(),
            mcp: idle_mcp(),
            mcp_oauth: McpOAuthContext::new(client(), None),
        };
        let state = TestState::new(state, store).await;
        let store = state.store.clone();
        state.loops.attach_child_spawner(nodes, commands, tunnels);

        let addr = serve(state.clone()).await;
        let seen_n2: Arc<Mutex<Vec<NodeCommand>>> = Arc::new(Mutex::new(Vec::new()));
        fake_node(&state, addr, "n1", Arc::new(Mutex::new(Vec::new())));
        fake_node(&state, addr, "n2", seen_n2.clone());

        wait_for("both fake nodes to register", {
            let state = state.clone();
            move || {
                let state = state.clone();
                async move {
                    let now = SystemTime::now();
                    state.registry.node(&test_team(), "n1", now).is_some()
                        && state.registry.node(&test_team(), "n2", now).is_some()
                }
            }
        })
        .await;

        let root = record_session(
            &state,
            json!({
                "node": "n1",
                "dir": "/work/repo",
                "persona": "coder",
                "prompt": "fan this out to the other machine"
            }),
        )
        .await;
        let root_id = root["id"].as_str().unwrap().to_string();

        wait_for("the child report to reach the parent's thread", {
            let store = store.clone();
            let root_id = root_id.clone();
            move || {
                let store = store.clone();
                let root_id = root_id.clone();
                async move {
                    let messages = store.messages(&root_id, false).await.unwrap();
                    messages.iter().any(|(_, message)| {
                        matches!(
                            &message.block,
                            Block::ChildEvent { text, .. } if text == "the change looks good"
                        )
                    })
                }
            }
        })
        .await;

        let root_messages = store.messages(&root_id, false).await.unwrap();
        let child_id = root_messages
            .iter()
            .find_map(|(_, message)| match &message.block {
                Block::ToolResult { name, content, .. } if name == "spawn" => {
                    content["child_id"].as_str().map(str::to_string)
                }
                _ => None,
            })
            .expect("the spawn result names the child");

        let child = store
            .get_session(&child_id)
            .await
            .unwrap()
            .expect("the child's row exists");
        assert_eq!(child.node, "n2");
        assert_eq!(
            child.dir,
            format!("/work/{child_id}"),
            "the row carries the directory the node chose, under its own work directory"
        );
        assert_eq!(
            child.parent_id.as_deref(),
            Some(root_id.as_str()),
            "a child placed by another node is still the caller's child"
        );
        assert_eq!(
            child.repo_url, None,
            "a directory the node made holds no clone of the parent's repository"
        );

        let seen = seen_n2.lock().unwrap().clone();
        let start = seen.iter().find_map(|command| match command {
            NodeCommand::Start {
                session_id, dir, ..
            } if session_id == &child_id => Some(dir.clone()),
            _ => None,
        });
        assert_eq!(
            start,
            Some(None),
            "the start command carried no directory: choosing one was the node's to do"
        );
    }

    #[tokio::test]
    async fn a_node_that_refuses_a_start_command_fails_the_spawn_cleanly() {
        // A real node refuses a child executor whose directory sits outside
        // its browse roots, even when the control plane requested it. The
        // refusal must surface to the spawning parent as a spawn tool error,
        // and no child session row may be left behind.
        let root_scripts: Arc<Mutex<VecDeque<Vec<Value>>>> =
            Arc::new(Mutex::new(VecDeque::from(vec![
                vec![spawn_call_fragment(
                    true,
                    r#"{"persona":"reviewer","instructions":"review the change"}"#,
                )],
                vec![text_chunk("the spawn was refused; nothing else to do")],
            ])));
        let root_addr = scripted_provider(root_scripts).await;

        let store = test_store().await;
        let node_timeout = Duration::from_secs(4);
        let nodes = Arc::new(NodeRegistry::new(node_timeout));
        let commands = Arc::new(CommandQueue::new(node_timeout));
        let tunnels = Arc::new(TunnelRegistry::new());
        let providers = HashMap::from([
            (
                "main-model".to_string(),
                openai_provider_with_model(root_addr, "main-model"),
            ),
            (
                "reviewer-model".to_string(),
                openai_provider_with_model(root_addr, "reviewer-model"),
            ),
        ]);
        let personas = HashMap::from([
            (
                "coder".to_string(),
                PersonaConfig {
                    model: "main-model".into(),
                    permission: Permission::ReadWrite,
                    allowed_tools: "*".into(),
                    description: "Makes changes".into(),
                    system_prompt: None,
                },
            ),
            (
                "reviewer".to_string(),
                PersonaConfig {
                    model: "reviewer-model".into(),
                    permission: Permission::ReadWrite,
                    allowed_tools: "*".into(),
                    description: "Reviews changes".into(),
                    system_prompt: None,
                },
            ),
        ]);
        let loops = Arc::new(AgentRegistry::new(
            Models::fixed(providers.clone(), None),
            personas.clone(),
        ));
        let state = AppState {
            registry: nodes.clone(),
            commands: commands.clone(),
            tunnels: tunnels.clone(),
            directory: Directory::new(store.database.pool.clone()),
            master_key: test_master_key(),
            github: dead_github(),
            loops,
            personas,
            default_persona: Some("coder".into()),
            oauth_redirect_uri: None,
            cors_origins: Vec::new(),
            parked_after_days: 3,
            identity_providers: IdentityProviders::default(),
            sign_in: SignIn::default(),
            mcp: idle_mcp(),
            mcp_oauth: McpOAuthContext::new(client(), None),
        };
        let state = TestState::new(state, store).await;
        let store = state.store.clone();
        state.loops.attach_child_spawner(nodes, commands, tunnels);

        // A node whose browse roots do not cover the parent's working copy:
        // it refuses the child's start with the real node's outside-roots
        // error. The commands it received are captured, so the test can see
        // the refused start named the parent's directory.
        let seen: Arc<Mutex<Vec<NodeCommand>>> = Arc::new(Mutex::new(Vec::new()));
        let addr = serve(state.clone()).await;
        let client = enrolled_node_client(&state, "n1").await;
        let seen_for_node = seen.clone();
        let addr_for_node = addr;
        tokio::spawn(async move {
            let mut result: Option<CommandResult> = None;
            loop {
                let poll = json!({
                    "node_name": "n1",
                    "status": "up",
                    "version": bosun_common::version::VERSION,
                    "result": result,
                });
                let response: Value = match client
                    .post(format!("http://{addr_for_node}/node/v1/poll"))
                    .json(&poll)
                    .send()
                    .await
                {
                    Ok(response) => response.json().await.unwrap(),
                    Err(_) => break,
                };
                let Some(command) = response["command"].clone().as_object().cloned() else {
                    result = None;
                    continue;
                };
                let command: NodeCommand = serde_json::from_value(Value::Object(command)).unwrap();
                seen_for_node.lock().unwrap().push(command.clone());
                match command {
                    NodeCommand::Start { .. } => {
                        result = Some(CommandResult::Error {
                            id: command.id(),
                            message: "directory /work/repo is outside the configured browse roots"
                                .to_string(),
                        });
                    }
                    NodeCommand::Stop { .. } => {
                        result = Some(CommandResult::Stop { id: command.id() });
                    }
                    _ => break,
                }
            }
        });

        // Register the node before the root session exists: the spawn tool
        // call refuses a node that is not up.
        let state_for_ready = state.clone();
        wait_for("the fake node to register", move || {
            let state = state_for_ready.clone();
            async move {
                state
                    .registry
                    .node(&test_team(), "n1", SystemTime::now())
                    .is_some()
            }
        })
        .await;

        let client = crate::api::tests::client();
        let root = record_session(
            &state,
            json!({
                "node": "n1",
                "dir": "/work/repo",
                "persona": "coder",
                "prompt": "review the change for me"
            }),
        )
        .await;
        let root_id = root["id"].as_str().unwrap().to_string();

        wait_for("the refused spawn to reach the parent as a tool error", || {
            let store = store.clone();
            let root_id = root_id.clone();
            async move {
                let messages = store.messages(&root_id, false).await.unwrap();
                messages.iter().any(|(_, message)| {
                    matches!(&message.block, Block::ToolResult { name, is_error, .. } if name == "spawn" && *is_error)
                })
            }
        })
        .await;
        wait_for("the root to recover and wait for input", || {
            let store = store.clone();
            let root_id = root_id.clone();
            async move {
                let stored = store.get_session(&root_id).await.unwrap().unwrap();
                stored.state == SessionState::WaitingForInput
            }
        })
        .await;

        let root_messages = store.messages(&root_id, false).await.unwrap();
        let error_text: String = root_messages
            .iter()
            .find_map(|(_, message)| match &message.block {
                Block::ToolResult { name, content, .. } if name == "spawn" => {
                    content["error"].as_str().map(str::to_string)
                }
                _ => None,
            })
            .expect("the spawn tool result carries the refusal");
        assert!(
            error_text.contains("outside the configured browse roots"),
            "the refusal must name the browse-root escape: {error_text}"
        );

        let sessions: Value = client
            .get(format!("http://{addr}/api/v1/teams/team-a/sessions"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            sessions.as_array().unwrap().len(),
            1,
            "a refused start must leave no child session row behind"
        );

        let start = seen
            .lock()
            .unwrap()
            .iter()
            .find_map(|command| match command {
                NodeCommand::Start {
                    session_id,
                    dir,
                    permission,
                    ..
                } => Some((session_id.clone(), dir.clone(), *permission)),
                _ => None,
            });
        let (child_id, start_dir, start_permission) =
            start.expect("a Start command for the child's executor was queued");
        assert_eq!(start_dir, Some(std::path::PathBuf::from("/work/repo")));
        assert_eq!(start_permission, Permission::ReadWrite);
        assert!(
            store.get_session(&child_id).await.unwrap().is_none(),
            "the refused child must never reach the store"
        );
    }

    /// Builds a control-plane state whose root and its one child each run a
    /// loop against their own scripted provider: two sessions, two models,
    /// two fake providers, like the spawn test's wiring. The child's thread
    /// starts with an assignment, so waking the child makes it ask. Returns
    /// the state, the store, and the root and child ids.
    async fn state_with_child_tree(
        root_scripts: Arc<Mutex<VecDeque<Vec<Value>>>>,
        child_scripts: Arc<Mutex<VecDeque<Vec<Value>>>>,
    ) -> (TestState, TeamStore, String, String) {
        let root_addr = scripted_provider(root_scripts).await;
        let child_addr = scripted_provider(child_scripts).await;
        let store = test_store().await;
        let mut root = session("root-s6");
        root.model = "root-model".into();
        root.persona = None;
        let mut child = child_session("child-s6", "root-s6");
        child.model = "child-model".into();
        child.persona = None;
        store.create_session(&root, TEST_USER).await.unwrap();
        store.create_session(&child, TEST_USER).await.unwrap();
        store
            .append_message(
                &child.id,
                Role::User,
                &Block::Text {
                    text: "implement the change".into(),
                },
            )
            .await
            .unwrap();
        let providers = HashMap::from([
            (
                "root-model".to_string(),
                openai_provider_with_model(root_addr, "root-model"),
            ),
            (
                "child-model".to_string(),
                openai_provider_with_model(child_addr, "child-model"),
            ),
        ]);
        let tunnels = Arc::new(TunnelRegistry::new());
        let loops = Arc::new(AgentRegistry::new(
            Models::fixed(providers.clone(), None),
            HashMap::new(),
        ));
        loops.start("root-s6", store.clone(), tunnels.clone(), "root-model");
        loops.start("child-s6", store.clone(), tunnels.clone(), "child-model");
        let state = AppState {
            registry: Arc::new(NodeRegistry::new(Duration::from_secs(30))),
            commands: Arc::new(CommandQueue::new(Duration::from_secs(30))),
            tunnels,
            directory: Directory::new(store.database.pool.clone()),
            master_key: test_master_key(),
            github: dead_github(),
            loops,
            personas: HashMap::new(),
            default_persona: None,
            oauth_redirect_uri: None,
            cors_origins: Vec::new(),
            parked_after_days: 3,
            identity_providers: IdentityProviders::default(),
            sign_in: SignIn::default(),
            mcp: idle_mcp(),
            mcp_oauth: McpOAuthContext::new(client(), None),
        };
        let team_store = store.clone();
        let state = TestState::new(state, store).await;
        (state, team_store, root.id, child.id)
    }

    #[tokio::test]
    async fn a_root_reads_its_childs_status_through_the_control_plane() {
        // The root's turns: read the child's status, then answer the user.
        // The child's provider holds no script, so a turn started in the child
        // would fail the test: reading a status sends the child nothing.
        let root_scripts: Arc<Mutex<VecDeque<Vec<Value>>>> =
            Arc::new(Mutex::new(VecDeque::from(vec![
                vec![tool_call_fragment(
                    "call-1",
                    "session_status",
                    r#"{"id":"child-s6"}"#,
                )],
                vec![text_chunk("the child is reviewing the patch")],
            ])));
        let (state, store, root_id, child_id) =
            state_with_child_tree(root_scripts, Arc::new(Mutex::new(VecDeque::new()))).await;
        store
            .set_state(&child_id, SessionState::Running)
            .await
            .unwrap();
        store
            .set_summary(&child_id, "reviewing the patch")
            .await
            .unwrap();

        let addr = serve(state.clone()).await;
        let client = client();
        let response = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/{root_id}/messages"
            ))
            .json(&json!({ "content": "how is the child doing?" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        wait_for("the root to read the status and answer", || {
            let store = store.clone();
            let root_id = root_id.clone();
            async move {
                store.get_session(&root_id).await.unwrap().unwrap().state
                    == SessionState::WaitingForInput
            }
        })
        .await;

        let status = store
            .tool_calls(&root_id)
            .await
            .unwrap()
            .into_iter()
            .find(|call| call.call_id == "call-1")
            .and_then(|call| call.result)
            .expect("the root's status call recorded a result");
        assert_eq!(status["id"], "child-s6");
        assert_eq!(status["state"], "running");
        assert_eq!(status["model"], "child-model");
        assert!(
            status["persona"].is_null(),
            "the child runs without a persona, so the answer carries none: {status}"
        );
        assert_eq!(status["node"], "n1");
        assert_eq!(status["dir"], "/tmp/x");
        assert_eq!(status["summary"], "reviewing the patch");
        assert!(
            status["last_activity_secs"].as_i64().is_some(),
            "the child's newest recorded event is when it last did anything: {status}"
        );
        assert!(
            store.model_calls(&child_id).await.unwrap().is_empty(),
            "reading a status runs no turn in the child"
        );
    }

    #[tokio::test]
    async fn user_actions_are_refused_on_a_grandchild_like_on_any_child() {
        // The watch-only guards gate on parent_id, so they hold at any depth:
        // messages, interrupts, permission and persona changes all refuse a
        // grandchild session exactly as they refuse a child. Stop is not in
        // the set: S8's cascade lets a stop remove a grandchild's subtree.
        let store = test_store().await;
        store
            .create_session(&session("root-watch"), TEST_USER)
            .await
            .unwrap();
        store
            .create_session(&child_session("child-watch", "root-watch"), TEST_USER)
            .await
            .unwrap();
        let mut grandchild = child_session("grand-watch", "child-watch");
        grandchild.owner_id = "root-watch".into();
        store.create_session(&grandchild, TEST_USER).await.unwrap();
        let state = state_with_catalog_on(
            store,
            HashMap::from([(
                "test".to_string(),
                Arc::new(DummyProvider) as Arc<dyn Provider>,
            )]),
            HashMap::new(),
            None,
        )
        .await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        let client = client();
        let url = |path: &str| format!("http://{addr}{path}");

        let bodies: Vec<(reqwest::Method, &str, Option<serde_json::Value>)> = vec![
            (
                reqwest::Method::POST,
                "/api/v1/teams/team-a/sessions/grand-watch/messages",
                Some(json!({ "content": "hi" })),
            ),
            (
                reqwest::Method::POST,
                "/api/v1/teams/team-a/sessions/grand-watch/interrupt",
                None,
            ),
            (
                reqwest::Method::PATCH,
                "/api/v1/teams/team-a/sessions/grand-watch",
                Some(json!({ "permission": "read_only" })),
            ),
            (
                reqwest::Method::PATCH,
                "/api/v1/teams/team-a/sessions/grand-watch",
                Some(json!({ "persona": "coder" })),
            ),
        ];
        for (method, path, body) in bodies {
            let mut request = client.request(method, url(path));
            if let Some(body) = body {
                request = request.json(&body);
            }
            let response = request.send().await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
            assert_eq!(error_code(response).await, "child_is_watch_only");
        }
        assert!(
            store.get_session("grand-watch").await.unwrap().is_some(),
            "the refused actions leave the grandchild in place"
        );

        // Stopping the grandchild removes it and leaves the ancestor rows.
        let response = client
            .delete(url("/api/v1/teams/team-a/sessions/grand-watch"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(
            store.get_session("grand-watch").await.unwrap().is_none(),
            "stopping a grandchild removes its row"
        );
        assert!(
            store.get_session("root-watch").await.unwrap().is_some(),
            "stopping a grandchild leaves the owner in place"
        );
    }

    #[tokio::test]
    async fn a_user_answer_to_a_surfaced_child_ask_routes_to_the_child_without_a_root_model_call() {
        let answer = "yes, push to main";
        let root_scripts: Arc<Mutex<VecDeque<Vec<Value>>>> =
            Arc::new(Mutex::new(VecDeque::from(vec![
                // The root surfaces the child's question, bound to the child.
                vec![tool_call_fragment(
                    "call-1",
                    "ask",
                    r#"{"message":"may I push?","options":["yes","no"],"child_id":"child-s6"}"#,
                )],
                // The root's only later turn reacts to the child's completion
                // report: the answer itself is routed by the control plane, so
                // no root turn relays it.
                vec![text_chunk("noted the report")],
            ])));
        let child_scripts: Arc<Mutex<VecDeque<Vec<Value>>>> =
            Arc::new(Mutex::new(VecDeque::from(vec![
                vec![tool_call_fragment(
                    "call-1",
                    "ask",
                    r#"{"message":"may I push?","options":["yes","no"]}"#,
                )],
                vec![text_chunk("pushed to main")],
            ])));
        let (state, store, root_id, child_id) =
            state_with_child_tree(root_scripts, child_scripts).await;
        // The child's assignment is in its thread; waking it makes it ask.
        state.loops.wake(&state.team, &child_id);
        let addr = serve(state.clone()).await;
        let client = client();

        wait_for("the child to ask and the root to surface the bound ask", {
            let store = store.clone();
            let root_id = root_id.clone();
            move || {
                let store = store.clone();
                let root_id = root_id.clone();
                async move {
                    let stored = store.get_session(&root_id).await.unwrap().unwrap();
                    stored.state == SessionState::WaitingForInput
                        && store.get_pending_ask(&root_id).await.unwrap().is_some()
                        && store.model_calls(&root_id).await.unwrap().len() == 1
                }
            }
        })
        .await;

        // The user answers. The answer routes verbatim to the child and no
        // root model call is spent on it.
        let response = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/{root_id}/messages"
            ))
            .json(&json!({ "content": answer }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        wait_for("the child to resume on the answer and finish", {
            let store = store.clone();
            let child_id = child_id.clone();
            move || {
                let store = store.clone();
                let child_id = child_id.clone();
                async move {
                    let stored = store.get_session(&child_id).await.unwrap().unwrap();
                    stored.state == SessionState::Stopped
                        && store.model_calls(&child_id).await.unwrap().len() == 2
                }
            }
        })
        .await;
        wait_for("the root to react to the child report and wait", {
            let store = store.clone();
            let root_id = root_id.clone();
            move || {
                let store = store.clone();
                let root_id = root_id.clone();
                async move {
                    let stored = store.get_session(&root_id).await.unwrap().unwrap();
                    stored.state == SessionState::WaitingForInput
                        && store.model_calls(&root_id).await.unwrap().len() == 2
                }
            }
        })
        .await;

        // The root ran exactly the surface turn and the report-reaction turn:
        // no turn forwarded the answer, and no message_child tool call exists.
        let root_calls = store.model_calls(&root_id).await.unwrap();
        assert_eq!(
            root_calls.len(),
            2,
            "the answer routing spent no root model turn"
        );
        let root_tool_calls = store.tool_calls(&root_id).await.unwrap();
        assert!(
            !root_tool_calls
                .iter()
                .any(|call| call.name == "message_child"),
            "the root never relayed the answer: {root_tool_calls:?}"
        );

        // The answer landed verbatim in the child's thread and the child
        // finished its work.
        let child_messages = store.messages(&child_id, false).await.unwrap();
        let child_texts: Vec<&str> = child_messages
            .iter()
            .filter_map(|(_, message)| match &message.block {
                Block::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            child_texts,
            ["implement the change", answer, "pushed to main"],
            "the answer is the child's next message, verbatim"
        );

        // The surfaced ask records the answer on the root's thread, and the
        // binding is cleared.
        let root_messages = store.messages(&root_id, false).await.unwrap();
        let asked = root_messages
            .iter()
            .find_map(|(_, message)| match &message.block {
                Block::Ask(Ask {
                    child_id: Some(child_id),
                    answer,
                    ..
                }) if child_id == "child-s6" => Some(answer),
                _ => None,
            })
            .expect("the surfaced ask block exists");
        assert_eq!(
            asked.as_deref(),
            Some(answer),
            "the answer is recorded on the surfaced ask"
        );
        assert!(
            !root_messages.iter().any(|(_, message)| matches!(
                &message.block,
                Block::Text { text } if text == answer
            )),
            "the answer is not addressed to the root's thread"
        );
        assert!(
            store.get_pending_ask(&root_id).await.unwrap().is_none(),
            "the binding is cleared once the ask is answered"
        );
    }

    #[tokio::test]
    async fn rejecting_a_surfaced_ask_parks_the_session_until_the_user_sends_input() {
        let root_scripts: Arc<Mutex<VecDeque<Vec<Value>>>> =
            Arc::new(Mutex::new(VecDeque::from(vec![vec![tool_call_fragment(
                "call-1",
                "ask",
                r#"{"message":"may I push?","options":["yes","no"],"child_id":"child-s6"}"#,
            )]])));
        let child_scripts: Arc<Mutex<VecDeque<Vec<Value>>>> =
            Arc::new(Mutex::new(VecDeque::from(vec![vec![tool_call_fragment(
                "call-1",
                "ask",
                r#"{"message":"may I push?","options":["yes","no"]}"#,
            )]])));
        let (state, store, root_id, child_id) =
            state_with_child_tree(root_scripts, child_scripts).await;
        state.loops.wake(&state.team, &child_id);
        let addr = serve(state.clone()).await;
        let client = client();

        wait_for("the child to ask and the root to surface the bound ask", {
            let store = store.clone();
            let root_id = root_id.clone();
            move || {
                let store = store.clone();
                let root_id = root_id.clone();
                async move {
                    let stored = store.get_session(&root_id).await.unwrap().unwrap();
                    stored.state == SessionState::WaitingForInput
                        && store.get_pending_ask(&root_id).await.unwrap().is_some()
                }
            }
        })
        .await;

        // The user rejects the question instead of answering.
        let response = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/{root_id}/reject"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        // The rejection appends the marker, clears the binding, and parks the
        // session: no model turn runs until the user gives further input.
        let root_messages = store.messages(&root_id, false).await.unwrap();
        assert!(
            root_messages.iter().any(|(_, message)| matches!(
                &message.block,
                Block::Text { text } if text == USER_REJECTED_TEXT
            )),
            "the rejection marker lands in the transcript: {root_messages:?}"
        );
        assert!(
            store.get_pending_ask(&root_id).await.unwrap().is_none(),
            "the raised binding is cleared by the rejection"
        );
        let stored = store.get_session(&root_id).await.unwrap().unwrap();
        assert_eq!(
            stored.state,
            SessionState::WaitingForInput,
            "the session waits, not runs"
        );
        assert_eq!(
            store.model_calls(&root_id).await.unwrap().len(),
            1,
            "the rejection wakes no model turn"
        );

        // The next user message is a new instruction; it is not routed to the
        // child as an answer to the rejected question.
        let response = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/{root_id}/messages"
            ))
            .json(&json!({ "content": "review the README instead" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let child_messages = store.messages(&child_id, false).await.unwrap();
        assert!(
            !child_messages.iter().any(|(_, message)| matches!(
                &message.block,
                Block::Text { text } if text == "review the README instead"
            )),
            "the instruction is not routed to the child"
        );
    }

    #[tokio::test]
    async fn rejecting_with_no_live_question_conflicts() {
        let (state, store, root_id, _child_id) = state_with_child_tree(
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(VecDeque::new())),
        )
        .await;
        store
            .append_message(
                &root_id,
                Role::User,
                &Block::Text {
                    text: "hello".into(),
                },
            )
            .await
            .unwrap();
        let addr = serve(state.clone()).await;
        let client = client();
        let response = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/{root_id}/reject"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
    }

    fn two_questions() -> Vec<Question> {
        vec![
            Question::plain("Which database?", vec!["Postgres".into(), "SQLite".into()]),
            Question::plain("Ship today?", vec!["Yes".into(), "No".into()]),
        ]
    }

    const TWO_ANSWERS: &str =
        "1. Which database?\nAnswer: SQLite\n\n2. Ship today?\nAnswer: next week";

    async fn post_answers(addr: SocketAddr, root_id: &str, answers: Value) -> reqwest::Response {
        client()
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/{root_id}/messages"
            ))
            .json(&json!({ "answers": answers }))
            .send()
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn the_reader_answers_each_question_of_the_roots_own_ask() {
        let (state, store, root_id, _child_id) = state_with_child_tree(
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(VecDeque::new())),
        )
        .await;
        let addr = serve(state.clone()).await;
        let answers = json!([
            {"question": 0, "option": 1},
            {"question": 1, "text": "next week"},
        ]);
        let response = post_answers(addr, &root_id, answers.clone()).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(error_code(response).await, "no_question_on_screen");

        store
            .append_message(
                &root_id,
                Role::Assistant,
                &Block::Ask(Ask::new(two_questions())),
            )
            .await
            .unwrap();
        let response = post_answers(addr, &root_id, json!([{"question": 0, "option": 1}])).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(error_code(response).await, "answers_incomplete");
        let response = post_answers(
            addr,
            &root_id,
            json!([{"question": 0, "option": 5}, {"question": 1, "option": 0}]),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(error_code(response).await, "answers_invalid");
        assert!(
            store.open_ask(&root_id).await.unwrap().is_some(),
            "a refused answer leaves the question open"
        );

        let response = post_answers(addr, &root_id, answers).await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let messages = store.messages(&root_id, false).await.unwrap();
        let ask = messages
            .iter()
            .find_map(|(_, message)| match &message.block {
                Block::Ask(ask) => Some(ask),
                _ => None,
            })
            .unwrap();
        assert_eq!(ask.answers, ["SQLite", "next week"]);
        assert!(
            messages
                .iter()
                .any(|(_, message)| message.role == Role::User
                    && matches!(&message.block, Block::Text { text } if text == TWO_ANSWERS)),
            "the root's model receives every question with its answer: {messages:#?}"
        );
    }

    #[tokio::test]
    async fn an_empty_message_is_refused_and_appends_nothing() {
        let (state, store, root_id, _child_id) = state_with_child_tree(
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(VecDeque::new())),
        )
        .await;
        let addr = serve(state.clone()).await;
        for body in [json!({}), json!({ "content": "  \n" })] {
            let response = client()
                .post(format!(
                    "http://{addr}/api/v1/teams/team-a/sessions/{root_id}/messages"
                ))
                .json(&body)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert_eq!(error_code(response).await, "message_empty");
        }
        assert!(store.messages(&root_id, false).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn answers_to_a_question_whose_leaf_is_gone_reach_the_root_once() {
        let (state, store, root_id, child_id) = state_with_child_tree(
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(VecDeque::new())),
        )
        .await;
        let ask_id = store
            .append_message(
                &root_id,
                Role::Assistant,
                &Block::Ask(Ask {
                    child_id: Some(child_id.clone()),
                    origin: Some("gone-leaf".into()),
                    ..Ask::new(two_questions())
                }),
            )
            .await
            .unwrap();
        store
            .set_pending_ask(&root_id, &child_id, "gone-leaf", "Which database?", ask_id)
            .await
            .unwrap();
        let addr = serve(state.clone()).await;

        let response = post_answers(
            addr,
            &root_id,
            json!([{"question": 1, "text": "next week"}, {"question": 0, "option": 1}]),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let messages = store.messages(&root_id, false).await.unwrap();
        assert!(
            matches!(&messages[0].1.block, Block::Ask(ask) if ask.answer.is_none()),
            "{messages:#?}"
        );
        assert!(
            messages
                .iter()
                .any(|(_, message)| message.role == Role::User
                    && matches!(&message.block, Block::Text { text } if text == TWO_ANSWERS)),
            "{messages:#?}"
        );
    }

    #[tokio::test]
    async fn the_readers_answers_to_a_passed_question_reach_the_child_that_asked() {
        let (state, store, root_id, child_id) = state_with_child_tree(
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Mutex::new(VecDeque::new())),
        )
        .await;
        let ask_id = store
            .append_message(
                &root_id,
                Role::Assistant,
                &Block::Ask(Ask {
                    child_id: Some(child_id.clone()),
                    origin: Some(child_id.clone()),
                    ..Ask::new(two_questions())
                }),
            )
            .await
            .unwrap();
        store
            .set_pending_ask(&root_id, &child_id, &child_id, "Which database?", ask_id)
            .await
            .unwrap();
        let addr = serve(state.clone()).await;

        let response = post_answers(
            addr,
            &root_id,
            json!([{"question": 1, "text": "next week"}, {"question": 0, "option": 1}]),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let child_messages = store.messages(&child_id, false).await.unwrap();
        assert!(
            child_messages.iter().any(
                |(_, message)| matches!(&message.block, Block::Text { text } if text == TWO_ANSWERS)
            ),
            "{child_messages:#?}"
        );
        let root_messages = store.messages(&root_id, false).await.unwrap();
        assert!(
            matches!(&root_messages[0].1.block, Block::Ask(ask) if ask.answers == ["SQLite", "next week"]),
            "{root_messages:#?}"
        );
    }

    /// Builds a control-plane state whose root, its child, and that child's
    /// own child each run a loop against their own scripted provider: three
    /// sessions, three models, three fake providers. The leaf's thread starts
    /// with an assignment, so waking the leaf makes it ask. Returns the state,
    /// the store, and the root, mid, and leaf ids.
    async fn state_with_tree(
        root_scripts: Arc<Mutex<VecDeque<Vec<Value>>>>,
        mid_scripts: Arc<Mutex<VecDeque<Vec<Value>>>>,
        leaf_scripts: Arc<Mutex<VecDeque<Vec<Value>>>>,
    ) -> (TestState, TeamStore, String, String, String) {
        let root_addr = scripted_provider(root_scripts).await;
        let mid_addr = scripted_provider(mid_scripts).await;
        let leaf_addr = scripted_provider(leaf_scripts).await;
        let store = test_store().await;
        let mut root = session("root-s7api");
        root.model = "root-model".into();
        root.persona = None;
        let mut mid = child_session("mid-s7api", "root-s7api");
        mid.model = "mid-model".into();
        mid.persona = None;
        let mut leaf = child_session("leaf-s7api", "mid-s7api");
        leaf.model = "leaf-model".into();
        leaf.persona = None;
        leaf.owner_id = "root-s7api".into();
        store.create_session(&root, TEST_USER).await.unwrap();
        store.create_session(&mid, TEST_USER).await.unwrap();
        store.create_session(&leaf, TEST_USER).await.unwrap();
        store
            .append_message(
                &leaf.id,
                Role::User,
                &Block::Text {
                    text: "implement the change".into(),
                },
            )
            .await
            .unwrap();
        let providers = HashMap::from([
            (
                "root-model".to_string(),
                openai_provider_with_model(root_addr, "root-model"),
            ),
            (
                "mid-model".to_string(),
                openai_provider_with_model(mid_addr, "mid-model"),
            ),
            (
                "leaf-model".to_string(),
                openai_provider_with_model(leaf_addr, "leaf-model"),
            ),
        ]);
        let tunnels = Arc::new(TunnelRegistry::new());
        let loops = Arc::new(AgentRegistry::new(
            Models::fixed(providers.clone(), None),
            HashMap::new(),
        ));
        for (id, model) in [
            ("root-s7api", "root-model"),
            ("mid-s7api", "mid-model"),
            ("leaf-s7api", "leaf-model"),
        ] {
            loops.start(id, store.clone(), tunnels.clone(), model);
        }
        let state = AppState {
            registry: Arc::new(NodeRegistry::new(Duration::from_secs(30))),
            commands: Arc::new(CommandQueue::new(Duration::from_secs(30))),
            tunnels,
            directory: Directory::new(store.database.pool.clone()),
            master_key: test_master_key(),
            github: dead_github(),
            loops,
            personas: HashMap::new(),
            default_persona: None,
            oauth_redirect_uri: None,
            cors_origins: Vec::new(),
            parked_after_days: 3,
            identity_providers: IdentityProviders::default(),
            sign_in: SignIn::default(),
            mcp: idle_mcp(),
            mcp_oauth: McpOAuthContext::new(client(), None),
        };
        let team_store = store.clone();
        let state = TestState::new(state, store).await;
        (state, team_store, root.id, mid.id, leaf.id)
    }

    #[tokio::test]
    async fn a_user_answer_at_depth_routes_to_the_grandchild_leaf_without_any_model_relay() {
        let answer = "yes, push to main";
        // The root surfaces the question it read from its child, naming that
        // child; the binding row keeps the child's direct identity for the
        // root to act on and the origin leaf two levels down for the answer.
        // The root's only later turn reacts to the completion reports.
        let root_scripts: Arc<Mutex<VecDeque<Vec<Value>>>> =
            Arc::new(Mutex::new(VecDeque::from(vec![
                vec![tool_call_fragment(
                    "call-1",
                    "ask",
                    r#"{"message":"may I push?","options":["yes","no"],"child_id":"mid-s7api"}"#,
                )],
                vec![text_chunk("noted the report")],
            ])));
        // The mid-level session re-raises the leaf's question to its parent,
        // then later handles the leaf's completion report.
        let mid_scripts: Arc<Mutex<VecDeque<Vec<Value>>>> =
            Arc::new(Mutex::new(VecDeque::from(vec![
                vec![tool_call_fragment(
                    "call-1",
                    "ask",
                    r#"{"message":"may I push?","options":["yes","no"],"child_id":"leaf-s7api"}"#,
                )],
                vec![text_chunk("recorded the result")],
            ])));
        let leaf_scripts: Arc<Mutex<VecDeque<Vec<Value>>>> =
            Arc::new(Mutex::new(VecDeque::from(vec![
                vec![tool_call_fragment(
                    "call-1",
                    "ask",
                    r#"{"message":"may I push?","options":["yes","no"]}"#,
                )],
                vec![text_chunk("pushed to main")],
            ])));
        let (state, store, root_id, mid_id, leaf_id) =
            state_with_tree(root_scripts, mid_scripts, leaf_scripts).await;
        // The leaf's assignment is in its thread; waking it makes it ask, and
        // the surface chain climbs to the root on its own.
        state.loops.wake(&state.team, &leaf_id);
        let addr = serve(state.clone()).await;
        let client = client();

        wait_for("the chain to surface at the root", {
            let store = store.clone();
            let root_id = root_id.clone();
            move || {
                let store = store.clone();
                let root_id = root_id.clone();
                async move {
                    let stored = store.get_session(&root_id).await.unwrap().unwrap();
                    stored.state == SessionState::WaitingForInput
                        && store.get_pending_ask(&root_id).await.unwrap().is_some()
                        && store.model_calls(&root_id).await.unwrap().len() == 1
                }
            }
        })
        .await;
        let pending = store
            .get_pending_ask(&root_id)
            .await
            .unwrap()
            .expect("a pending ask");
        assert_eq!(
            pending.child_id, mid_id,
            "the row names the root's direct child, the session the root can message to cancel"
        );
        assert_eq!(
            pending.origin_leaf, leaf_id,
            "the row carries the origin leaf the user's answer routes to"
        );

        // The user answers; the answer routes verbatim to the leaf and no
        // model at any level is spent relaying it.
        let response = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/{root_id}/messages"
            ))
            .json(&json!({ "content": answer }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        wait_for("the leaf to resume and the reports to climb the tree", {
            let store = store.clone();
            let root_id = root_id.clone();
            let mid_id = mid_id.clone();
            let leaf_id = leaf_id.clone();
            move || {
                let store = store.clone();
                let root_id = root_id.clone();
                let mid_id = mid_id.clone();
                let leaf_id = leaf_id.clone();
                async move {
                    let root = store.get_session(&root_id).await.unwrap().unwrap();
                    let mid = store.get_session(&mid_id).await.unwrap().unwrap();
                    let leaf = store.get_session(&leaf_id).await.unwrap().unwrap();
                    root.state == SessionState::WaitingForInput
                        && store.model_calls(&root_id).await.unwrap().len() == 2
                        && mid.state == SessionState::Stopped
                        && store.model_calls(&mid_id).await.unwrap().len() == 2
                        && leaf.state == SessionState::Stopped
                        && store.model_calls(&leaf_id).await.unwrap().len() == 2
                }
            }
        })
        .await;

        // The answer reached the leaf verbatim; the root ran exactly the
        // surface turn and the report-reaction turn, and never messaged a
        // child to relay the answer.
        let leaf_messages = store.messages(&leaf_id, false).await.unwrap();
        let leaf_texts: Vec<&str> = leaf_messages
            .iter()
            .filter_map(|(_, message)| match &message.block {
                Block::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            leaf_texts,
            ["implement the change", answer, "pushed to main"],
            "the answer is the leaf's next message, verbatim"
        );
        let root_calls = store.model_calls(&root_id).await.unwrap();
        assert_eq!(
            root_calls.len(),
            2,
            "the answer routing spent no root model turn"
        );
        let root_tool_calls = store.tool_calls(&root_id).await.unwrap();
        assert!(
            !root_tool_calls
                .iter()
                .any(|call| call.name == "message_child"),
            "the root never relayed the answer: {root_tool_calls:?}"
        );
        let mid_tool_calls = store.tool_calls(&mid_id).await.unwrap();
        assert!(
            !mid_tool_calls
                .iter()
                .any(|call| call.name == "message_child"),
            "the mid-level session never relayed the answer: {mid_tool_calls:?}"
        );
        assert!(
            store.get_pending_ask(&root_id).await.unwrap().is_none(),
            "the binding is cleared once the ask is answered"
        );
    }

    #[tokio::test]
    async fn a_redirect_while_a_surfaced_ask_is_pending_wakes_the_root_and_keeps_the_binding() {
        let redirect = "stop the push attempt and review the README instead";
        let root_scripts: Arc<Mutex<VecDeque<Vec<Value>>>> =
            Arc::new(Mutex::new(VecDeque::from(vec![
                vec![tool_call_fragment(
                    "call-1",
                    "ask",
                    r#"{"message":"may I push?","options":["yes","no"],"child_id":"child-s6"}"#,
                )],
                // The redirect wakes the root, which decides to hold the
                // pending ask: it answers with text and does not message the
                // child, so the binding stays for a later answer.
                vec![text_chunk("understood — the question still stands")],
            ])));
        let child_scripts: Arc<Mutex<VecDeque<Vec<Value>>>> =
            Arc::new(Mutex::new(VecDeque::from(vec![vec![tool_call_fragment(
                "call-1",
                "ask",
                r#"{"message":"may I push?","options":["yes","no"]}"#,
            )]])));
        let (state, store, root_id, child_id) =
            state_with_child_tree(root_scripts, child_scripts).await;
        // The child's assignment is in its thread; waking it makes it ask.
        state.loops.wake(&state.team, &child_id);
        let addr = serve(state.clone()).await;
        let client = client();

        wait_for("the child to ask and the root to surface the bound ask", {
            let store = store.clone();
            let root_id = root_id.clone();
            move || {
                let store = store.clone();
                let root_id = root_id.clone();
                async move {
                    let stored = store.get_session(&root_id).await.unwrap().unwrap();
                    stored.state == SessionState::WaitingForInput
                        && store.get_pending_ask(&root_id).await.unwrap().is_some()
                        && store.model_calls(&root_id).await.unwrap().len() == 1
                }
            }
        })
        .await;
        let child_messages_before = store.messages(&child_id, false).await.unwrap().len();

        // The user redirects instead of answering: the message is an ordinary
        // root message, so the root wakes to decide the pending ask's fate.
        let response = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/{root_id}/messages"
            ))
            .json(&json!({ "content": redirect, "redirect": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        wait_for("the root's redirect turn to run and end", {
            let store = store.clone();
            let root_id = root_id.clone();
            move || {
                let store = store.clone();
                let root_id = root_id.clone();
                async move {
                    let stored = store.get_session(&root_id).await.unwrap().unwrap();
                    stored.state == SessionState::WaitingForInput
                        && store.model_calls(&root_id).await.unwrap().len() == 2
                }
            }
        })
        .await;

        // The redirect reached the root as a normal message...
        let root_messages = store.messages(&root_id, false).await.unwrap();
        assert!(
            root_messages.iter().any(
                |(_, message)| matches!(&message.block, Block::Text { text } if text == redirect)
            ),
            "the redirect text is in the root's thread"
        );
        // ...was never routed to the child...
        let child_messages = store.messages(&child_id, false).await.unwrap();
        assert_eq!(
            child_messages.len(),
            child_messages_before,
            "a redirect is not routed to the child"
        );
        assert!(!child_messages.iter().any(
            |(_, message)| matches!(&message.block, Block::Text { text } if text == redirect)
        ));
        let child = store.get_session(&child_id).await.unwrap().unwrap();
        assert_eq!(
            child.state,
            SessionState::WaitingForInput,
            "the child still waits on its question"
        );
        // ...and the binding stayed pending: the root chose to hold, so the
        // user can still answer the surfaced question.
        let pending = store.get_pending_ask(&root_id).await.unwrap().unwrap();
        assert_eq!(pending.child_id, child_id);
        let surfaced = root_messages
            .iter()
            .find_map(|(_, message)| match &message.block {
                Block::Ask(Ask {
                    child_id: Some(child_id),
                    answer,
                    ..
                }) if child_id == "child-s6" => Some(answer),
                _ => None,
            })
            .expect("the surfaced ask block exists");
        assert_eq!(surfaced, &None, "a held ask is not answered");
    }

    #[tokio::test]
    async fn a_persona_prompt_reaches_the_loop_as_the_system_prompt() {
        let store = test_store().await;
        let systems = Arc::new(Mutex::new(Vec::new()));
        let provider: Arc<dyn Provider> = Arc::new(RecordingProvider::new(systems.clone(), "test"));
        let personas = HashMap::from([(
            "coder".to_string(),
            PersonaConfig {
                model: "test".into(),
                permission: Permission::ReadWrite,
                allowed_tools: "*".into(),
                description: "Makes changes".into(),
                system_prompt: Some("You are the coder persona.".into()),
            },
        )]);
        let state = AppState {
            registry: Arc::new(NodeRegistry::new(Duration::from_secs(30))),
            commands: Arc::new(CommandQueue::new(Duration::from_secs(30))),
            tunnels: Arc::new(TunnelRegistry::new()),
            directory: Directory::new(store.database.pool.clone()),
            master_key: test_master_key(),
            github: dead_github(),
            loops: Arc::new(AgentRegistry::new(
                Models::fixed(HashMap::from([("test".to_string(), provider)]), None),
                personas.clone(),
            )),
            personas,
            default_persona: Some("coder".into()),
            oauth_redirect_uri: None,
            cors_origins: Vec::new(),
            parked_after_days: 3,
            identity_providers: IdentityProviders::default(),
            sign_in: SignIn::default(),
            mcp: idle_mcp(),
            mcp_oauth: McpOAuthContext::new(client(), None),
        };
        let state = TestState::new(state, store).await;

        let session = record_session(
            &state,
            json!({
                "node": "n1",
                "dir": "/tmp/x",
                "prompt": "hello"
            }),
        )
        .await;
        assert_eq!(session["persona"], "coder");

        wait_for(
            "the persona prompt to reach the provider's system prompt",
            {
                let systems = systems.clone();
                move || {
                    let systems = systems.clone();
                    async move {
                        let recorded = systems.lock().unwrap();
                        recorded
                            .iter()
                            .any(|system| system.contains("You are the coder persona."))
                    }
                }
            },
        )
        .await;

        let recorded = systems.lock().unwrap();
        let system = recorded.first().expect("a system prompt was recorded");
        assert!(system.contains("You are the coder persona."), "{system}");
    }

    #[tokio::test]
    async fn a_persona_switch_replaces_the_stored_session_fields_and_records_the_event() {
        let state = state_with_catalog(
            HashMap::from([
                (
                    "test".to_string(),
                    Arc::new(DummyProvider) as Arc<dyn Provider>,
                ),
                (
                    "cheap".to_string(),
                    Arc::new(DummyProvider) as Arc<dyn Provider>,
                ),
            ]),
            HashMap::from([
                (
                    "coder".to_string(),
                    persona_config("test", Permission::ReadWrite, "*", None),
                ),
                (
                    "reviewer".to_string(),
                    persona_config("cheap", Permission::ReadOnly, "file_read, grep", None),
                ),
            ]),
            Some("coder"),
        )
        .await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        let client = client();
        store
            .create_session(&session("s1"), TEST_USER)
            .await
            .unwrap();

        let response = client
            .patch(format!("http://{addr}/api/v1/teams/team-a/sessions/s1"))
            .json(&json!({ "persona": "reviewer" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let stored = store.get_session("s1").await.unwrap().unwrap();
        assert_eq!(stored.persona.as_deref(), Some("reviewer"));
        assert_eq!(stored.model, "cheap");
        assert_eq!(stored.permission, Permission::ReadOnly);
        assert_eq!(stored.allowed_tools, "file_read, grep");

        let session: Value = client
            .get(format!("http://{addr}/api/v1/teams/team-a/sessions/s1"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(session["persona"], "reviewer");
        assert_eq!(session["model"], "cheap");

        let frames = read_sse_frames(
            client
                .get(format!(
                    "http://{addr}/api/v1/teams/team-a/sessions/s1/events?after=0"
                ))
                .send()
                .await
                .unwrap(),
            |frames| {
                let has_persona = frames.iter().any(|frame| {
                    frame.data["event"]["kind"] == "persona"
                        && frame.data["event"]["persona"] == "reviewer"
                });
                let has_permission = frames.iter().any(|frame| {
                    frame.data["event"]["kind"] == "permission"
                        && frame.data["event"]["permission"] == "read_only"
                });
                has_persona && has_permission
            },
        )
        .await;
        let kinds: Vec<&str> = frames
            .iter()
            .filter_map(|frame| frame.data["event"]["kind"].as_str())
            .collect();
        assert_eq!(kinds, ["persona", "permission"]);
    }

    #[tokio::test]
    async fn a_session_patch_naming_persona_and_permission_applies_the_persona_first() {
        let state = state_with_catalog(
            HashMap::from([(
                "cheap".to_string(),
                Arc::new(DummyProvider) as Arc<dyn Provider>,
            )]),
            HashMap::from([(
                "reviewer".to_string(),
                persona_config("cheap", Permission::ReadOnly, "file_read, grep", None),
            )]),
            Some("reviewer"),
        )
        .await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        store
            .create_session(&session("s1"), TEST_USER)
            .await
            .unwrap();

        let response = client()
            .patch(format!("http://{addr}/api/v1/teams/team-a/sessions/s1"))
            .json(&json!({ "persona": "reviewer", "permission": "read_write" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let stored = store.get_session("s1").await.unwrap().unwrap();
        assert_eq!(stored.persona.as_deref(), Some("reviewer"));
        assert_eq!(stored.model, "cheap");
        assert_eq!(
            stored.permission,
            Permission::ReadWrite,
            "the permission named beside the persona wins"
        );
    }

    #[tokio::test]
    async fn a_patch_or_delete_of_an_unknown_session_is_not_found_or_done() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let client = client();

        let patch = client
            .patch(format!("http://{addr}/api/v1/teams/team-a/sessions/ghost"))
            .json(&json!({ "permission": "read_only" }))
            .send()
            .await
            .unwrap();
        assert_eq!(patch.status(), StatusCode::NOT_FOUND);
        let delete = client
            .delete(format!("http://{addr}/api/v1/teams/team-a/sessions/ghost"))
            .send()
            .await
            .unwrap();
        assert_eq!(delete.status(), StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn the_routes_before_the_prefixes_are_gone() {
        let state = test_state().await;
        state
            .store
            .create_session(&session("s1"), TEST_USER)
            .await
            .unwrap();
        let addr = serve(state.clone()).await;
        let client = client();
        let get = reqwest::Method::GET;
        let post = reqwest::Method::POST;
        for (method, path) in [
            (get.clone(), "/sessions"),
            (post.clone(), "/sessions"),
            (get.clone(), "/sessions/s1"),
            (get.clone(), "/sessions/s1/events"),
            (get.clone(), "/sessions/s1/history?before=10"),
            (
                get.clone(),
                "/api/v1/teams/team-a/sessions/s1/history?before=10",
            ),
            (post.clone(), "/sessions/s1/messages"),
            (post.clone(), "/sessions/s1/permission"),
            (post.clone(), "/sessions/s1/persona"),
            (post.clone(), "/api/v1/teams/team-a/sessions/s1/permission"),
            (post.clone(), "/api/v1/teams/team-a/sessions/s1/persona"),
            (post.clone(), "/clone"),
            (post.clone(), "/dev"),
            (post.clone(), "/stop"),
            (get.clone(), "/nodes"),
            (get.clone(), "/personas"),
            (get.clone(), "/projects"),
            (get.clone(), "/skills/repos"),
            (post.clone(), "/skills/repos/owner%2Facme/enabled"),
            (get.clone(), "/mcp/servers"),
            (post.clone(), "/mcp/servers/srv/enabled"),
            (post.clone(), "/api/v1/teams/team-a/mcp/servers/srv/enabled"),
            (get.clone(), "/push/key"),
            (post.clone(), "/poll"),
            (get.clone(), "/tunnel/node/n1"),
        ] {
            let response = client
                .request(method.clone(), format!("http://{addr}{path}"))
                .json(&json!({}))
                .send()
                .await
                .unwrap();
            // Outside `/api/` a GET loads the front end's page, and the front
            // end takes no other method.
            let expected = if path.starts_with("/api/") {
                StatusCode::NOT_FOUND
            } else if method == get {
                StatusCode::OK
            } else {
                StatusCode::METHOD_NOT_ALLOWED
            };
            assert_eq!(response.status(), expected, "{method} {path}");
            if expected == StatusCode::OK {
                assert_eq!(
                    response.headers()[header::CONTENT_TYPE],
                    "text/html; charset=utf-8",
                    "{method} {path}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_persona_switch_to_an_unknown_persona_is_refused_and_changes_nothing() {
        let state = state_with_catalog(
            HashMap::from([(
                "test".to_string(),
                Arc::new(DummyProvider) as Arc<dyn Provider>,
            )]),
            HashMap::from([(
                "coder".to_string(),
                persona_config("test", Permission::ReadWrite, "*", None),
            )]),
            Some("coder"),
        )
        .await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        let client = client();
        store
            .create_session(&session("s1"), TEST_USER)
            .await
            .unwrap();

        let response = client
            .patch(format!("http://{addr}/api/v1/teams/team-a/sessions/s1"))
            .json(&json!({ "persona": "ghost" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(error_code(response).await, "persona_not_found");

        let stored = store.get_session("s1").await.unwrap().unwrap();
        assert_eq!(stored.persona.as_deref(), Some("coder"));
        assert_eq!(stored.model, "test");
        assert_eq!(stored.permission, Permission::ReadWrite);
        assert!(
            store.events_after("s1", 0).await.unwrap().is_empty(),
            "a refused switch records nothing"
        );

        // A missing session 404s even when the persona exists.
        let response = client
            .patch(format!("http://{addr}/api/v1/teams/team-a/sessions/ghost"))
            .json(&json!({ "persona": "coder" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn the_next_model_call_after_a_persona_switch_uses_the_new_persona() {
        let coder_systems = Arc::new(Mutex::new(Vec::new()));
        let reviewer_systems = Arc::new(Mutex::new(Vec::new()));
        let providers: HashMap<String, Arc<dyn Provider>> = HashMap::from([
            (
                "test".to_string(),
                Arc::new(RecordingProvider::new(coder_systems.clone(), "test"))
                    as Arc<dyn Provider>,
            ),
            (
                "beta".to_string(),
                Arc::new(RecordingProvider::new(reviewer_systems.clone(), "beta"))
                    as Arc<dyn Provider>,
            ),
        ]);
        let personas = HashMap::from([
            (
                "coder".to_string(),
                persona_config(
                    "test",
                    Permission::ReadWrite,
                    "*",
                    Some("You are the coder persona."),
                ),
            ),
            (
                "reviewer".to_string(),
                persona_config(
                    "beta",
                    Permission::ReadOnly,
                    "file_read, grep",
                    Some("You are the reviewer persona."),
                ),
            ),
        ]);
        let state = state_with_catalog(providers, personas, Some("coder")).await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        let client = client();

        let session = record_session(
            &state,
            json!({
                "node": "n1",
                "dir": "/tmp/x",
                "prompt": "hello"
            }),
        )
        .await;
        let id = session["id"].as_str().unwrap().to_string();

        wait_for("the first model call to run under the coder persona", {
            let store = store.clone();
            let id = id.clone();
            move || {
                let store = store.clone();
                let id = id.clone();
                async move {
                    let calls = store.model_calls(&id).await.unwrap();
                    calls.len() == 1 && calls[0].model == "test"
                }
            }
        })
        .await;
        {
            let recorded = coder_systems.lock().unwrap();
            assert!(
                recorded
                    .iter()
                    .any(|system| system.contains("You are the coder persona.")),
                "the coder provider saw its own system prompt"
            );
        }

        let response = client
            .patch(format!("http://{addr}/api/v1/teams/team-a/sessions/{id}"))
            .json(&json!({ "persona": "reviewer" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let stored = store.get_session(&id).await.unwrap().unwrap();
        assert_eq!(stored.model, "beta");
        assert_eq!(stored.permission, Permission::ReadOnly);

        let response = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/{id}/messages"
            ))
            .json(&json!({ "content": "continue" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        wait_for("the second model call to run under the reviewer persona", {
            let store = store.clone();
            let id = id.clone();
            move || {
                let store = store.clone();
                let id = id.clone();
                async move {
                    let calls = store.model_calls(&id).await.unwrap();
                    calls.len() == 2 && calls[1].model == "beta"
                }
            }
        })
        .await;
        let recorded = reviewer_systems.lock().unwrap();
        assert!(
            recorded
                .iter()
                .any(|system| system.contains("You are the reviewer persona.")),
            "the reviewer provider saw its own system prompt"
        );
        assert!(
            !recorded
                .iter()
                .any(|system| system.contains("You are the coder persona.")),
            "the switch replaced the old persona's system prompt"
        );
    }

    #[tokio::test]
    async fn a_persona_switch_mid_turn_does_not_abort_the_running_turn() {
        let slow_requests = Arc::new(AtomicUsize::new(0));
        let (slow_addr, slow_requests_observed) =
            fake_provider_with_delay_and_requests(Duration::from_millis(500), slow_requests).await;
        let fast_addr = fake_provider().await;
        let providers: HashMap<String, Arc<dyn Provider>> = HashMap::from([
            (
                "test".to_string(),
                openai_provider_with_model(slow_addr, "test"),
            ),
            (
                "beta".to_string(),
                openai_provider_with_model(fast_addr, "beta"),
            ),
        ]);
        let personas = HashMap::from([
            (
                "coder".to_string(),
                persona_config("test", Permission::ReadWrite, "*", None),
            ),
            (
                "reviewer".to_string(),
                persona_config("beta", Permission::ReadOnly, "*", None),
            ),
        ]);
        let state = state_with_catalog(providers, personas, Some("coder")).await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        let client = client();

        let session = record_session(
            &state,
            json!({
                "node": "n1",
                "dir": "/tmp/x",
                "prompt": "hello"
            }),
        )
        .await;
        let id = session["id"].as_str().unwrap().to_string();

        // The slow provider holds its first delta, so the request is still in
        // flight when the switch lands.
        wait_for("the slow turn's request to reach the provider", || {
            let observed = slow_requests_observed.clone();
            async move { observed.load(Ordering::Relaxed) >= 1 }
        })
        .await;

        let response = client
            .patch(format!("http://{addr}/api/v1/teams/team-a/sessions/{id}"))
            .json(&json!({ "persona": "reviewer" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        // The running turn is not aborted: it finishes under the model it
        // started with and the session reaches waiting_for_input.
        wait_for("the in-flight turn to finish", {
            let store = store.clone();
            let id = id.clone();
            move || {
                let store = store.clone();
                let id = id.clone();
                async move {
                    let stored = store.get_session(&id).await.unwrap().unwrap();
                    stored.state == SessionState::WaitingForInput
                }
            }
        })
        .await;
        let calls = store.model_calls(&id).await.unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].model, "test",
            "the running turn keeps the model it started under"
        );

        let response = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/{id}/messages"
            ))
            .json(&json!({ "content": "continue" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        wait_for("the next turn to run under the switched model", {
            let store = store.clone();
            let id = id.clone();
            move || {
                let store = store.clone();
                let id = id.clone();
                async move {
                    let calls = store.model_calls(&id).await.unwrap();
                    calls.len() == 2 && calls[1].model == "beta"
                }
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_persona_switch_toggles_the_executor_permission_only_when_it_differs() {
        // A stub node whose relay records every permission operation it
        // receives, reached through a registered tunnel like a node's.
        let seen: Arc<Mutex<Vec<Permission>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_for_node = seen.clone();

        let (cp_side, node_side) = tokio::io::duplex(1 << 20);
        let (cp_tunnel, _) = Tunnel::new(cp_side);
        let (node_tunnel, mut opens) = Tunnel::new(node_side);
        let tunnels = Arc::new(TunnelRegistry::new());
        // The session helper puts s1 on node n1 of the test team, and the
        // registry is keyed by team and node, so that tunnel is what the
        // permission toggle opens on.
        tunnels.register(&test_team(), "n1", cp_tunnel);
        tokio::spawn(async move {
            while let Some(event) = opens.recv().await {
                let tunnel = node_tunnel.clone();
                let seen = seen_for_node.clone();
                tokio::spawn(async move {
                    let Some(mut logical) = tunnel.attach(event.conn_id, event.rx) else {
                        return;
                    };
                    let Ok(Some(ToolOp::SetPermission { permission })) =
                        read_tool_frame::<_, ToolOp>(&mut logical).await
                    else {
                        return;
                    };
                    seen.lock().unwrap().push(permission);
                    let _ = write_tool_frame(&mut logical, &ToolMsg::Ack).await;
                });
            }
        });

        let store = test_store().await;
        let state = AppState {
            registry: Arc::new(NodeRegistry::new(Duration::from_secs(30))),
            commands: Arc::new(CommandQueue::new(Duration::from_secs(30))),
            tunnels,
            directory: Directory::new(store.database.pool.clone()),
            master_key: test_master_key(),
            github: dead_github(),
            loops: Arc::new(AgentRegistry::new(
                Models::fixed(
                    HashMap::from([(
                        "m".to_string(),
                        Arc::new(DummyProvider) as Arc<dyn Provider>,
                    )]),
                    None,
                ),
                HashMap::new(),
            )),
            personas: HashMap::from([
                (
                    "coder".to_string(),
                    persona_config("m", Permission::ReadWrite, "*", None),
                ),
                (
                    "reviewer".to_string(),
                    persona_config("m", Permission::ReadOnly, "*", None),
                ),
                (
                    "architect".to_string(),
                    persona_config("m", Permission::ReadWrite, "*", None),
                ),
            ]),
            default_persona: Some("coder".into()),
            oauth_redirect_uri: None,
            cors_origins: Vec::new(),
            parked_after_days: 3,
            identity_providers: IdentityProviders::default(),
            sign_in: SignIn::default(),
            mcp: idle_mcp(),
            mcp_oauth: McpOAuthContext::new(client(), None),
        };
        let state = TestState::new(state, store).await;
        let store = state.store.clone();
        store
            .create_session(&session("s1"), TEST_USER)
            .await
            .unwrap();
        let addr = serve(state.clone()).await;
        let client = client();

        // coder (read_write) -> reviewer (read_only): the executor toggles.
        let response = client
            .patch(format!("http://{addr}/api/v1/teams/team-a/sessions/s1"))
            .json(&json!({ "persona": "reviewer" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            *seen.lock().unwrap(),
            [Permission::ReadOnly],
            "the executor receives the new read-only permission"
        );

        // reviewer (read_only) -> architect (read_write): the executor toggles.
        let response = client
            .patch(format!("http://{addr}/api/v1/teams/team-a/sessions/s1"))
            .json(&json!({ "persona": "architect" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            store
                .get_session("s1")
                .await
                .unwrap()
                .unwrap()
                .persona
                .as_deref(),
            Some("architect")
        );
        {
            let permissions = seen.lock().unwrap();
            assert_eq!(*permissions, [Permission::ReadOnly, Permission::ReadWrite]);
        }

        // architect (read_write) -> coder (read_write): the permission does
        // not differ, so the executor is not touched again.
        let response = client
            .patch(format!("http://{addr}/api/v1/teams/team-a/sessions/s1"))
            .json(&json!({ "persona": "coder" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            seen.lock().unwrap().len(),
            2,
            "a same-permission switch never reaches the executor"
        );
        assert_eq!(
            store
                .get_session("s1")
                .await
                .unwrap()
                .unwrap()
                .persona
                .as_deref(),
            Some("coder")
        );
    }

    #[tokio::test]
    async fn events_stream_replays_after_a_sequence() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        let client = client();

        store
            .create_session(&session("s1"), TEST_USER)
            .await
            .unwrap();
        store
            .append_message(
                "s1",
                Role::User,
                &Block::Text {
                    text: "hello".into(),
                },
            )
            .await
            .unwrap();
        store
            .set_state("s1", SessionState::WaitingForInput)
            .await
            .unwrap();

        let frames = read_sse_frames(
            client
                .get(format!(
                    "http://{addr}/api/v1/teams/team-a/sessions/s1/events"
                ))
                .send()
                .await
                .unwrap(),
            |frames| frames.len() >= 2,
        )
        .await;
        let seqs: Vec<i64> = frames
            .iter()
            .map(|frame| frame.data["seq"].as_i64().unwrap())
            .collect();
        assert_eq!(seqs, [1, 2]);
        assert!(
            frames
                .iter()
                .all(|frame| frame.event.as_deref() == Some("event")),
            "durable frames are named event"
        );
        assert_eq!(frames[0].id.as_deref(), Some("1"), "the sse id is the seq");
        assert_eq!(frames[1].id.as_deref(), Some("2"), "the sse id is the seq");
        assert_eq!(frames[0].data["event"]["kind"], "message");
        assert_eq!(frames[1].data["event"]["kind"], "state");
        assert_eq!(frames[1].data["event"]["state"], "waiting_for_input");

        let frames = read_sse_frames(
            client
                .get(format!(
                    "http://{addr}/api/v1/teams/team-a/sessions/s1/events?after=1"
                ))
                .send()
                .await
                .unwrap(),
            |frames| !frames.is_empty(),
        )
        .await;
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].data["seq"], 2);

        // A cursor past the last event replays nothing; the stream stays open
        // polling for new durable events, so no frame arrives.
        let frames = read_sse_frames_for(
            client
                .get(format!(
                    "http://{addr}/api/v1/teams/team-a/sessions/s1/events?after=2"
                ))
                .send()
                .await
                .unwrap(),
            Duration::from_secs(2),
        )
        .await;
        assert!(frames.is_empty());
    }

    #[tokio::test]
    async fn the_persona_avatar_routes_are_gone() {
        let state = state_with_personas(&["m"], &[("builder", "m")], None).await;
        let addr = serve(state.clone()).await;
        let client = client();
        for (method, path) in [
            (reqwest::Method::GET, "/api/v1/personas/builder/avatar"),
            (reqwest::Method::PUT, "/api/v1/personas/builder/avatar"),
            (reqwest::Method::DELETE, "/api/v1/personas/builder/avatar"),
            (
                reqwest::Method::POST,
                "/api/v1/personas/builder/avatar/shuffle",
            ),
        ] {
            let response = client
                .request(method.clone(), format!("http://{addr}{path}"))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{method} {path}");
            assert_eq!(error_code(response).await, "not_found", "{method} {path}");
        }
        let listed: Value = signed_get(format!("http://{addr}/api/v1/teams/team-a/personas"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            listed,
            serde_json::json!([{
                "name": "builder",
                "description": "",
                "model": "m",
                "permission": "read_write",
                "default": false,
                "state": "not_set_up"
            }])
        );
    }

    #[tokio::test]
    async fn the_session_list_and_detail_carry_each_sessions_overview() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        store
            .create_session(&session("s1"), TEST_USER)
            .await
            .unwrap();
        store
            .append_model_call(
                "s1",
                "m",
                "model-name",
                "p",
                None,
                "completion",
                Some(1),
                None,
                Some(1),
                Some(0.5),
            )
            .await
            .unwrap();
        store
            .set_todos(
                "s1",
                &[json!({ "id": "1", "content": "a", "status": "done" })],
            )
            .await
            .unwrap();

        let list: serde_json::Value =
            signed_get(format!("http://{addr}/api/v1/teams/team-a/sessions"))
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
        assert_eq!(
            list[0]["id"], "s1",
            "the row's own fields stay at the top level"
        );
        assert_eq!(list[0]["cost"], 0.5);
        assert_eq!(list[0]["asking"], false);
        assert_eq!(
            list[0]["tasks"],
            json!({ "total": 1, "done": 1, "in_progress": 0 })
        );

        let detail: serde_json::Value =
            signed_get(format!("http://{addr}/api/v1/teams/team-a/sessions/s1"))
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
        assert_eq!(detail["cost"], 0.5);
        let parsed: Session = serde_json::from_value(detail).unwrap();
        assert_eq!(
            parsed.id, "s1",
            "a client that reads a plain session still can"
        );
    }

    #[tokio::test]
    async fn the_client_session_list_carries_each_sessions_status() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        let mut root = session("root");
        root.state = SessionState::WaitingForInput;
        store.create_session(&root, TEST_USER).await.unwrap();
        let mut kid = child_session("kid", "root");
        kid.state = SessionState::WaitingForInput;
        kid.created_at_secs += 1;
        store.create_session(&kid, TEST_USER).await.unwrap();
        let mut leaf = child_session("leaf", "kid");
        leaf.owner_id = "root".into();
        leaf.state = SessionState::WaitingForInput;
        leaf.created_at_secs += 2;
        store.create_session(&leaf, TEST_USER).await.unwrap();
        store
            .append_message(
                "root",
                Role::Assistant,
                &Block::Ask(Ask {
                    child_id: Some("kid".into()),
                    answer: None,
                    origin: Some("leaf".into()),
                    ..Ask::new(vec![Question::plain("Which one?", vec![])])
                }),
            )
            .await
            .unwrap();

        let list: Vec<serde_json::Value> =
            signed_get(format!("http://{addr}/api/v1/teams/team-a/sessions"))
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
        let status = |id: &str| {
            let view = list.iter().find(|view| view["id"] == id).unwrap();
            (
                view["status"]["word"].as_str().unwrap().to_string(),
                view["status"]["caption"].as_str().unwrap().to_string(),
            )
        };
        assert_eq!(
            status("root"),
            (
                "needs you".to_string(),
                "passed a question from Reviewer 2 to you".to_string()
            )
        );
        assert_eq!(status("kid").0, "waiting");
        assert_eq!(status("leaf").0, "asks you");
        let view = list.iter().find(|view| view["id"] == "root").unwrap();
        assert_eq!(view["asking"], true, "the overview stays at the top level");
    }

    #[tokio::test]
    async fn the_trees_route_gives_each_tree_a_card_with_the_question_its_root_stored() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        let mut root = session("root");
        root.state = SessionState::WaitingForInput;
        store.create_session(&root, TEST_USER).await.unwrap();
        let mut kid = child_session("kid", "root");
        kid.state = SessionState::WaitingForInput;
        kid.created_at_secs += 1;
        store.create_session(&kid, TEST_USER).await.unwrap();
        let mut busy = session("busy");
        busy.created_at_secs += 10;
        store.create_session(&busy, TEST_USER).await.unwrap();
        store
            .append_message(
                "root",
                Role::Assistant,
                &Block::Ask(Ask {
                    child_id: Some("kid".into()),
                    answer: None,
                    origin: Some("kid".into()),
                    ..Ask::new(vec![Question::plain(
                        "Which one?\nThe first or the second.",
                        vec![],
                    )])
                }),
            )
            .await
            .unwrap();

        let cards: Vec<serde_json::Value> =
            signed_get(format!("http://{addr}/api/v1/teams/team-a/trees"))
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
        let groups: Vec<(&str, &str)> = cards
            .iter()
            .map(|card| {
                (
                    card["root"]["id"].as_str().unwrap(),
                    card["group"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(groups, vec![("busy", "working"), ("root", "needs_you")]);
        assert_eq!(
            cards[1]["question"],
            json!({ "origin": "kid", "caption": "Which one?" })
        );
        assert_eq!(cards[1]["members"][1]["status"]["word"], "asks you");
        assert_eq!(cards[0]["question"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn the_trees_query_finds_a_tree_by_any_sessions_summary_brief_or_prompt() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        let mut by_summary = session("by-summary");
        by_summary.prompt = Some("Do the thing".into());
        store.create_session(&by_summary, TEST_USER).await.unwrap();
        store
            .set_summary("by-summary", "Fix the Heartbeat retry")
            .await
            .unwrap();
        let mut by_brief = session("by-brief");
        by_brief.prompt = Some("Port the HEARTBEAT map\nwith care".into());
        by_brief.created_at_secs += 1;
        store.create_session(&by_brief, TEST_USER).await.unwrap();
        let mut by_prompt = session("by-prompt");
        by_prompt.prompt = Some("Tidy the docs\nand the heartbeat notes".into());
        by_prompt.created_at_secs += 2;
        store.create_session(&by_prompt, TEST_USER).await.unwrap();
        let mut other = session("other");
        other.prompt = Some("Write the vault broker".into());
        other.created_at_secs += 3;
        store.create_session(&other, TEST_USER).await.unwrap();
        let mut by_child = session("by-child");
        by_child.created_at_secs += 4;
        store.create_session(&by_child, TEST_USER).await.unwrap();
        let mut child = child_session("child", "by-child");
        child.prompt = Some("Check the heartbeat logs".into());
        store.create_session(&child, TEST_USER).await.unwrap();

        let ids = |query: &'static str| async move {
            let cards: Vec<Value> =
                signed_get(format!("http://{addr}/api/v1/teams/team-a/trees{query}"))
                    .await
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
            cards
                .iter()
                .map(|card| card["root"]["id"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids("?q=heartbeat").await,
            ["by-child", "by-prompt", "by-brief", "by-summary"]
        );
        assert_eq!(ids("?q=VAULT%20broker").await, ["other"]);
        assert_eq!(ids("?q=").await.len(), 5);
        assert_eq!(ids("").await.len(), 5);
    }

    fn decided(title: &str) -> bosun_common::decision::NewDecision {
        bosun_common::decision::NewDecision {
            title: title.into(),
            why: "because".into(),
            options_considered: Vec::new(),
            files: Vec::new(),
            made: bosun_common::decision::DecisionMade::Alone,
        }
    }

    /// The text of root `id`'s newest message.
    pub(crate) async fn newest_text(store: &TeamStore, id: &str) -> String {
        let messages = store.messages(id, true).await.unwrap();
        match &messages.last().unwrap().1.block {
            Block::Text { text } => text.clone(),
            block => panic!("the newest message is not a text: {block:?}"),
        }
    }

    #[tokio::test]
    async fn a_trees_decisions_are_listed_newest_first_from_any_member() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        store
            .create_session(&session("root"), TEST_USER)
            .await
            .unwrap();
        store
            .create_session(&child_session("kid", "root"), TEST_USER)
            .await
            .unwrap();
        store
            .record_decision("kid", &decided("first"), "call-decide")
            .await
            .unwrap();
        store
            .record_decision("root", &decided("second"), "call-decide")
            .await
            .unwrap();

        let body: Value = signed_get(format!(
            "http://{addr}/api/v1/teams/team-a/sessions/kid/decisions"
        ))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
        assert_eq!(
            (&body["need_you"], &body["made_alone"]),
            (&json!(2), &json!(2))
        );
        let listed = body["decisions"].as_array().unwrap();
        let titles: Vec<&str> = listed
            .iter()
            .map(|d| d["title"].as_str().unwrap())
            .collect();
        assert_eq!(titles, ["second", "first"]);
        assert_eq!(listed[1]["session_id"], "kid");
        assert_eq!(listed[1]["made"], "alone");
        assert_eq!(listed[1]["state"], "open");
        assert_eq!(
            (
                &listed[1]["needs_reader"],
                &listed[1]["can_keep"],
                &listed[1]["can_change"]
            ),
            (&json!(true), &json!(true), &json!(true)),
            "the moves the decision allows come with it"
        );

        let missing = signed_get(format!(
            "http://{addr}/api/v1/teams/team-a/sessions/gone/decisions"
        ))
        .await
        .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        assert_eq!(error_code(missing).await, "session_not_found");
    }

    #[tokio::test]
    async fn keep_sets_a_decision_kept_once_and_refuses_what_its_state_forbids() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        let client = client();
        store
            .create_session(&session("root"), TEST_USER)
            .await
            .unwrap();
        let decision = store
            .record_decision("root", &decided("first"), "call-decide")
            .await
            .unwrap();
        let patch = |id: i64, state: &'static str| {
            client
                .patch(format!("http://{addr}/api/v1/teams/team-a/decisions/{id}"))
                .json(&json!({ "state": state }))
                .send()
        };

        let kept = patch(decision.id, "kept").await.unwrap();
        assert_eq!(kept.status(), StatusCode::OK);
        assert_eq!(kept.json::<Value>().await.unwrap()["state"], "kept");
        assert_eq!(
            store
                .get_decision(decision.id)
                .await
                .unwrap()
                .unwrap()
                .state,
            DecisionState::Kept
        );

        let again = patch(decision.id, "kept").await.unwrap();
        assert_eq!(again.status(), StatusCode::CONFLICT);
        assert_eq!(error_code(again).await, "decision_state_invalid");
        let other = patch(decision.id, "changed").await.unwrap();
        assert_eq!(other.status(), StatusCode::CONFLICT);
        assert_eq!(error_code(other).await, "decision_state_invalid");
        let missing = patch(9_999, "kept").await.unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        assert_eq!(error_code(missing).await, "decision_not_found");
    }

    #[tokio::test]
    async fn change_sets_a_decision_changed_and_sends_the_root_the_instruction() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        let client = client();
        store
            .create_session(&session("root"), TEST_USER)
            .await
            .unwrap();
        store
            .create_session(&child_session("kid", "root"), TEST_USER)
            .await
            .unwrap();
        let decision = store
            .record_decision("kid", &decided("Retry in the sender"), "call-decide")
            .await
            .unwrap();
        let change = |id: i64, instruction: &'static str| {
            client
                .post(format!(
                    "http://{addr}/api/v1/teams/team-a/decisions/{id}/change"
                ))
                .json(&json!({ "instruction": instruction }))
                .send()
        };

        let empty = change(decision.id, "  ").await.unwrap();
        assert_eq!(empty.status(), StatusCode::BAD_REQUEST);
        assert_eq!(error_code(empty).await, "message_empty");

        let changed = change(decision.id, "retry in the receiver").await.unwrap();
        assert_eq!(changed.status(), StatusCode::OK);
        assert_eq!(changed.json::<Value>().await.unwrap()["state"], "changed");
        assert_eq!(
            newest_text(&store, "root").await,
            bosun_common::decision::change_message(
                &decision.clone().in_state(DecisionState::Changed),
                "retry in the receiver",
                &[],
            ),
            "the tree's root receives the instruction with the decision named"
        );

        let twice = change(decision.id, "again").await.unwrap();
        assert_eq!(twice.status(), StatusCode::CONFLICT);
        assert_eq!(error_code(twice).await, "decision_state_invalid");
        let missing = change(9_999, "x").await.unwrap();
        assert_eq!(error_code(missing).await, "decision_not_found");
    }

    /// A state with a scripted provider and node `n1` up, serving, with
    /// root `root` that recorded a decision alone between `the task` and
    /// `after the decision`, as the loop writes a `decide` call.
    async fn state_with_a_decision(
        replies: &[&str],
    ) -> (
        TestState,
        SocketAddr,
        Arc<Mutex<Vec<Value>>>,
        Arc<Mutex<Vec<NodeCommand>>>,
        tokio::task::JoinHandle<()>,
        bosun_common::decision::Decision,
    ) {
        let scripts = Arc::new(Mutex::new(
            replies
                .iter()
                .map(|reply| vec![text_chunk(reply)])
                .collect::<VecDeque<_>>(),
        ));
        let (state, _, bodies) = state_with_provider(scripts).await;
        state.registry.upsert(
            &state.team,
            "n1",
            "0.5.5",
            UpdateStatus::default(),
            SystemTime::now(),
        );
        let addr = serve(state.clone()).await;
        let seen: Arc<Mutex<Vec<NodeCommand>>> = Arc::new(Mutex::new(Vec::new()));
        let node = fake_node(&state, addr, "n1", seen.clone());

        let store = &state.store;
        let mut root = session("root");
        root.model = "main-model".into();
        root.state = SessionState::WaitingForInput;
        store.create_session(&root, TEST_USER).await.unwrap();
        let text = |text: &str| Block::Text { text: text.into() };
        store
            .append_message("root", Role::User, &text("the task"))
            .await
            .unwrap();
        store
            .append_message(
                "root",
                Role::Assistant,
                &Block::ToolCall {
                    id: "call-decide".into(),
                    name: "decide".into(),
                    args: json!({"title": "Retry in the sender", "why": "because"}),
                    continues_completion: false,
                },
            )
            .await
            .unwrap();
        let decision = store
            .record_decision("root", &decided("Retry in the sender"), "call-decide")
            .await
            .unwrap();
        store
            .append_message(
                "root",
                Role::User,
                &Block::ToolResult {
                    id: "call-decide".into(),
                    name: "decide".into(),
                    is_error: false,
                    content: json!({"decision_id": decision.id}),
                },
            )
            .await
            .unwrap();
        store
            .append_message("root", Role::Assistant, &text("after the decision"))
            .await
            .unwrap();
        (state, addr, bodies, seen, node, decision)
    }

    fn chat_texts(thread: &[(i64, bosun_common::session::Message)]) -> Vec<String> {
        thread
            .iter()
            .filter_map(|(_, message)| match &message.block {
                Block::Text { text } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn the_first_message_about_a_decision_opens_a_read_only_chat_cut_at_the_decision() {
        let (state, addr, bodies, seen, node, decision) =
            state_with_a_decision(&["the chat's first answer", "a", "b", "c"]).await;
        let client = client();
        let send = |id: i64, content: &'static str| {
            client
                .post(format!(
                    "http://{addr}/api/v1/teams/team-a/decisions/{id}/messages"
                ))
                .json(&json!({ "content": content }))
                .send()
        };

        let sent = send(decision.id, "why not cap it at 10 s?").await.unwrap();
        assert_eq!(
            sent.status(),
            StatusCode::OK,
            "{}",
            sent.text().await.unwrap_or_default()
        );
        let opened: bosun_common::decision::Decision = sent.json().await.unwrap();
        let chat_id = opened
            .chat_session_id
            .clone()
            .expect("the decision names its chat");
        assert_eq!(opened.state, DecisionState::Open, "the state stays");

        let chat = state.store.get_session(&chat_id).await.unwrap().unwrap();
        assert_eq!(chat.permission, Permission::ReadOnly);
        assert_eq!(
            chat.allowed_tools,
            "file_read,grep,glob,history_read,webfetch,skill"
        );
        assert_eq!(
            (chat.parent_id.as_deref(), chat.owner_id.as_str()),
            (None, chat_id.as_str())
        );
        assert_eq!((chat.node.as_str(), chat.dir.as_str()), ("n1", "/tmp/x"));
        let started = seen
            .lock()
            .unwrap()
            .iter()
            .filter_map(|command| match command {
                NodeCommand::Start {
                    session_id,
                    dir,
                    permission,
                    ..
                } if *session_id == chat_id => Some((dir.clone(), *permission)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            started,
            [(Some(PathBuf::from("/tmp/x")), Permission::ReadOnly)],
            "the chat reads the maker's working copy and changes nothing"
        );
        assert_eq!(
            state.store.messages("root", true).await.unwrap().len(),
            4,
            "the message goes to the chat, not to the root"
        );

        wait_for("the chat to answer", || {
            let store = state.store.clone();
            let chat_id = chat_id.clone();
            async move {
                chat_texts(&store.messages(&chat_id, true).await.unwrap())
                    .contains(&"the chat's first answer".to_string())
            }
        })
        .await;
        let request = bodies
            .lock()
            .unwrap()
            .iter()
            .find(|body| body.to_string().contains("why not cap it at 10 s?"))
            .cloned()
            .expect("the chat asked its model");
        let text = request["messages"].to_string();
        assert!(text.contains("the task") && text.contains("call-decide"));
        assert!(
            !text.contains("after the decision"),
            "the chat knows nothing after the decision: {text}"
        );
        let tools: Vec<&str> = request["tools"]
            .as_array()
            .map(|tools| {
                tools
                    .iter()
                    .filter_map(|tool| tool["function"]["name"].as_str())
                    .collect()
            })
            .unwrap_or_default();
        assert!(
            !tools
                .iter()
                .any(|name| ["shell", "edit", "decide", "ask", "spawn"].contains(name)),
            "{tools:?}"
        );

        let again = send(decision.id, "and 20 s?").await.unwrap();
        assert_eq!(again.status(), StatusCode::OK);
        let again: bosun_common::decision::Decision = again.json().await.unwrap();
        assert_eq!(again.chat_session_id.as_deref(), Some(chat_id.as_str()));
        assert!(
            chat_texts(&state.store.messages(&chat_id, true).await.unwrap())
                .contains(&"and 20 s?".to_string()),
            "a later message goes to the same chat"
        );
        let starts = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|command| matches!(command, NodeCommand::Start { .. }))
            .count();
        assert_eq!(starts, 1, "one chat per decision");

        let crew: Value = signed_get(format!(
            "http://{addr}/api/v1/teams/team-a/sessions/{chat_id}/crew"
        ))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
        let items = crew["items"].to_string();
        assert!(items.contains("why not cap it at 10 s?"));
        assert!(
            !items.contains("the task"),
            "the reader's view of the chat starts with the chat"
        );
        node.abort();

        assert_eq!(
            error_code(send(decision.id, "").await.unwrap()).await,
            "message_empty"
        );
        assert_eq!(
            error_code(send(9_999, "hi").await.unwrap()).await,
            "decision_not_found"
        );
    }

    #[tokio::test]
    async fn a_first_message_that_loses_the_race_goes_to_the_chat_that_won() {
        let (state, addr, _, seen, node, decision) = state_with_a_decision(&["a", "b"]).await;
        node.abort();
        // Another first message opens the chat while this one waits for the
        // node to start its executor.
        let store = state.store.clone();
        let id = decision.id;
        let node = fake_node_with(
            &state,
            addr,
            "n1",
            seen.clone(),
            Arc::new(move || {
                let store = store.clone();
                Box::pin(async move {
                    let mut won = session("chat-won");
                    won.permission = Permission::ReadOnly;
                    store
                        .open_decision_chat(id, &won, TEST_USER, &[], "the other message")
                        .await
                        .unwrap();
                })
            }),
        );

        let sent = client()
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/decisions/{id}/messages"
            ))
            .json(&json!({ "content": "why?" }))
            .send()
            .await
            .unwrap();
        assert_eq!(sent.status(), StatusCode::OK);
        let sent: bosun_common::decision::Decision = sent.json().await.unwrap();
        assert_eq!(sent.chat_session_id.as_deref(), Some("chat-won"));
        assert_eq!(
            chat_texts(&state.store.messages("chat-won", true).await.unwrap())
                .last()
                .map(String::as_str),
            Some("why?"),
            "the message goes to the chat that won"
        );
        let lost = seen
            .lock()
            .unwrap()
            .iter()
            .find_map(|command| match command {
                NodeCommand::Start { session_id, .. } => Some(session_id.clone()),
                _ => None,
            })
            .unwrap();
        assert!(state.store.get_session(&lost).await.unwrap().is_none());
        wait_for("the losing executor to stop", || {
            let seen = seen.clone();
            let lost = lost.clone();
            async move {
                seen.lock().unwrap().iter().any(|command| {
                    matches!(command, NodeCommand::Stop { session_id, .. } if *session_id == lost)
                })
            }
        })
        .await;
        node.abort();
    }

    #[tokio::test]
    async fn a_chat_needs_its_makers_model_and_node() {
        let (state, addr, _, _, node, _) = state_with_a_decision(&[]).await;
        let decision_of = |id: &'static str, model: &'static str, node: &'static str| {
            let store = state.store.clone();
            async move {
                let mut maker = session(id);
                maker.model = model.into();
                maker.node = node.into();
                store.create_session(&maker, TEST_USER).await.unwrap();
                store
                    .record_decision(id, &decided("t"), "call")
                    .await
                    .unwrap()
                    .id
            }
        };
        let off_node = decision_of("off-node", "main-model", "n9").await;
        let no_model = decision_of("no-model", "missing", "n1").await;
        let send = |id: i64| {
            client()
                .post(format!(
                    "http://{addr}/api/v1/teams/team-a/decisions/{id}/messages"
                ))
                .json(&json!({ "content": "why?" }))
                .send()
        };
        let refused = send(off_node).await.unwrap();
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
        assert_eq!(error_code(refused).await, "node_not_up");
        let refused = send(no_model).await.unwrap();
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
        assert_eq!(error_code(refused).await, "chat_model_not_configured");
        node.abort();
    }

    #[tokio::test]
    async fn a_decision_chat_is_no_tree_and_no_session_of_work() {
        let (state, addr, _, _, node, decision) =
            state_with_a_decision(&["answer", "a", "b"]).await;
        let client = client();
        let opened: bosun_common::decision::Decision = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/decisions/{}/messages",
                decision.id
            ))
            .json(&json!({ "content": "why?" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let chat_id = opened.chat_session_id.unwrap();
        let get = |path: &'static str| {
            let client = client.clone();
            async move {
                client
                    .get(format!("http://{addr}/api/v1/teams/team-a{path}"))
                    .send()
                    .await
                    .unwrap()
                    .json::<Value>()
                    .await
                    .unwrap()
            }
        };
        let ids = |list: &Value, field: &str| -> Vec<String> {
            list.as_array()
                .unwrap()
                .iter()
                .map(|each| each.pointer(field).unwrap().as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(ids(&get("/trees").await, "/root/id"), ["root"]);
        assert_eq!(ids(&get("/sessions").await, "/id"), ["root"]);
        let nodes = get("/nodes").await;
        assert_eq!(nodes[0]["sessions"], 1, "the chat is not counted");
        let crew = get("/sessions/root/crew").await;
        assert_eq!(ids(&crew["members"], "/id"), ["root"]);
        assert!(
            state.store.get_session(&chat_id).await.unwrap().is_some(),
            "the chat is a session of its own"
        );

        let stopped = client
            .delete(format!("http://{addr}/api/v1/teams/team-a/sessions/root"))
            .send()
            .await
            .unwrap();
        assert_eq!(stopped.status(), StatusCode::NO_CONTENT);
        assert!(
            state.store.get_session(&chat_id).await.unwrap().is_none(),
            "the chat goes with its tree"
        );
        node.abort();
    }

    #[tokio::test]
    async fn revise_sends_the_root_the_decision_change_with_the_chat_and_ends_the_chat() {
        let (state, addr, _, seen, node, decision) = state_with_a_decision(&[
            "it cannot tell a lost beat",
            "a",
            "the root's reply",
            "b",
            "c",
        ])
        .await;
        let client = client();
        let opened: bosun_common::decision::Decision = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/decisions/{}/messages",
                decision.id
            ))
            .json(&json!({ "content": "why not the receiver?" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let chat_id = opened.chat_session_id.unwrap();
        wait_for("the chat to answer and wait", || {
            let store = state.store.clone();
            let chat_id = chat_id.clone();
            async move {
                store.get_session(&chat_id).await.unwrap().unwrap().state
                    == SessionState::WaitingForInput
            }
        })
        .await;

        let changed = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/decisions/{}/change",
                decision.id
            ))
            .json(&json!({ "instruction": "retry in the receiver" }))
            .send()
            .await
            .unwrap();
        assert_eq!(changed.status(), StatusCode::OK);
        let root_thread = chat_texts(&state.store.messages("root", true).await.unwrap());
        let sent = root_thread
            .iter()
            .find(|text| text.contains("retry in the receiver"))
            .expect("the root receives the change");
        assert!(
            sent.contains("Reader: why not the receiver?")
                && sent.contains("Agent: it cannot tell a lost beat"),
            "{sent}"
        );
        assert_eq!(
            state
                .store
                .get_session(&chat_id)
                .await
                .unwrap()
                .unwrap()
                .state,
            SessionState::Stopped,
            "the chat ends"
        );
        wait_for("the chat's executor to stop", || {
            let seen = seen.clone();
            let chat_id = chat_id.clone();
            async move {
                seen.lock().unwrap().iter().any(|command| {
                    matches!(command, NodeCommand::Stop { session_id, .. } if *session_id == chat_id)
                })
            }
        })
        .await;
        node.abort();
        assert!(
            !chat_texts(&state.store.messages(&chat_id, true).await.unwrap()).is_empty(),
            "and stays readable"
        );
        let refused = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/decisions/{}/messages",
                decision.id
            ))
            .json(&json!({ "content": "one more" }))
            .send()
            .await
            .unwrap();
        assert_eq!(refused.status(), StatusCode::CONFLICT);
        assert_eq!(error_code(refused).await, "decision_changed");
    }

    #[tokio::test]
    async fn a_tree_card_counts_its_open_decisions_made_alone() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        store
            .create_session(&session("root"), TEST_USER)
            .await
            .unwrap();
        store
            .create_session(&child_session("kid", "root"), TEST_USER)
            .await
            .unwrap();
        store
            .record_decision("kid", &decided("a"), "call-decide")
            .await
            .unwrap();
        let kept = store
            .record_decision("root", &decided("b"), "call-decide")
            .await
            .unwrap();
        store
            .record_decision("root", &decided("c"), "call-decide")
            .await
            .unwrap();
        store
            .set_decision_state(kept.id, DecisionState::Kept)
            .await
            .unwrap();
        let cards: Vec<Value> = signed_get(format!("http://{addr}/api/v1/teams/team-a/trees"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(cards[0]["open_decisions"], 2);
    }

    #[tokio::test]
    async fn since_you_left_counts_the_decisions_made_alone_after_the_seen_time() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        let client = client();
        store
            .create_session(&session("root"), TEST_USER)
            .await
            .unwrap();
        store
            .record_decision("root", &decided("before"), "call-decide")
            .await
            .unwrap();
        let since = || async {
            client
                .get(format!("http://{addr}/api/v1/teams/team-a/reader/since"))
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()["decisions_alone"]
                .clone()
        };
        assert_eq!(since().await, 1, "with no time seen every decision counts");

        let seen = client
            .put(format!("http://{addr}/api/v1/teams/team-a/reader"))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()["seen_at_ms"]
            .as_u64()
            .unwrap();
        // The decision's time is in milliseconds, so the next one must be
        // recorded in a later millisecond than the seen time.
        wait_for("the clock to pass the seen time", || async move {
            bosun_common::time::unix_ms(SystemTime::now()) > seen
        })
        .await;
        assert_eq!(since().await, 0);
        store
            .record_decision("root", &decided("after"), "call-decide")
            .await
            .unwrap();
        store
            .record_decision(
                "root",
                &bosun_common::decision::NewDecision {
                    made: bosun_common::decision::DecisionMade::WithReader,
                    ..decided("with the reader")
                },
                "call-decide",
            )
            .await
            .unwrap();
        assert_eq!(since().await, 1);
    }

    #[tokio::test]
    async fn since_you_left_counts_what_happened_after_the_readers_seen_time() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        let client = client();
        let work = |at_ms: u64| Event::Activity {
            at_ms,
            phase: bosun_common::session::ActivityPhase::WakeStarted,
        };
        let mut done = session("done");
        done.state = SessionState::WaitingForInput;
        store.create_session(&done, TEST_USER).await.unwrap();
        store.append_event("done", &work(1_000)).await.unwrap();
        store
            .append_model_call(
                "done",
                "m",
                "model-name",
                "p",
                None,
                "completion",
                None,
                None,
                None,
                Some(0.25),
            )
            .await
            .unwrap();
        let mut asks = session("asks");
        asks.state = SessionState::WaitingForInput;
        store.create_session(&asks, TEST_USER).await.unwrap();
        store
            .append_message(
                "asks",
                Role::Assistant,
                &Block::Ask(Ask {
                    child_id: None,
                    answer: None,
                    origin: None,
                    ..Ask::new(vec![Question::plain("Which one?", vec![])])
                }),
            )
            .await
            .unwrap();
        let since = || async {
            client
                .get(format!("http://{addr}/api/v1/teams/team-a/reader/since"))
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        };

        let never = since().await;
        assert_eq!(never["seen_at_ms"], Value::Null);
        assert_eq!(
            never["finished"], 1,
            "with no time seen every quiet tree counts"
        );
        assert_eq!(never["cost"], 0.25);
        assert_eq!(never["parked_after_days"], 3);

        let before = bosun_common::time::unix_ms(SystemTime::now());
        let answer = client
            .put(format!("http://{addr}/api/v1/teams/team-a/reader"))
            .send()
            .await
            .unwrap();
        assert_eq!(answer.status(), StatusCode::OK);
        let seen = answer.json::<Value>().await.unwrap()["seen_at_ms"]
            .as_u64()
            .unwrap();
        assert!(seen >= before, "the control plane's clock sets the time");
        assert_eq!(
            since().await,
            json!({
                "seen_at_ms": seen,
                "finished": 0,
                "need_you": 1,
                "decisions_alone": 0,
                "cost": 0.0,
                "unknown_cost_calls": 0,
                "parked_after_days": 3,
            })
        );

        store.append_event("done", &work(seen + 1)).await.unwrap();
        assert_eq!(since().await["finished"], 1);
    }

    #[tokio::test]
    async fn the_trees_route_says_whether_each_roots_node_is_up() {
        let state = test_state().await;
        let store = state.store.clone();
        state.registry.upsert(
            &state.team,
            "n1",
            "1.0.0",
            UpdateStatus::default(),
            SystemTime::now(),
        );
        let addr = serve(state.clone()).await;
        store
            .create_session(&session("on-n1"), TEST_USER)
            .await
            .unwrap();
        let mut elsewhere = session("on-n2");
        elsewhere.node = "n2".into();
        elsewhere.created_at_secs += 1;
        store.create_session(&elsewhere, TEST_USER).await.unwrap();

        let cards: Vec<serde_json::Value> =
            signed_get(format!("http://{addr}/api/v1/teams/team-a/trees"))
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
        let up: Vec<(&str, bool)> = cards
            .iter()
            .map(|card| {
                (
                    card["root"]["id"].as_str().unwrap(),
                    card["node_up"].as_bool().unwrap(),
                )
            })
            .collect();
        assert_eq!(up, vec![("on-n2", false), ("on-n1", true)]);
    }

    #[tokio::test]
    async fn events_stream_replays_and_polls_activity_events() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        let client = client();

        store
            .create_session(&session("s1"), TEST_USER)
            .await
            .unwrap();
        store
            .append_event(
                "s1",
                &Event::Activity {
                    at_ms: 1_700_000_000_000,
                    phase: bosun_common::session::ActivityPhase::WakeStarted,
                },
            )
            .await
            .unwrap();

        // The second activity is appended only once the client has received
        // the replayed first one, so it cannot be part of the connect's
        // replay: it can only arrive on the poll that follows.
        let (received_tx, mut received_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let writer = store.clone();
        tokio::spawn(async move {
            if received_rx.recv().await.is_some() {
                writer
                    .append_event(
                        "s1",
                        &Event::Activity {
                            at_ms: 1_700_000_000_001,
                            phase: bosun_common::session::ActivityPhase::WakeDropped {
                                reason: "redundant".into(),
                            },
                        },
                    )
                    .await
                    .unwrap();
            }
        });

        let mut received = Some(received_tx);
        let frames = read_sse_frames(
            client
                .get(format!(
                    "http://{addr}/api/v1/teams/team-a/sessions/s1/events"
                ))
                .send()
                .await
                .unwrap(),
            move |frames| {
                if frames
                    .iter()
                    .any(|frame| frame.data["event"]["phase"] == "wake_started")
                    && let Some(tx) = received.take()
                {
                    let _ = tx.send(());
                }
                frames
                    .iter()
                    .any(|frame| frame.data["event"]["phase"] == "wake_dropped")
            },
        )
        .await;

        // Replay: an activity appended before the connect arrives from the
        // store, carrying its phase and its payload timestamp.
        let replayed = frames
            .iter()
            .find(|frame| frame.data["event"]["phase"] == "wake_started")
            .expect("the activity event is replayed from the store");
        assert_eq!(replayed.data["event"]["kind"], "activity");
        assert_eq!(replayed.data["event"]["at_ms"], 1_700_000_000_000_i64);
        let seq = replayed.data["seq"].as_i64().expect("a seq");
        assert_eq!(replayed.id.as_deref(), Some(seq.to_string().as_str()));

        // Poll: an activity appended while attached arrives on the open
        // connection, past the replay.
        assert!(
            frames
                .iter()
                .any(|frame| frame.data["event"]["phase"] == "wake_dropped"),
            "the poll delivers an activity appended while attached"
        );
    }

    #[tokio::test]
    async fn events_stream_delivers_the_terminal_state_live() {
        let provider_addr = fake_provider_with_delay(Duration::from_millis(800)).await;
        let store = test_store().await;
        let state = AppState {
            registry: Arc::new(NodeRegistry::new(Duration::from_secs(30))),
            commands: Arc::new(CommandQueue::new(Duration::from_secs(30))),
            tunnels: Arc::new(TunnelRegistry::new()),
            directory: Directory::new(store.database.pool.clone()),
            master_key: test_master_key(),
            github: dead_github(),
            loops: Arc::new(AgentRegistry::new(
                Models::fixed(
                    HashMap::from([("test".to_string(), openai_provider(provider_addr))]),
                    None,
                ),
                HashMap::new(),
            )),
            personas: HashMap::from([(
                "test".to_string(),
                PersonaConfig {
                    model: "test".into(),
                    permission: Permission::ReadWrite,
                    allowed_tools: "*".into(),
                    description: String::new(),
                    system_prompt: None,
                },
            )]),
            default_persona: Some("test".into()),
            oauth_redirect_uri: None,
            cors_origins: Vec::new(),
            parked_after_days: 3,
            identity_providers: IdentityProviders::default(),
            sign_in: SignIn::default(),
            mcp: idle_mcp(),
            mcp_oauth: McpOAuthContext::new(client(), None),
        };
        let state = TestState::new(state, store).await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        let client = client();

        let id = record_session(
            &state,
            json!({
                "node": "n1",
                "dir": "/tmp/x",
                "persona": "test",
                "prompt": "hello"
            }),
        )
        .await["id"]
            .as_str()
            .unwrap()
            .to_string();

        // Connect while the first turn is still in flight: the terminal state
        // can then only arrive live, not from replay.
        wait_for("the turn to start running", || {
            let store = store.clone();
            let id = id.clone();
            async move {
                let stored = store.get_session(&id).await.unwrap().unwrap();
                stored.state == SessionState::Running
            }
        })
        .await;

        let frames = read_sse_frames(
            client
                .get(format!(
                    "http://{addr}/api/v1/teams/team-a/sessions/{id}/events?after=0"
                ))
                .send()
                .await
                .unwrap(),
            |frames| {
                frames.iter().any(|frame| {
                    frame.data["event"]["kind"] == "state"
                        && frame.data["event"]["state"] == "waiting_for_input"
                })
            },
        )
        .await;
        let state_frame = frames
            .iter()
            .find(|frame| {
                frame.data["event"]["kind"] == "state"
                    && frame.data["event"]["state"] == "waiting_for_input"
            })
            .expect("the terminal state event arrives on the open stream");
        let seq = state_frame.data["seq"].as_i64().expect("a seq");
        assert_eq!(
            state_frame.id.as_deref(),
            Some(seq.to_string().as_str()),
            "the sse id matches the seq"
        );
        let delta = frames
            .iter()
            .find(|frame| frame.event.as_deref() == Some("delta"))
            .expect("the turn's live output arrives as a delta frame");
        assert_eq!(delta.data, json!({ "text": "hi" }));
        assert_eq!(delta.id, None, "a delta is not a cursor");
    }

    #[tokio::test]
    async fn events_stream_resumes_from_last_event_id() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        let client = client();

        store
            .create_session(&session("s1"), TEST_USER)
            .await
            .unwrap();
        store
            .append_message(
                "s1",
                Role::User,
                &Block::Text {
                    text: "hello".into(),
                },
            )
            .await
            .unwrap();
        store
            .set_state("s1", SessionState::WaitingForInput)
            .await
            .unwrap();

        // EventSource reconnects with Last-Event-ID instead of `after=`, so
        // the stream must resume past the replayed seq.
        let frames = read_sse_frames(
            client
                .get(format!(
                    "http://{addr}/api/v1/teams/team-a/sessions/s1/events"
                ))
                .header("last-event-id", "1")
                .send()
                .await
                .unwrap(),
            |frames| !frames.is_empty(),
        )
        .await;
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].data["seq"], 2);
        assert_eq!(frames[0].data["event"]["kind"], "state");
    }

    /// Three user messages, each followed by a state change: seq 1 to 6.
    async fn three_turns(store: &TeamStore) {
        store
            .create_session(&session("s1"), TEST_USER)
            .await
            .unwrap();
        for text in ["one", "two", "three"] {
            store
                .append_message("s1", Role::User, &Block::Text { text: text.into() })
                .await
                .unwrap();
            store
                .set_state("s1", SessionState::WaitingForInput)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn events_stream_with_tail_replays_the_newest_messages_after_a_history_frame() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        let client = client();
        three_turns(&store).await;

        let frames = read_sse_frames(
            client
                .get(format!(
                    "http://{addr}/api/v1/teams/team-a/sessions/s1/events?tail=2"
                ))
                .send()
                .await
                .unwrap(),
            |frames| frames.len() >= 5,
        )
        .await;
        assert_eq!(frames[0].event.as_deref(), Some("history"));
        assert_eq!(frames[0].data, json!({ "before": 3, "more": true }));
        assert_eq!(frames[0].id, None, "the history frame is not a cursor");
        let seqs: Vec<i64> = frames[1..]
            .iter()
            .map(|frame| frame.data["seq"].as_i64().unwrap())
            .collect();
        assert_eq!(seqs, [3, 4, 5, 6]);
    }

    #[tokio::test]
    async fn events_stream_with_tail_continues_live_without_repeating_the_replay() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        let client = client();
        three_turns(&store).await;

        let response = client
            .get(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/s1/events?tail=1"
            ))
            .send()
            .await
            .unwrap();
        let appended = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            store
                .append_message(
                    "s1",
                    Role::User,
                    &Block::Text {
                        text: "four".into(),
                    },
                )
                .await
                .unwrap();
        });
        let frames = read_sse_frames(response, |frames| frames.len() >= 4).await;
        appended.await.unwrap();
        let seqs: Vec<i64> = frames[1..]
            .iter()
            .map(|frame| frame.data["seq"].as_i64().unwrap())
            .collect();
        assert_eq!(
            seqs,
            [5, 6, 7],
            "the poll starts after the replay's last seq"
        );
    }

    #[tokio::test]
    async fn events_stream_with_tail_zero_replays_one_message_not_the_session() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        let client = client();
        three_turns(&store).await;

        let frames = read_sse_frames(
            client
                .get(format!(
                    "http://{addr}/api/v1/teams/team-a/sessions/s1/events?tail=0"
                ))
                .send()
                .await
                .unwrap(),
            |frames| frames.len() >= 3,
        )
        .await;
        assert_eq!(frames[0].data["before"], 5);
        let seqs: Vec<i64> = frames[1..]
            .iter()
            .map(|frame| frame.data["seq"].as_i64().unwrap())
            .collect();
        assert_eq!(seqs, [5, 6]);
    }

    #[tokio::test]
    async fn events_stream_with_tail_on_an_empty_session_says_there_is_nothing_older() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        let client = client();
        store
            .create_session(&session("s1"), TEST_USER)
            .await
            .unwrap();

        let frames = read_sse_frames(
            client
                .get(format!(
                    "http://{addr}/api/v1/teams/team-a/sessions/s1/events?tail=5"
                ))
                .send()
                .await
                .unwrap(),
            |frames| !frames.is_empty(),
        )
        .await;
        assert_eq!(frames[0].event.as_deref(), Some("history"));
        assert_eq!(frames[0].data, json!({ "before": null, "more": false }));
    }

    #[tokio::test]
    async fn history_caps_the_page_and_never_answers_more_with_an_empty_page() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        let client = client();
        store
            .create_session(&session("s1"), TEST_USER)
            .await
            .unwrap();
        for index in 0..HISTORY_PAGE_MAX + 5 {
            store
                .append_message(
                    "s1",
                    Role::User,
                    &Block::Text {
                        text: index.to_string(),
                    },
                )
                .await
                .unwrap();
        }
        let newest = i64::try_from(HISTORY_PAGE_MAX + 5).unwrap();

        let page: Value = client
            .get(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/s1/events/history?before={}&messages=100000",
                newest + 1
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(page["events"].as_array().unwrap().len(), HISTORY_PAGE_MAX);
        assert_eq!(page["more"], true);

        let page: Value = client
            .get(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/s1/events/history?before=3&messages=0"
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(page["events"].as_array().unwrap().len(), 1);
        assert_eq!(page["events"][0]["seq"], 2);
    }

    #[tokio::test]
    async fn events_stream_resumes_from_a_cursor_whatever_the_tail() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        let client = client();
        three_turns(&store).await;

        // EventSource reconnects to the same URL, tail included, and sends the
        // last seq it saw: the stream resumes there and sends no history frame.
        let frames = read_sse_frames(
            client
                .get(format!(
                    "http://{addr}/api/v1/teams/team-a/sessions/s1/events?tail=1"
                ))
                .header("last-event-id", "4")
                .send()
                .await
                .unwrap(),
            |frames| frames.len() >= 2,
        )
        .await;
        let seqs: Vec<i64> = frames
            .iter()
            .map(|frame| frame.data["seq"].as_i64().unwrap())
            .collect();
        assert_eq!(seqs, [5, 6]);
    }

    #[tokio::test]
    async fn history_returns_the_page_before_a_seq() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        let client = client();
        three_turns(&store).await;

        let page: Value = client
            .get(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/s1/events/history?before=5&messages=1"
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let seqs: Vec<i64> = page["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|frame| frame["seq"].as_i64().unwrap())
            .collect();
        assert_eq!(seqs, [3, 4]);
        assert_eq!(page["events"][0]["event"]["kind"], "message");
        assert_eq!(page["more"], true);

        let page: Value = client
            .get(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/s1/events/history?before=3"
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(page["events"].as_array().unwrap().len(), 2);
        assert_eq!(page["more"], false);

        let response = client
            .get(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/ghost/events/history?before=3"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_clone_with_an_unconfigured_persona_rejects_before_the_node_sees_a_command() {
        let state = test_state().await;
        enrol_test_node(state.directory.pool(), TEST_TEAM, "n1").await;
        state.registry.upsert(
            &state.team,
            "n1",
            "0.5.5",
            UpdateStatus::default(),
            SystemTime::now(),
        );
        let addr = serve(state.clone()).await;
        let client = client();

        let response = client
            .post(format!("http://{addr}/api/v1/teams/team-a/sessions"))
            .json(&json!({
                "node": "n1",
                "source": { "clone": { "repo_url": "https://example.com/repo" } },
                "persona": "ghost"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(error_code(response).await, "persona_not_found");
        assert!(
            !state.commands.pending(&state.team, "n1"),
            "the node must never receive a command"
        );
        assert!(state.store.list_sessions().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_dir_session_with_an_unconfigured_persona_rejects_before_the_node_sees_a_command() {
        let state = test_state().await;
        enrol_test_node(state.directory.pool(), TEST_TEAM, "n1").await;
        state.registry.upsert(
            &state.team,
            "n1",
            "0.5.5",
            UpdateStatus::default(),
            SystemTime::now(),
        );
        let addr = serve(state.clone()).await;
        let client = client();

        let response = client
            .post(format!("http://{addr}/api/v1/teams/team-a/sessions"))
            .json(&json!({
                "node": "n1",
                "source": { "dir": { "path": "/tmp/x" } },
                "persona": "ghost"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(error_code(response).await, "persona_not_found");
        assert!(
            !state.commands.pending(&state.team, "n1"),
            "the node must never receive a command"
        );
        assert!(state.store.list_sessions().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_clone_without_any_persona_rejects_before_the_node_sees_a_command() {
        let state = test_state().await;
        enrol_test_node(state.directory.pool(), TEST_TEAM, "n1").await;
        state.registry.upsert(
            &state.team,
            "n1",
            "0.5.5",
            UpdateStatus::default(),
            SystemTime::now(),
        );
        let addr = serve(state.clone()).await;
        let client = client();

        let response = client
            .post(format!("http://{addr}/api/v1/teams/team-a/sessions"))
            .json(&json!({
                "node": "n1",
                "source": { "clone": { "repo_url": "https://example.com/repo" } }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(error_code(response).await, "no_persona");
        assert!(
            !state.commands.pending(&state.team, "n1"),
            "the node must never receive a command"
        );
        assert!(state.store.list_sessions().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn tunnel_accepts_an_enrolled_node_with_no_sessions() {
        let state = test_state().await;
        let token = enrol_test_node(state.directory.pool(), TEST_TEAM, "ghost").await;
        let addr = serve(state.clone()).await;

        let stream = TcpStream::connect(addr).await.unwrap();
        let (mut sender, conn) =
            http1::handshake::<_, http_body_util::Empty<bytes::Bytes>>(TokioIo::new(stream))
                .await
                .unwrap();
        tokio::spawn(async move {
            let _ = conn.with_upgrades().await;
        });
        let request = HttpRequest::builder()
            .method("GET")
            .uri("/node/v1/tunnel/ghost")
            .header(header::HOST, addr.to_string())
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONNECTION, "upgrade")
            .header(header::UPGRADE, "bosun-tunnel")
            .body(http_body_util::Empty::<bytes::Bytes>::new())
            .unwrap();
        let response = sender.send_request(request).await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::SWITCHING_PROTOCOLS,
            "the tunnel must not depend on sessions: a node's tunnel can arrive before its first poll or session"
        );
    }

    #[tokio::test]
    async fn session_404s() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let client = client();

        let response = client
            .get(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/missing"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        let response = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/missing/messages"
            ))
            .json(&json!({ "content": "hi" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn model_calls_endpoint_returns_totals_and_rows() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        let client = client();

        store
            .create_session(&session("s1"), TEST_USER)
            .await
            .unwrap();
        store
            .append_model_call(
                "s1",
                "claude",
                "model-name",
                "anthropic",
                None,
                "completion",
                Some(100),
                None,
                Some(50),
                Some(0.125),
            )
            .await
            .unwrap();
        store
            .append_model_call(
                "s1",
                "claude",
                "model-name",
                "anthropic",
                None,
                "completion",
                Some(200),
                Some(150),
                Some(10),
                None,
            )
            .await
            .unwrap();
        store
            .append_model_call(
                "s1",
                "claude",
                "model-name",
                "anthropic",
                None,
                "compaction",
                Some(1000),
                None,
                None,
                Some(0.25),
            )
            .await
            .unwrap();

        let response = client
            .get(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/s1/model-calls"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let summary: Value = response.json().await.unwrap();

        let calls = summary["calls"].as_array().unwrap();
        assert_eq!(calls.len(), 3);
        assert_eq!(
            calls[2]["kind"], "compaction",
            "rows come oldest first, newest last"
        );
        assert_eq!(calls[0]["cost"], 0.125, "the row carries its recorded cost");
        assert_eq!(
            calls[2]["cost"], 0.25,
            "the newest call's cost is recorded on its row"
        );
        assert_eq!(summary["total_input_tokens"], 1300);
        assert_eq!(
            summary["total_cached_input_tokens"], 150,
            "calls that reported no cache count add nothing"
        );
        assert_eq!(summary["total_output_tokens"], 60);
        assert_eq!(summary["total_cost"], 0.375);
        assert_eq!(
            summary["unknown_cost_calls"], 1,
            "a call without a cost is counted, not summed"
        );
        assert_eq!(summary["completion_calls"], 2);
        assert_eq!(summary["compaction_calls"], 1);

        let response = client
            .get(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/missing/model-calls"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn stop_is_idempotent_and_removes_the_session() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        let client = client();

        store
            .create_session(&session("s1"), TEST_USER)
            .await
            .unwrap();

        let response = client
            .delete(format!("http://{addr}/api/v1/teams/team-a/sessions/s1"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let sessions: Value = client
            .get(format!("http://{addr}/api/v1/teams/team-a/sessions"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(sessions.as_array().unwrap().len(), 0);

        let response = client
            .delete(format!("http://{addr}/api/v1/teams/team-a/sessions/s1"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn stop_with_the_node_down_still_reaches_the_node_on_its_next_poll() {
        let state = test_state().await;
        let store = state.store.clone();
        let addr = serve(state.clone()).await;
        let client = client();

        store
            .create_session(&session("s1"), TEST_USER)
            .await
            .unwrap();

        let response = client
            .delete(format!("http://{addr}/api/v1/teams/team-a/sessions/s1"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(
            state.commands.pending(&state.team, "n1"),
            "the stop command must be waiting for the node's next poll"
        );
        assert!(store.get_session("s1").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn node_update_enqueues_an_update_command_with_the_cp_version() {
        let state = test_state().await;
        state.registry.upsert(
            &state.team,
            "n1",
            "0.5.5",
            UpdateStatus::default(),
            SystemTime::now(),
        );
        let addr = serve(state.clone()).await;
        let client = client();

        let response = client
            .post(format!("http://{addr}/api/v1/teams/team-a/nodes/n1/update"))
            .json(&json!({ "force": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);

        let command = state
            .commands
            .next(&state.team, "n1")
            .await
            .expect("the update command must be queued");
        let NodeCommand::Update { version, force, .. } = command else {
            panic!("the queued command must be an update");
        };
        assert_eq!(version, bosun_common::version::VERSION);
        assert!(force);
    }

    #[tokio::test]
    async fn node_update_is_fire_and_forget_and_keeps_no_pending_reply() {
        let state = test_state().await;
        state.registry.upsert(
            &state.team,
            "n1",
            "0.5.5",
            UpdateStatus::default(),
            SystemTime::now(),
        );
        let addr = serve(state.clone()).await;
        let client = client();

        let response = client
            .post(format!("http://{addr}/api/v1/teams/team-a/nodes/n1/update"))
            .json(&json!({ "force": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert!(
            state.commands.pending(&state.team, "n1"),
            "the update command must be waiting for the node's next poll"
        );

        let command = state
            .commands
            .next(&state.team, "n1")
            .await
            .expect("the update command must be queued");
        assert!(matches!(command, NodeCommand::Update { .. }));
        assert!(
            !state.commands.pending(&state.team, "n1"),
            "a fire-and-forget update must leave no reply channel behind"
        );
    }

    #[tokio::test]
    async fn node_update_defaults_force_to_false() {
        let state = test_state().await;
        state.registry.upsert(
            &state.team,
            "n1",
            "0.5.5",
            UpdateStatus::default(),
            SystemTime::now(),
        );
        let addr = serve(state.clone()).await;
        let client = client();

        let response = client
            .post(format!("http://{addr}/api/v1/teams/team-a/nodes/n1/update"))
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);

        let command = state
            .commands
            .next(&state.team, "n1")
            .await
            .expect("the update command must be queued");
        let NodeCommand::Update { force, .. } = command else {
            panic!("the queued command must be an update");
        };
        assert!(!force);
    }

    #[tokio::test]
    async fn node_update_refuses_a_node_that_predates_the_version_handshake() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let client = client();

        state.registry.upsert(
            &state.team,
            "n1",
            "",
            UpdateStatus::default(),
            SystemTime::now(),
        );
        let response = client
            .post(format!("http://{addr}/api/v1/teams/team-a/nodes/n1/update"))
            .json(&json!({ "force": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(error_code(response).await, "node_predates_auto_update");
        assert!(
            !state.commands.pending(&state.team, "n1"),
            "a node without a version must never receive an update command"
        );

        state.registry.upsert(
            &state.team,
            "n2",
            "not-a-version",
            UpdateStatus::default(),
            SystemTime::now(),
        );
        let response = client
            .post(format!("http://{addr}/api/v1/teams/team-a/nodes/n2/update"))
            .json(&json!({ "force": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(
            !state.commands.pending(&state.team, "n2"),
            "a node with an unparsable version must never receive an update command"
        );
    }

    #[tokio::test]
    async fn node_update_rejects_an_unknown_node_without_queueing() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let client = client();

        let response = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/nodes/ghost/update"
            ))
            .json(&json!({ "force": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(error_code(response).await, "node_not_up");
        assert!(!state.commands.pending(&state.team, "ghost"));
    }

    /// A tree of two live loops (root and child) whose first turns are held
    /// in flight for `delay`, plus the store and the loop registry, for the
    /// interrupt-ladder test.
    async fn state_with_ladder_tree(
        root_scripts: Arc<Mutex<VecDeque<Vec<Value>>>>,
        child_scripts: Arc<Mutex<VecDeque<Vec<Value>>>>,
        delay: Duration,
    ) -> (
        TestState,
        TeamStore,
        String,
        String,
        Arc<AtomicUsize>,
        Arc<AtomicUsize>,
    ) {
        let (root_addr, root_requests, _) = delayed_scripted_provider(root_scripts, delay).await;
        let (child_addr, child_requests, _) = delayed_scripted_provider(child_scripts, delay).await;
        let store = test_store().await;
        let mut root = session("root-s8l");
        root.model = "root-model".into();
        root.persona = None;
        let mut child = child_session("child-s8l", "root-s8l");
        child.model = "child-model".into();
        child.persona = None;
        store.create_session(&root, TEST_USER).await.unwrap();
        store.create_session(&child, TEST_USER).await.unwrap();
        store
            .append_message(
                &root.id,
                Role::User,
                &Block::Text {
                    text: "oversee the review".into(),
                },
            )
            .await
            .unwrap();
        store
            .append_message(
                &child.id,
                Role::User,
                &Block::Text {
                    text: "review the change".into(),
                },
            )
            .await
            .unwrap();
        let providers = HashMap::from([
            (
                "root-model".to_string(),
                openai_provider_with_model(root_addr, "root-model"),
            ),
            (
                "child-model".to_string(),
                openai_provider_with_model(child_addr, "child-model"),
            ),
        ]);
        let tunnels = Arc::new(TunnelRegistry::new());
        let loops = Arc::new(AgentRegistry::new(
            Models::fixed(providers.clone(), None),
            HashMap::new(),
        ));
        for (id, model) in [("root-s8l", "root-model"), ("child-s8l", "child-model")] {
            loops.start(id, store.clone(), tunnels.clone(), model);
        }
        let state = AppState {
            registry: Arc::new(NodeRegistry::new(Duration::from_secs(30))),
            commands: Arc::new(CommandQueue::new(Duration::from_secs(30))),
            tunnels,
            directory: Directory::new(store.database.pool.clone()),
            master_key: test_master_key(),
            github: dead_github(),
            loops,
            personas: HashMap::new(),
            default_persona: None,
            oauth_redirect_uri: None,
            cors_origins: Vec::new(),
            parked_after_days: 3,
            identity_providers: IdentityProviders::default(),
            sign_in: SignIn::default(),
            mcp: idle_mcp(),
            mcp_oauth: McpOAuthContext::new(client(), None),
        };
        let team_store = store.clone();
        let state = TestState::new(state, store).await;
        (
            state,
            team_store,
            root.id,
            child.id,
            root_requests,
            child_requests,
        )
    }

    #[tokio::test]
    async fn the_interrupt_ladder_stops_the_root_first_and_then_the_rest_of_the_tree() {
        // Root scripts: the interrupted first turn, then a message_child turn
        // (the re-decision after the user resumes it), its own wrap-up, and
        // the reaction to the child's report. Child scripts: the interrupted
        // first turn and the resumed answer.
        let root_scripts: Arc<Mutex<VecDeque<Vec<Value>>>> =
            Arc::new(Mutex::new(VecDeque::from(vec![
                vec![text_chunk("working on it")],
                vec![tool_call_fragment(
                    "call-1",
                    "message_child",
                    r#"{"id":"child-s8l","text":"resume and finish the review"}"#,
                )],
                vec![text_chunk("resumed the child")],
                vec![text_chunk("report noted")],
            ])));
        let child_scripts: Arc<Mutex<VecDeque<Vec<Value>>>> =
            Arc::new(Mutex::new(VecDeque::from(vec![
                vec![text_chunk("reviewing")],
                vec![text_chunk("the review is finished")],
            ])));
        let (state, store, root_id, child_id, root_requests, child_requests) =
            state_with_ladder_tree(root_scripts, child_scripts, Duration::from_secs(6)).await;
        // Wake both sessions: the root answers its user message and the child
        // starts on its assignment, and each stays in flight on the held
        // first request until the interrupts land.
        state.loops.wake(&state.team, &root_id);
        state.loops.wake(&state.team, &child_id);
        let addr = serve(state.clone()).await;
        let client = client();

        // Both loops are mid-turn: each provider holds its first request.
        let store_for_wait = store.clone();
        let root_requests_for_wait = root_requests.clone();
        let child_requests_for_wait = child_requests.clone();
        wait_for("both sessions to be running a turn", move || {
            let store = store_for_wait.clone();
            let root_requests = root_requests_for_wait.clone();
            let child_requests = child_requests_for_wait.clone();
            async move {
                let root = store.get_session("root-s8l").await.unwrap().unwrap();
                let child = store.get_session("child-s8l").await.unwrap().unwrap();
                root.state == SessionState::Running
                    && child.state == SessionState::Running
                    && root_requests.load(Ordering::Relaxed) == 1
                    && child_requests.load(Ordering::Relaxed) == 1
            }
        })
        .await;

        // First press: the root's own session stops, the child keeps running.
        let response = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/{root_id}/interrupt"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        wait_for("the root to be interrupted by the first press", {
            let store_for_wait = store.clone();
            move || {
                let store = store_for_wait.clone();
                async move {
                    let root = store.get_session("root-s8l").await.unwrap().unwrap();
                    root.state == SessionState::Interrupted
                }
            }
        })
        .await;
        let root = store.get_session(&root_id).await.unwrap().unwrap();
        assert_eq!(
            root.interrupt_cause,
            Some(InterruptCause::User),
            "an interrupt press is recorded as a user stop"
        );
        let child = store.get_session(&child_id).await.unwrap().unwrap();
        assert_eq!(
            child.state,
            SessionState::Running,
            "the first press leaves the children working"
        );

        // Second press: the root has nothing in flight, so every other
        // session in the tree stops.
        let response = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/{root_id}/interrupt"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        wait_for("the child to be interrupted by the second press", {
            let store_for_wait = store.clone();
            move || {
                let store = store_for_wait.clone();
                async move {
                    let child = store.get_session("child-s8l").await.unwrap().unwrap();
                    child.state == SessionState::Interrupted
                        && child.interrupt_cause == Some(InterruptCause::User)
                }
            }
        })
        .await;

        // The stopped sessions stay stopped: the child's killed turn never
        // completes and nothing starts another one.
        tokio::time::sleep(Duration::from_millis(400)).await;
        let child = store.get_session(&child_id).await.unwrap().unwrap();
        assert_eq!(
            child.state,
            SessionState::Interrupted,
            "an interrupted child does not auto-resume"
        );
        assert_eq!(
            child_requests.load(Ordering::Relaxed),
            1,
            "the child's killed turn ran no second request"
        );
        let root = store.get_session(&root_id).await.unwrap().unwrap();
        assert_eq!(root.state, SessionState::Interrupted);
        assert_eq!(root_requests.load(Ordering::Relaxed), 1);

        // The user resumes the root; the root's model re-decides the
        // interrupted child with message_child, which resumes it from its
        // archived thread.
        let response = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/{root_id}/messages"
            ))
            .json(&json!({ "content": "make sure the review still lands" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        wait_for("the resumed child to finish and the root to settle", {
            let store_for_wait = store.clone();
            let root_requests_for_wait = root_requests.clone();
            let child_requests_for_wait = child_requests.clone();
            move || {
                let store = store_for_wait.clone();
                let root_requests = root_requests_for_wait.clone();
                let child_requests = child_requests_for_wait.clone();
                async move {
                    let root = store.get_session("root-s8l").await.unwrap().unwrap();
                    let child = store.get_session("child-s8l").await.unwrap().unwrap();
                    root.state == SessionState::WaitingForInput
                        && root_requests.load(Ordering::Relaxed) == 4
                        && child.state == SessionState::Stopped
                        && child_requests.load(Ordering::Relaxed) == 2
                }
            }
        })
        .await;

        // The child ran exactly the resumed turn; its thread is the
        // assignment, the parent's message, and the answer.
        assert_eq!(store.model_calls(&child_id).await.unwrap().len(), 1);
        let child_messages = store.messages(&child_id, false).await.unwrap();
        let texts: Vec<&str> = child_messages
            .iter()
            .filter_map(|(_, message)| match &message.block {
                Block::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            texts,
            [
                "review the change",
                "resume and finish the review",
                "the review is finished"
            ],
            "message_child resumes an interrupted child from its archived thread"
        );
        let parent_messages = store.messages(&root_id, false).await.unwrap();
        assert!(
            parent_messages.iter().any(|(_, message)| matches!(
                &message.block,
                Block::ChildEvent { child_id: id, kind: ChildEventKind::Report, .. } if id == &child_id
            )),
            "the resumed child's completion report reaches the root"
        );
    }

    /// The tree sweep marks every non-stopped descendant interrupted by the
    /// user and leaves archived ones untouched: a child that already reached
    /// `Stopped` keeps its state and records no cause. The owner itself is
    /// not in the sweep — the interrupt ladder stops it separately.
    #[tokio::test]
    async fn interrupt_tree_marks_non_stopped_descendants_and_leaves_archived_ones() {
        let state = test_state().await;
        let store = &state.store;
        let mut root = session("root-s8t");
        root.state = SessionState::WaitingForInput;
        let mut running = child_session("child-s8t-a", "root-s8t");
        running.state = SessionState::Running;
        let mut stopped = child_session("child-s8t-b", "root-s8t");
        stopped.state = SessionState::Stopped;
        let mut leaf = child_session("leaf-s8t", "root-s8t");
        leaf.parent_id = Some("child-s8t-a".to_string());
        leaf.state = SessionState::Running;
        for session in [&root, &running, &stopped, &leaf] {
            store.create_session(session, TEST_USER).await.unwrap();
        }

        interrupt_tree(&state, store, "root-s8t").await.unwrap();

        for id in ["child-s8t-a", "leaf-s8t"] {
            let child = store.get_session(id).await.unwrap().unwrap();
            assert_eq!(child.state, SessionState::Interrupted);
            assert_eq!(child.interrupt_cause, Some(InterruptCause::User));
        }
        let stopped = store.get_session("child-s8t-b").await.unwrap().unwrap();
        assert_eq!(
            stopped.state,
            SessionState::Stopped,
            "an archived child is not re-marked interrupted"
        );
        assert_eq!(
            stopped.interrupt_cause, None,
            "an archived child records no interrupt cause"
        );
        let root = store.get_session("root-s8t").await.unwrap().unwrap();
        assert_eq!(root.state, SessionState::WaitingForInput);
    }

    /// What a stored thread holds as plain text, in order: the rows a test
    /// cares about, without the blocks around them.
    fn thread_texts(thread: &[(i64, bosun_common::session::Message)]) -> Vec<String> {
        thread
            .iter()
            .filter_map(|(_, message)| match &message.block {
                Block::Text { text } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    /// A control-plane state with one scripted provider that counts its
    /// requests, and the persona its sessions need. A session on this state's
    /// model is one the control plane can run, which is what makes it
    /// resumable after a restart and forkable.
    async fn state_with_provider(
        scripts: Arc<Mutex<VecDeque<Vec<Value>>>>,
    ) -> (TestState, Arc<AtomicUsize>, Arc<Mutex<Vec<Value>>>) {
        let (addr, requests, bodies) = delayed_scripted_provider(scripts, Duration::ZERO).await;
        let store = test_store().await;
        let node_timeout = Duration::from_secs(4);
        let nodes = Arc::new(NodeRegistry::new(node_timeout));
        let commands = Arc::new(CommandQueue::new(node_timeout));
        let tunnels = Arc::new(TunnelRegistry::new());
        let providers = HashMap::from([(
            "main-model".to_string(),
            openai_provider_with_model(addr, "main-model"),
        )]);
        let personas = HashMap::from([(
            "coder".to_string(),
            PersonaConfig {
                model: "main-model".into(),
                permission: Permission::ReadWrite,
                allowed_tools: "*".into(),
                description: "Makes changes".into(),
                system_prompt: None,
            },
        )]);
        let loops = Arc::new(AgentRegistry::new(
            Models::fixed(providers.clone(), None),
            personas.clone(),
        ));
        let state = AppState {
            registry: nodes.clone(),
            commands: commands.clone(),
            tunnels: tunnels.clone(),
            directory: Directory::new(store.database.pool.clone()),
            master_key: test_master_key(),
            github: dead_github(),
            loops,
            personas,
            default_persona: Some("coder".into()),
            oauth_redirect_uri: None,
            cors_origins: Vec::new(),
            parked_after_days: 3,
            identity_providers: IdentityProviders::default(),
            sign_in: SignIn::default(),
            mcp: idle_mcp(),
            mcp_oauth: McpOAuthContext::new(client(), None),
        };
        let state = TestState::new(state, store).await;
        (state, requests, bodies)
    }

    /// A session on the recovery state's model, in `state`\'s state.\n
    fn recoverable_session(id: &str, state: SessionState) -> Session {
        let mut session = session(id);
        session.model = "main-model".into();
        session.state = state;
        session
    }

    #[tokio::test]
    async fn recover_resumes_a_running_session_without_marking_it() {
        let scripts = Arc::new(Mutex::new(VecDeque::from(vec![vec![text_chunk(
            "carried on",
        )]])));
        let (state, requests, _) = state_with_provider(scripts).await;
        state
            .store
            .create_session(
                &recoverable_session("running", SessionState::Running),
                TEST_USER,
            )
            .await
            .unwrap();
        state
            .store
            .append_message(
                "running",
                Role::User,
                &Block::Text {
                    text: "carry on".into(),
                },
            )
            .await
            .unwrap();

        recover(&state).await;
        // The resume waits for the session's node to reconnect, which its own
        // test covers; the wake is sent here directly, so this test is about
        // what the resumed turn does.
        state.loops.resume(&state.team, "running");

        // The resume is the turn re-sent from the durable thread: the model is
        // asked once, and the session is never marked.
        wait_for("the resumed turn to end", {
            let store = state.store.clone();
            move || {
                let store = store.clone();
                async move {
                    store.get_session("running").await.unwrap().unwrap().state
                        == SessionState::WaitingForInput
                }
            }
        })
        .await;
        assert_eq!(
            requests.load(Ordering::Relaxed),
            1,
            "one wake per session per boot: the resumed session asks the model once"
        );
        let stored = state.store.get_session("running").await.unwrap().unwrap();
        assert_eq!(
            stored.interrupt_cause, None,
            "a deployment records no cause, because nothing was interrupted"
        );
    }

    #[tokio::test]
    async fn recover_marks_only_what_has_no_work_to_resume() {
        let state = test_state().await;
        // This state has no providers, so a running session has no loop to
        // resume: the crash rule is what is left for it.
        let mut unconfigured = session("unconfigured");
        unconfigured.state = SessionState::Running;
        state
            .store
            .create_session(&unconfigured, TEST_USER)
            .await
            .unwrap();
        state
            .store
            .create_session(
                &{
                    let mut creating = session("creating");
                    creating.state = SessionState::Creating;
                    creating
                },
                TEST_USER,
            )
            .await
            .unwrap();
        state
            .store
            .create_session(
                &{
                    let mut waiting = session("waiting");
                    waiting.state = SessionState::WaitingForInput;
                    waiting
                },
                TEST_USER,
            )
            .await
            .unwrap();
        state
            .store
            .create_session(
                &{
                    let mut stopped = session("stopped");
                    stopped.state = SessionState::Stopped;
                    stopped
                },
                TEST_USER,
            )
            .await
            .unwrap();
        state
            .store
            .create_session(
                &{
                    let mut interrupted = session("interrupted");
                    interrupted.state = SessionState::Interrupted;
                    interrupted.interrupt_cause = Some(InterruptCause::User);
                    interrupted
                },
                TEST_USER,
            )
            .await
            .unwrap();

        recover(&state).await;

        let creating = state.store.get_session("creating").await.unwrap().unwrap();
        assert_eq!(
            creating.state,
            SessionState::Interrupted,
            "a creating session ran nothing, so it keeps today\'s crash rule"
        );
        assert_eq!(creating.interrupt_cause, Some(InterruptCause::Crash));
        let waiting = state.store.get_session("waiting").await.unwrap().unwrap();
        assert_eq!(
            waiting.state,
            SessionState::WaitingForInput,
            "a waiting session is untouched by a deployment"
        );
        assert_eq!(waiting.interrupt_cause, None);
        let unconfigured = state
            .store
            .get_session("unconfigured")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            unconfigured.state,
            SessionState::Interrupted,
            "a running session whose model is no longer configured has nothing to run"
        );
        assert_eq!(unconfigured.interrupt_cause, Some(InterruptCause::Crash));
        let stopped = state.store.get_session("stopped").await.unwrap().unwrap();
        assert_eq!(
            stopped.state,
            SessionState::Stopped,
            "a stopped session is left stopped"
        );
        let interrupted = state
            .store
            .get_session("interrupted")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            interrupted.state,
            SessionState::Interrupted,
            "a session the user interrupted keeps its state and its cause"
        );
        assert_eq!(
            interrupted.interrupt_cause,
            Some(InterruptCause::User),
            "and a deployment does not overwrite the cause the user gave it"
        );
    }

    /// A fork copies what it can and refuses the rest, saying why: nothing is
    /// started for a session it cannot copy.
    #[tokio::test]
    async fn fork_refuses_a_session_it_cannot_copy() {
        let state = test_state().await;
        state.registry.upsert(
            &state.team,
            "n1",
            "0.5.5",
            UpdateStatus::default(),
            SystemTime::now(),
        );
        // A dev session: it waits for input, and records no repository.
        let mut dev = session("dev-1");
        dev.state = SessionState::WaitingForInput;
        dev.repo_url = None;
        state.store.create_session(&dev, TEST_USER).await.unwrap();
        // A session with a repository that is not waiting for input.
        let mut running = session("running-1");
        running.state = SessionState::Running;
        running.repo_url = Some("https://example.com/repo".into());
        state
            .store
            .create_session(&running, TEST_USER)
            .await
            .unwrap();
        // A child, which waits for input and has a repository.
        state
            .store
            .create_session(&session("root-1"), TEST_USER)
            .await
            .unwrap();
        let mut child = child_session("child-1", "root-1");
        child.state = SessionState::WaitingForInput;
        child.repo_url = Some("https://example.com/repo".into());
        state.store.create_session(&child, TEST_USER).await.unwrap();

        let addr = serve(state.clone()).await;
        let client = client();
        let fork = |id: &str| {
            client
                .post(format!(
                    "http://{addr}/api/v1/teams/team-a/sessions/{id}/fork"
                ))
                .send()
        };

        // The statuses are the check. The wording is presentation, and the
        // variants' statuses have their own test below.
        let response = fork("ghost").await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        let response = fork("dev-1").await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let response = fork("running-1").await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::CONFLICT,
            "a session that is not waiting for input is a conflict, not a bad request"
        );

        let response = fork("child-1").await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // A session whose model has no provider is a configuration gap.
        let mut unconfigured = session("unconfigured-1");
        unconfigured.state = SessionState::WaitingForInput;
        unconfigured.repo_url = Some("https://example.com/repo".into());
        state
            .store
            .create_session(&unconfigured, TEST_USER)
            .await
            .unwrap();
        let response = fork("unconfigured-1").await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        assert!(
            !state.commands.pending(&state.team, "n1"),
            "no node saw a command"
        );
        assert_eq!(
            state.store.list_sessions().await.unwrap().len(),
            5,
            "and no fork was created"
        );
    }

    /// A fake node that takes the original out of `waiting_for_input` while it
    /// answers the fork's clone, so the copy's re-check refuses a source that
    /// moved on — the race the stop below exists for.
    fn node_that_moves_the_source_on(
        state: &AppState,
        addr: SocketAddr,
        node_name: &'static str,
        store: TeamStore,
        original: &'static str,
        seen: Arc<Mutex<Vec<NodeCommand>>>,
    ) -> tokio::task::JoinHandle<()> {
        let pool = state.directory.pool().clone();
        tokio::spawn(async move {
            let client = node_client(&enrol_test_node(&pool, TEST_TEAM, node_name).await);
            let mut result: Option<CommandResult> = None;
            loop {
                let poll = json!({
                    "node_name": node_name,
                    "status": "up",
                    "version": bosun_common::version::VERSION,
                    "result": result,
                });
                let response: Value = match client
                    .post(format!("http://{addr}/node/v1/poll"))
                    .json(&poll)
                    .send()
                    .await
                {
                    Ok(response) => response.json().await.unwrap(),
                    Err(_) => break,
                };
                let Some(command) = response["command"].clone().as_object().cloned() else {
                    result = None;
                    continue;
                };
                let command: NodeCommand = serde_json::from_value(Value::Object(command)).unwrap();
                seen.lock().unwrap().push(command.clone());
                match command {
                    NodeCommand::Clone {
                        ref repo_url,
                        ref git_ref,
                        ref session_id,
                        ..
                    } => {
                        // The original takes a turn in the window the clone
                        // leaves open.
                        store
                            .set_state(original, SessionState::Running)
                            .await
                            .unwrap();
                        let id = command.id();
                        result = Some(CommandResult::Session {
                            id,
                            session: SessionInfo {
                                id: session_id.clone(),
                                repo_url: Some(repo_url.clone()),
                                git_ref: git_ref.clone(),
                                dir: Some(std::path::PathBuf::from("/work").join(session_id)),
                                status: "running".into(),
                            },
                        });
                    }
                    NodeCommand::Stop { .. } => {
                        result = Some(CommandResult::Stop { id: command.id() });
                    }
                    _ => break,
                }
            }
        })
    }

    /// A fork whose source moved on while its clone ran is refused, and the
    /// clone it no longer needs is stopped: leaving it keeps a working copy, a
    /// persisted session and a boot restore for a fork that does not exist.
    #[tokio::test]
    async fn fork_stops_the_clone_a_refused_fork_no_longer_needs() {
        let (state, _, _) = state_with_provider(Arc::new(Mutex::new(VecDeque::new()))).await;
        state.registry.upsert(
            &state.team,
            "n1",
            "0.5.5",
            UpdateStatus::default(),
            SystemTime::now(),
        );
        let addr = serve(state.clone()).await;
        let seen: Arc<Mutex<Vec<NodeCommand>>> = Arc::new(Mutex::new(Vec::new()));
        let node = node_that_moves_the_source_on(
            &state,
            addr,
            "n1",
            state.store.clone(),
            "original-1",
            seen.clone(),
        );

        let mut original = session("original-1");
        original.model = "main-model".into();
        original.state = SessionState::WaitingForInput;
        original.repo_url = Some("https://example.com/repo".into());
        state
            .store
            .create_session(&original, TEST_USER)
            .await
            .unwrap();

        let response = client()
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/original-1/fork"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::CONFLICT,
            "the source moved on while the clone ran"
        );

        wait_for("the stop the refused fork enqueued", {
            let seen = seen.clone();
            move || {
                let seen = seen.clone();
                async move {
                    seen.lock()
                        .unwrap()
                        .iter()
                        .any(|command| matches!(command, NodeCommand::Stop { .. }))
                }
            }
        })
        .await;
        let commands = seen.lock().unwrap().clone();
        let cloned = commands
            .iter()
            .find_map(|command| match command {
                NodeCommand::Clone { session_id, .. } => Some(session_id.clone()),
                _ => None,
            })
            .expect("the node cloned for the fork");
        let stopped = commands
            .iter()
            .find_map(|command| match command {
                NodeCommand::Stop { session_id, .. } => Some(session_id.clone()),
                _ => None,
            })
            .expect("and it was told to stop it");
        assert_eq!(
            stopped, cloned,
            "the stop names the clone the fork no longer needs"
        );
        assert!(
            state.store.get_session(&cloned).await.unwrap().is_none(),
            "and no fork row was written"
        );
        node.abort();
    }

    /// The fork refusals are variants, and each one is a status: the mapping is
    /// checked here, rather than in the wording of a response body.
    #[test]
    fn fork_refusals_map_to_their_statuses() {
        for (error, expected) in [
            (
                ApiError::SessionNotFound { id: "x".into() },
                StatusCode::NOT_FOUND,
            ),
            (
                ApiError::ChildNotForkable { id: "x".into() },
                StatusCode::BAD_REQUEST,
            ),
            (
                ApiError::NoRepositoryToFork { id: "x".into() },
                StatusCode::BAD_REQUEST,
            ),
            (
                ApiError::ForkModelNotConfigured {
                    id: "x".into(),
                    model: "m".into(),
                },
                StatusCode::BAD_REQUEST,
            ),
            (
                ApiError::NotForkable {
                    id: "x".into(),
                    state: "running".into(),
                },
                StatusCode::CONFLICT,
            ),
            (
                ApiError::NodeNotUp { node: "n".into() },
                StatusCode::BAD_REQUEST,
            ),
        ] {
            let described = error.to_string();
            assert_eq!(error.into_response().status(), expected, "{described}");
        }
    }

    /// A fork starts on the original's node, so a node that is not up refuses it
    /// before anything is cloned.
    #[tokio::test]
    async fn fork_refuses_a_session_whose_node_is_not_up() {
        let (state, _, _) = state_with_provider(Arc::new(Mutex::new(VecDeque::new()))).await;
        let mut original = session("original-1");
        original.model = "main-model".into();
        original.state = SessionState::WaitingForInput;
        original.repo_url = Some("https://example.com/repo".into());
        state
            .store
            .create_session(&original, TEST_USER)
            .await
            .unwrap();

        let addr = serve(state.clone()).await;
        let response = client()
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/original-1/fork"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(
            !state.commands.pending(&state.team, "n1"),
            "no node saw a command"
        );
        assert_eq!(
            state.store.list_sessions().await.unwrap().len(),
            1,
            "and no fork was created"
        );
    }

    /// The fork: its own working copy, the original's settings, the original's
    /// thread as its own, and a first request that carries that thread.
    #[tokio::test]
    async fn fork_copies_the_thread_and_opens_the_fork() {
        let scripts = Arc::new(Mutex::new(VecDeque::from(vec![vec![text_chunk(
            "the fork's first answer",
        )]])));
        let (state, requests, bodies) = state_with_provider(scripts).await;
        state.registry.upsert(
            &state.team,
            "n1",
            "0.5.5",
            UpdateStatus::default(),
            SystemTime::now(),
        );
        let addr = serve(state.clone()).await;
        let seen: Arc<Mutex<Vec<NodeCommand>>> = Arc::new(Mutex::new(Vec::new()));
        let node = fake_node(&state, addr, "n1", seen.clone());

        let mut original = session("original-1");
        original.model = "main-model".into();
        original.state = SessionState::WaitingForInput;
        original.repo_url = Some("https://example.com/repo".into());
        original.git_ref = Some("main".into());
        // Values the defaults would not produce, so the fork's asserts can fail.
        original.prompt = Some("the prompt the original started from".into());
        original.allowed_tools = "file_read,grep".into();
        original.mcp_servers = "srv-a".into();
        state
            .store
            .create_session(&original, TEST_USER)
            .await
            .unwrap();
        state
            .store
            .set_summary("original-1", "the original's summary")
            .await
            .unwrap();
        state
            .store
            .append_message(
                "original-1",
                Role::User,
                &Block::Text {
                    text: "the task".into(),
                },
            )
            .await
            .unwrap();
        state
            .store
            .append_message(
                "original-1",
                Role::Assistant,
                &Block::Text {
                    text: "the reply".into(),
                },
            )
            .await
            .unwrap();

        let client = client();
        let response = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/original-1/fork"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "{}",
            response.text().await.unwrap_or_default()
        );
        let fork: Session = response.json().await.unwrap();
        assert_eq!(fork.parent_id, None, "a fork is a root of its own");
        assert_eq!(fork.owner_id, fork.id, "and owns itself");
        assert_eq!(fork.model, original.model);
        assert_eq!(fork.persona, original.persona);
        assert_eq!(fork.mcp_servers, original.mcp_servers);
        assert_eq!(fork.permission, original.permission);
        assert_eq!(fork.node, original.node);
        assert_eq!(fork.repo_url, original.repo_url);
        assert_eq!(fork.git_ref, original.git_ref);
        assert_eq!(
            fork.allowed_tools, "file_read,grep",
            "the fork carries the original's allow-list, not the default"
        );
        assert_eq!(fork.mcp_servers, "srv-a", "and its MCP selection");
        assert_eq!(
            fork.prompt, None,
            "a fork carries no prompt of its own, though the original has one"
        );
        assert_eq!(
            fork.summary, None,
            "and no summary of its own, though the original has one"
        );
        assert_ne!(fork.dir, original.dir, "the fork gets its own working copy");
        assert_eq!(
            fork.state,
            SessionState::WaitingForInput,
            "a fork carries no prompt, so it waits for the user"
        );

        let cloned = seen
            .lock()
            .unwrap()
            .iter()
            .find_map(|command| match command {
                NodeCommand::Clone {
                    session_id,
                    repo_url,
                    git_ref,
                    ..
                } if session_id == &fork.id => Some((repo_url.clone(), git_ref.clone())),
                _ => None,
            })
            .expect("the node was asked to clone the original's repository");
        assert_eq!(cloned.0, "https://example.com/repo");
        assert_eq!(cloned.1, Some("main".into()));
        node.abort();

        let fork_thread = state.store.messages(&fork.id, true).await.unwrap();
        assert_eq!(
            thread_texts(&fork_thread),
            ["the task", "the reply"],
            "the fork's thread is the original's"
        );
        let original_thread = state.store.messages("original-1", true).await.unwrap();
        assert_eq!(
            thread_texts(&original_thread),
            ["the task", "the reply"],
            "and the original is untouched"
        );
        assert_eq!(
            state.store.list_sessions().await.unwrap().len(),
            2,
            "the fork is a session of its own"
        );

        // The fork's first turn carries the copied thread: the user takes it
        // somewhere, and its model reads what the original's had read.
        let response = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/{}/messages",
                fork.id
            ))
            .json(&json!({ "content": "take it further" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        wait_for("the fork's turn to run", {
            let requests = requests.clone();
            move || {
                let requests = requests.clone();
                async move { requests.load(Ordering::Relaxed) == 1 }
            }
        })
        .await;

        let request = bodies.lock().unwrap().first().cloned().unwrap_or_default();
        let carried = request["messages"]
            .as_array()
            .map(|messages| {
                messages
                    .iter()
                    .filter_map(|message| message["content"].as_str().map(str::to_string))
                    .collect::<Vec<String>>()
            })
            .unwrap_or_default();
        assert!(
            carried.iter().any(|text| text == "the task")
                && carried.iter().any(|text| text == "the reply")
                && carried.iter().any(|text| text == "take it further"),
            "the fork's first request carries the copied thread and the new message: {carried:?}"
        );
    }

    /// The pane's clear: the session's context is cut at the marker, no row
    /// follows it, and the session waits for the reader's next message.
    #[tokio::test]
    async fn clear_cuts_the_context_and_leaves_the_session_waiting() {
        let state = test_state().await;
        let mut waiting = session("root-1");
        waiting.state = SessionState::WaitingForInput;
        state
            .store
            .create_session(&waiting, TEST_USER)
            .await
            .unwrap();
        state
            .store
            .append_message(
                "root-1",
                Role::User,
                &Block::Text {
                    text: "the task".into(),
                },
            )
            .await
            .unwrap();

        let addr = serve(state.clone()).await;
        let response = client()
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/root-1/clear"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        assert!(
            state
                .store
                .messages("root-1", false)
                .await
                .unwrap()
                .is_empty(),
            "the whole thread is archived and no row follows the marker"
        );
        let all = state.store.messages("root-1", true).await.unwrap();
        assert_eq!(
            all.len(),
            2,
            "the task's row and the marker are the whole thread"
        );
        assert!(
            matches!(&all[1].1.block, Block::ContextCleared { reason, instructions }
                if reason == READER_CLEAR_REASON && instructions.is_empty()),
            "the marker carries the reader's reason and no instructions"
        );
        assert_eq!(
            state
                .store
                .get_session("root-1")
                .await
                .unwrap()
                .unwrap()
                .state,
            SessionState::WaitingForInput,
            "the clear wakes nothing and changes no state"
        );
    }

    /// A clear refuses a session whose state or open question would make the
    /// cut wrong, and writes nothing: the thread stays as it was, with no
    /// marker.
    #[tokio::test]
    async fn clear_refuses_a_running_creating_or_asked_session_without_writing() {
        let state = test_state().await;
        for (id, session_state) in [
            ("running-1", SessionState::Running),
            ("creating-1", SessionState::Creating),
            ("asked-1", SessionState::WaitingForInput),
        ] {
            let mut row = session(id);
            row.state = session_state;
            state.store.create_session(&row, TEST_USER).await.unwrap();
            state
                .store
                .append_message(
                    id,
                    Role::User,
                    &Block::Text {
                        text: "the task".into(),
                    },
                )
                .await
                .unwrap();
        }
        state
            .store
            .set_pending_ask("asked-1", "child-1", "child-1", "may I push?", 1)
            .await
            .unwrap();

        let addr = serve(state.clone()).await;
        let client = client();
        let clear = |id: &str| {
            client
                .post(format!(
                    "http://{addr}/api/v1/teams/team-a/sessions/{id}/clear"
                ))
                .send()
        };

        // The statuses are the check. The wording is presentation.
        assert_eq!(
            clear("ghost").await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
        for id in ["running-1", "creating-1", "asked-1"] {
            assert_eq!(
                clear(id).await.unwrap().status(),
                StatusCode::CONFLICT,
                "{id} refuses the clear"
            );
            assert_eq!(
                state.store.messages(id, true).await.unwrap().len(),
                1,
                "{id} keeps its thread and gains no marker"
            );
        }
    }

    /// The states a clear accepts: a stopped or an interrupted session has a
    /// thread to cut and no turn that could be reading it, so it clears like one
    /// waiting for input.
    #[tokio::test]
    async fn clear_cuts_the_context_of_a_stopped_or_interrupted_session() {
        let state = test_state().await;
        for (id, session_state) in [
            ("stopped-1", SessionState::Stopped),
            ("interrupted-1", SessionState::Interrupted),
        ] {
            let mut row = session(id);
            row.state = session_state;
            state.store.create_session(&row, TEST_USER).await.unwrap();
            state
                .store
                .append_message(
                    id,
                    Role::User,
                    &Block::Text {
                        text: "the task".into(),
                    },
                )
                .await
                .unwrap();
        }

        let addr = serve(state.clone()).await;
        let client = client();
        for id in ["stopped-1", "interrupted-1"] {
            let response = client
                .post(format!(
                    "http://{addr}/api/v1/teams/team-a/sessions/{id}/clear"
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NO_CONTENT, "{id} clears");

            assert!(
                state.store.messages(id, false).await.unwrap().is_empty(),
                "{id}: every earlier row is archived and no row follows the marker"
            );
            let all = state.store.messages(id, true).await.unwrap();
            assert_eq!(all.len(), 2, "{id}: the task's row and the marker");
            assert!(
                matches!(&all[1].1.block, Block::ContextCleared { reason, instructions }
                    if reason == READER_CLEAR_REASON && instructions.is_empty()),
                "{id}: the marker carries the reader's reason and no instructions"
            );
        }
    }

    /// The resume waits for the session's node: the nodes dial back in after a
    /// restart, and the listener that accepts them binds after recovery, so a
    /// wake sent at boot would re-issue the call against a plane that cannot
    /// reach the node and record that failure as the call's result.
    #[tokio::test]
    async fn recover_holds_a_resume_until_the_node_reconnects() {
        let scripts = Arc::new(Mutex::new(VecDeque::from(vec![vec![text_chunk(
            "the call is answered",
        )]])));
        let (state, requests, _) = state_with_provider(scripts).await;
        state
            .store
            .create_session(
                &recoverable_session("running", SessionState::Running),
                TEST_USER,
            )
            .await
            .unwrap();
        state
            .store
            .append_message(
                "running",
                Role::User,
                &Block::Text {
                    text: "start".into(),
                },
            )
            .await
            .unwrap();
        state
            .store
            .append_message(
                "running",
                Role::Assistant,
                &Block::ToolCall {
                    id: "call-1".into(),
                    name: "shell".into(),
                    args: json!({ "command": "make" }),
                    continues_completion: false,
                },
            )
            .await
            .unwrap();

        recover(&state).await;

        // The node has not dialled back yet, so nothing has run: the call has no
        // result, no turn has been attempted, and no node call went out. The
        // window is generous because the test has to outlast a turn that should
        // not happen: a resume that fired would spend over a second reaching the
        // node and failing, and the call would carry that failure.
        tokio::time::sleep(Duration::from_secs(2)).await;
        let answered = state
            .store
            .messages("running", true)
            .await
            .unwrap()
            .iter()
            .any(|(_, message)| matches!(&message.block, Block::ToolResult { id, .. } if id == "call-1"));
        assert!(
            !answered,
            "the resume is held until the session's node is reachable: the call it would re-issue is untouched"
        );
        assert_eq!(requests.load(Ordering::Relaxed), 0, "and no turn has run");

        // The node dials back, and the resume fires: the first thing it does is
        // reach the node.
        let (cp_side, node_side) = tokio::io::duplex(1 << 20);
        let (cp_tunnel, _) = bosun_common::tunnel::Tunnel::new(cp_side);
        // The receiver is the peer's: a connection the control plane opens
        // arrives on the node's side.
        let (node_tunnel, mut opens) = bosun_common::tunnel::Tunnel::new(node_side);
        state.tunnels.register(&state.team, "n1", cp_tunnel);

        let opened = tokio::time::timeout(Duration::from_secs(10), opens.recv())
            .await
            .expect("the resume must fire once the node is back");
        assert!(
            opened.is_some(),
            "the resumed turn opens a connection on the node's tunnel"
        );
        let _ = node_tunnel;
    }

    #[tokio::test]
    async fn recover_resumes_a_running_root_whose_thread_ends_on_a_call() {
        let scripts = Arc::new(Mutex::new(VecDeque::from(vec![vec![text_chunk(
            "the call is answered",
        )]])));
        let (state, requests, _) = state_with_provider(scripts).await;
        state
            .store
            .create_session(
                &recoverable_session("running", SessionState::Running),
                TEST_USER,
            )
            .await
            .unwrap();
        // The plane wrote the call before dispatching it and stopped before the
        // result: the thread names the work the restart cut off.
        state
            .store
            .append_message(
                "running",
                Role::User,
                &Block::Text {
                    text: "start".into(),
                },
            )
            .await
            .unwrap();
        state
            .store
            .append_message(
                "running",
                Role::Assistant,
                &Block::ToolCall {
                    id: "call-1".into(),
                    name: "shell".into(),
                    args: json!({ "command": "make" }),
                    continues_completion: false,
                },
            )
            .await
            .unwrap();

        recover(&state).await;
        // The wait for the node is its own test; the wake is sent here directly.
        state.loops.resume(&state.team, "running");

        wait_for("the resumed turn to end", {
            let store = state.store.clone();
            move || {
                let store = store.clone();
                async move {
                    store.get_session("running").await.unwrap().unwrap().state
                        == SessionState::WaitingForInput
                }
            }
        })
        .await;

        // The re-issue ran: the thread answers the call it was left holding.
        // What that call answers with is the tool path's business, which the
        // loop's own tests cover; here the wiring is what is checked.
        let stored = state
            .store
            .messages("running", true)
            .await
            .unwrap()
            .iter()
            .filter(|(_, message)| matches!(&message.block, Block::ToolResult { id, .. } if id == "call-1"))
            .count();
        assert_eq!(stored, 1, "the unanswered call now has a result");
        assert_eq!(
            requests.load(Ordering::Relaxed),
            1,
            "and the model is asked once, after the re-issue"
        );
        assert_eq!(
            state
                .store
                .get_session("running")
                .await
                .unwrap()
                .unwrap()
                .interrupt_cause,
            None,
            "nothing was marked"
        );
    }

    #[tokio::test]
    async fn recover_parks_a_running_child_and_its_parent_decides() {
        // The parent's own turn, and then the child's resumption: the parent
        // decides over the restart by messaging the child back.
        let scripts = Arc::new(Mutex::new(VecDeque::from(vec![
            vec![tool_call_fragment(
                "call-1",
                "message_child",
                r#"{"id":"child-1","text":"carry on"}"#,
            )],
            vec![text_chunk("carrying on")],
        ])));
        let (state, requests, _) = state_with_provider(scripts).await;
        state
            .store
            .create_session(
                &recoverable_session("parent-1", SessionState::WaitingForInput),
                TEST_USER,
            )
            .await
            .unwrap();
        let mut child = recoverable_session("child-1", SessionState::Running);
        child.parent_id = Some("parent-1".into());
        child.owner_id = "parent-1".into();
        state.store.create_session(&child, TEST_USER).await.unwrap();

        recover(&state).await;

        let stored = state.store.get_session("child-1").await.unwrap().unwrap();
        assert_eq!(
            stored.state,
            SessionState::WaitingForInput,
            "a running child does not continue on its own: it waits for its parent"
        );
        assert_eq!(stored.interrupt_cause, None, "and nothing is marked");
        let report = state
            .store
            .messages("parent-1", true)
            .await
            .unwrap()
            .into_iter()
            .find_map(|(_, message)| match &message.block {
                Block::ChildEvent {
                    child_id,
                    kind,
                    text,
                    ..
                } if child_id == "child-1" => Some((*kind, text.clone())),
                _ => None,
            })
            .expect("the child reports the restart to its parent");
        assert_eq!(
            report.0,
            ChildEventKind::Report,
            "the restart reads as a report, not a failure: nothing failed"
        );
        assert_eq!(report.1, RESTART_REPORT_TEXT);

        // The parent decides: its turn messages the child back, which resumes it.
        wait_for("the parent's decision to resume the child", {
            let store = state.store.clone();
            move || {
                let store = store.clone();
                async move {
                    store
                        .messages("child-1", true)
                        .await
                        .unwrap()
                        .iter()
                        .any(|(_, message)| matches!(&message.block, Block::Text { text } if text == "carry on"))
                }
            }
        })
        .await;
        wait_for("the child's resumed turn", {
            let requests = requests.clone();
            move || {
                let requests = requests.clone();
                async move { requests.load(Ordering::Relaxed) == 2 }
            }
        })
        .await;
    }

    #[tokio::test]
    async fn recover_reports_crash_interrupted_children_and_the_parent_rededicides_each() {
        // Pre-boot rows. The root waits for input, so the deployment leaves it
        // alone and its children's events wake it. child-a and child-b were
        // still being created when the plane died, so they ran nothing and keep
        // the crash rule; child-c had already been stopped by the user and must
        // author nothing on recovery. A child that was *running* is a different
        // case, tested below: it reports the restart rather than failing.
        let root_scripts: Arc<Mutex<VecDeque<Vec<Value>>>> =
            Arc::new(Mutex::new(VecDeque::from(vec![
                // The root's re-decision wake surfaces both failure events,
                // so one wake resumes child-a and passes on child-b; a second
                // crash wake has nothing newer than a completed turn handled
                // and is dropped. The wake after child-a's report reacts to
                // it.
                vec![tool_call_fragment(
                    "call-1",
                    "message_child",
                    r#"{"id":"child-s8c-a","text":"resume the review"}"#,
                )],
                vec![text_chunk("child a resumed")],
                vec![text_chunk("child a's report noted")],
            ])));
        let a_scripts: Arc<Mutex<VecDeque<Vec<Value>>>> = Arc::new(Mutex::new(VecDeque::from(
            vec![vec![text_chunk("the review is done")]],
        )));
        let store = test_store().await;

        let mut root = session("root-s8c");
        root.model = "root-model".into();
        root.persona = None;
        root.state = SessionState::WaitingForInput;
        let mut a = child_session("child-s8c-a", "root-s8c");
        a.model = "a-model".into();
        a.persona = None;
        a.state = SessionState::Creating;
        let mut b = child_session("child-s8c-b", "root-s8c");
        b.model = "b-model".into();
        b.persona = None;
        b.state = SessionState::Creating;
        let mut c = child_session("child-s8c-c", "root-s8c");
        c.model = "c-model".into();
        c.persona = None;
        c.state = SessionState::Interrupted;
        c.interrupt_cause = Some(InterruptCause::User);
        store.create_session(&root, TEST_USER).await.unwrap();
        store.create_session(&a, TEST_USER).await.unwrap();
        store.create_session(&b, TEST_USER).await.unwrap();
        store.create_session(&c, TEST_USER).await.unwrap();
        store
            .append_message(
                &a.id,
                Role::User,
                &Block::Text {
                    text: "review the change".into(),
                },
            )
            .await
            .unwrap();

        let root_addr = scripted_provider(root_scripts).await;
        let a_addr = scripted_provider(a_scripts).await;
        let b_addr = scripted_provider(Arc::new(Mutex::new(VecDeque::new()))).await;
        let c_addr = scripted_provider(Arc::new(Mutex::new(VecDeque::new()))).await;
        let providers = HashMap::from([
            (
                "root-model".to_string(),
                openai_provider_with_model(root_addr, "root-model"),
            ),
            (
                "a-model".to_string(),
                openai_provider_with_model(a_addr, "a-model"),
            ),
            (
                "b-model".to_string(),
                openai_provider_with_model(b_addr, "b-model"),
            ),
            (
                "c-model".to_string(),
                openai_provider_with_model(c_addr, "c-model"),
            ),
        ]);
        let state = state_with_catalog_on(store, providers, HashMap::new(), None).await;
        let store = state.store.clone();

        recover(&state).await;

        // child-a is resumed by the root's re-decision and runs to
        // completion; child-b is abandoned and stays parked; child-c's user
        // stop is untouched and authored nothing.
        wait_for("the root to re-decide each crash child", {
            let store = store.clone();
            move || {
                let store = store.clone();
                async move {
                    let root = store.get_session("root-s8c").await.unwrap().unwrap();
                    let a = store.get_session("child-s8c-a").await.unwrap().unwrap();
                    let b = store.get_session("child-s8c-b").await.unwrap().unwrap();
                    root.state == SessionState::WaitingForInput
                        && store.model_calls("root-s8c").await.unwrap().len() == 3
                        && a.state == SessionState::Stopped
                        && b.state == SessionState::Interrupted
                }
            }
        })
        .await;

        let a = store.get_session("child-s8c-a").await.unwrap().unwrap();
        assert_eq!(
            a.state,
            SessionState::Stopped,
            "the crash-interrupted child the parent resumed reports and stops"
        );
        assert_eq!(store.model_calls("child-s8c-a").await.unwrap().len(), 1);
        let b = store.get_session("child-s8c-b").await.unwrap().unwrap();
        assert_eq!(b.state, SessionState::Interrupted);
        assert_eq!(
            b.interrupt_cause,
            Some(InterruptCause::Crash),
            "an abandoned crash child stays interrupted"
        );
        assert!(
            store.model_calls("child-s8c-b").await.unwrap().is_empty(),
            "an abandoned child runs no turn"
        );
        let c = store.get_session("child-s8c-c").await.unwrap().unwrap();
        assert_eq!(c.state, SessionState::Interrupted);
        assert_eq!(
            c.interrupt_cause,
            Some(InterruptCause::User),
            "a user stop survives the restart"
        );
        assert!(store.model_calls("child-s8c-c").await.unwrap().is_empty());

        // The root's thread carries one authored failure per crash child and
        // none from the user-stopped child, plus the resumed child's report.
        let parent_messages = store.messages("root-s8c", false).await.unwrap();
        let child_events: Vec<(&str, ChildEventKind)> = parent_messages
            .iter()
            .filter_map(|(_, message)| match &message.block {
                Block::ChildEvent { child_id, kind, .. } => Some((child_id.as_str(), *kind)),
                _ => None,
            })
            .collect();
        assert_eq!(
            child_events,
            [
                ("child-s8c-a", ChildEventKind::Failure),
                ("child-s8c-b", ChildEventKind::Failure),
                ("child-s8c-a", ChildEventKind::Report),
            ],
            "crash children report; the user-stopped child does not"
        );
        let failure_text = parent_messages
            .iter()
            .find_map(|(_, message)| match &message.block {
                Block::ChildEvent {
                    child_id,
                    kind: ChildEventKind::Failure,
                    text,
                    ..
                } if child_id == "child-s8c-a" => Some(text.as_str()),
                _ => None,
            })
            .expect("child a's failure event exists");
        assert_eq!(failure_text, CRASH_FAILURE_TEXT);
        let resumed_messages = store.messages("child-s8c-a", false).await.unwrap();
        let texts: Vec<&str> = resumed_messages
            .iter()
            .filter_map(|(_, message)| match &message.block {
                Block::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            texts,
            [
                "review the change",
                "resume the review",
                "the review is done"
            ],
            "the root's message resumed the child from its archived thread"
        );
    }

    #[tokio::test]
    async fn stop_cascades_the_owner_tree_and_a_child_subtree() {
        let state = test_state().await;
        let store = state.store.clone();
        store
            .create_session(&session("root-s8s"), TEST_USER)
            .await
            .unwrap();
        store
            .create_session(&child_session("child-s8s", "root-s8s"), TEST_USER)
            .await
            .unwrap();
        let mut grandchild = child_session("grand-s8s", "child-s8s");
        grandchild.owner_id = "root-s8s".into();
        store.create_session(&grandchild, TEST_USER).await.unwrap();
        store
            .create_session(&session("root2-s8s"), TEST_USER)
            .await
            .unwrap();
        store
            .create_session(&child_session("child2-s8s", "root2-s8s"), TEST_USER)
            .await
            .unwrap();
        // Give the tree loops, so the cascade's loop teardown is visible.
        let tunnels = state.tunnels.clone();
        for id in [
            "root-s8s",
            "child-s8s",
            "grand-s8s",
            "root2-s8s",
            "child2-s8s",
        ] {
            state
                .loops
                .start(id, store.clone(), tunnels.clone(), "test");
        }
        let addr = serve(state.clone()).await;
        let client = client();

        // Stopping the owner stops its whole tree: every subtree member gets
        // an executor stop on the node (the node is down, so the commands
        // wait for its next poll), its loop is dropped, and its rows are
        // removed.
        let response = client
            .delete(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/root-s8s"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        for id in ["root-s8s", "child-s8s", "grand-s8s"] {
            assert!(
                store.get_session(id).await.unwrap().is_none(),
                "{id} removed"
            );
            assert!(
                state.loops.subscribe(&state.team, id).is_none(),
                "{id} loop stopped"
            );
        }
        assert!(
            store.get_session("root2-s8s").await.unwrap().is_some(),
            "a sibling tree is untouched"
        );

        let mut stopped: Vec<String> = Vec::new();
        for _ in 0..3 {
            let command = state
                .commands
                .next(&state.team, "n1")
                .await
                .expect("a stop command per subtree member is queued");
            let NodeCommand::Stop { session_id, .. } = command else {
                panic!("the queued command must be a stop");
            };
            stopped.push(session_id);
        }
        assert_eq!(
            stopped,
            ["grand-s8s", "child-s8s", "root-s8s"],
            "teardown runs leaves-first"
        );

        // Stopping a child cascades only its subtree.
        let response = client
            .delete(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/child2-s8s"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(store.get_session("child2-s8s").await.unwrap().is_none());
        assert!(
            store.get_session("root2-s8s").await.unwrap().is_some(),
            "stopping a child leaves its owner in place"
        );
        let command = state
            .commands
            .next(&state.team, "n1")
            .await
            .expect("the child subtree's stop command is queued");
        let NodeCommand::Stop { session_id, .. } = command else {
            panic!("the queued command must be a stop");
        };
        assert_eq!(session_id, "child2-s8s");
    }
    // Skill-repo management routes, tested end to end against a local GitHub
    // stub: the AppState's GitHubClient points at the stub, and the stub's
    // route table is mutable so a test can move the upstream between calls.

    /// A GitHub client aimed at a dead port; route tests that never fetch use
    /// this, so a route that touches the network fails the test instead of
    /// hanging.
    fn dead_github() -> GitHubClient {
        GitHubClient::new("http://127.0.0.1:1", "http://127.0.0.1:1", None)
    }

    /// The MCP manager a test state gets: no server is connected, so a test
    /// that needs one starts it through the route it is checking.
    fn idle_mcp() -> Arc<McpManagers> {
        Arc::new(McpManagers::new(
            McpOAuthContext::new(client(), None),
            client(),
        ))
    }

    /// A control-plane state whose GitHub client points at a stub.
    pub(crate) async fn state_with_github(github: GitHubClient) -> TestState {
        let store = test_store().await;
        let state = AppState {
            registry: Arc::new(NodeRegistry::new(Duration::from_secs(30))),
            commands: Arc::new(CommandQueue::new(Duration::from_secs(30))),
            tunnels: Arc::new(TunnelRegistry::new()),
            directory: Directory::new(store.database.pool.clone()),
            master_key: test_master_key(),
            github,
            loops: Arc::new(AgentRegistry::new(
                Models::fixed(HashMap::new(), None),
                HashMap::new(),
            )),
            personas: HashMap::new(),
            default_persona: None,
            oauth_redirect_uri: None,
            cors_origins: Vec::new(),
            parked_after_days: 3,
            identity_providers: IdentityProviders::default(),
            sign_in: SignIn::default(),
            mcp: idle_mcp(),
            mcp_oauth: McpOAuthContext::new(client(), None),
        };
        TestState::new(state, store).await
    }

    /// One canned response the GitHub stub serves for a request path.
    #[derive(Clone)]

    struct StubResponse {
        status: u16,
        reason: &'static str,
        body: Bytes,
    }

    fn text_response(status: u16, reason: &'static str, body: &str) -> StubResponse {
        StubResponse {
            status,
            reason,
            body: Bytes::from(body.to_string()),
        }
    }

    fn ok(body: &str) -> StubResponse {
        text_response(200, "OK", body)
    }

    fn ok_owned(body: String) -> StubResponse {
        text_response(200, "OK", &body)
    }

    /// One request the GitHub stub served: the path (query stripped) and
    /// whether it carried a bearer authorization header.
    struct StubHit {
        path: String,
        bearer: bool,
    }

    /// A local GitHub stub that maps each request path (query stripped) to a
    /// canned response and answers 404 for everything else, served over raw
    /// TCP so the test sees exactly what the client sent. The route table is
    /// shared mutable state, so a test can move the upstream between calls.
    async fn github_stub(
        routes: Arc<Mutex<HashMap<String, StubResponse>>>,
        hits: Arc<Mutex<Vec<StubHit>>>,
    ) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let (routes, hits) = (routes.clone(), hits.clone());
                tokio::spawn(async move {
                    use tokio::io::AsyncReadExt;
                    use tokio::io::AsyncWriteExt;
                    let mut buf = [0u8; 4096];
                    let mut read = 0;
                    while let Ok(n) = stream.read(&mut buf[read..]).await {
                        if n == 0 {
                            break;
                        }
                        read += n;
                        if buf[..read].windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let head = String::from_utf8_lossy(&buf[..read]).into_owned();
                    let Some(request_line) = head.split('\n').next() else {
                        return;
                    };
                    let parts: Vec<&str> = request_line.split(' ').collect();
                    let target = if parts.len() >= 2 { parts[1] } else { "" };
                    let path = target
                        .split_once('?')
                        .map(|(path, _)| path)
                        .unwrap_or(target);
                    hits.lock().unwrap().push(StubHit {
                        path: path.to_string(),
                        bearer: header_value(&head, "authorization")
                            .unwrap_or_default()
                            .split_once(' ')
                            .map(|(scheme, _)| scheme)
                            .unwrap_or_default()
                            .eq_ignore_ascii_case("bearer"),
                    });
                    let response = routes
                        .lock()
                        .unwrap()
                        .get(path)
                        .cloned()
                        .unwrap_or_else(|| text_response(404, "Not Found", "not found"));
                    // Each response closes the connection, so reqwest opens a
                    // fresh one per request instead of racing a reused socket.
                    let header = format!(
                        "HTTP/1.1 {} {}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        response.status,
                        response.reason,
                        response.body.len()
                    );
                    let _ = stream.write_all(header.as_bytes()).await;
                    let _ = stream.write_all(response.body.as_ref()).await;
                });
            }
        });
        addr
    }

    fn header_value(head: &str, name: &str) -> Option<String> {
        head.split('\n').find_map(|line| {
            let (key, value) = line.split_once(':')?;
            if key.trim().eq_ignore_ascii_case(name) {
                Some(value.trim().to_string())
            } else {
                None
            }
        })
    }

    /// A GitHub client pointed at the stub's address.
    fn client_at(addr: SocketAddr, token: Option<String>) -> GitHubClient {
        let base = format!("http://{addr}");
        GitHubClient::new(base.as_str(), base.as_str(), token)
    }

    fn repo_json(default_branch: &str) -> String {
        serde_json::to_string(&json!({
            "default_branch": default_branch,
            "full_name": "owner/acme",
        }))
        .unwrap()
    }

    fn commit_json(sha: &str) -> String {
        serde_json::to_string(&json!({
            "sha": sha,
            "commit": { "message": "the commit" },
        }))
        .unwrap()
    }

    fn tree_json(truncated: bool, tree: Vec<Value>) -> String {
        serde_json::to_string(&json!({
            "truncated": truncated,
            "tree": tree,
        }))
        .unwrap()
    }

    fn tree_dir(path: &str) -> Value {
        json!({
            "path": path,
            "mode": "040000",
            "type": "tree",
            "sha": "tree-sha",
        })
    }

    fn tree_blob(path: &str, size: i64) -> Value {
        json!({
            "path": path,
            "mode": "100644",
            "type": "blob",
            "size": size,
            "sha": "blob-sha",
        })
    }

    /// The route table for a repo with one package at `sha`, tracked on `main`.
    fn one_package_routes(sha: &str) -> HashMap<String, StubResponse> {
        HashMap::from([
            (
                "/repos/owner/acme/commits/main".to_string(),
                ok_owned(commit_json(sha)),
            ),
            (
                format!("/repos/owner/acme/git/trees/{sha}"),
                ok_owned(tree_json(
                    false,
                    vec![
                        tree_dir("skills"),
                        tree_dir("skills/alpha"),
                        tree_blob("skills/alpha/SKILL.md", 40),
                    ],
                )),
            ),
            (
                format!("/owner/acme/{sha}/skills/alpha/SKILL.md"),
                ok("---\ndescription: Does alpha\n---\n\nDo alpha things.\n"),
            ),
        ])
    }

    #[tokio::test]
    async fn the_skill_repos_endpoint_lists_an_empty_store() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let client = client();
        let response = client
            .get(format!("http://{addr}/api/v1/teams/team-a/skills/repos"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let repos: Value = response.json().await.unwrap();
        assert_eq!(repos.as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn adding_a_skill_repo_fetches_packages_and_lists_the_row() {
        let routes = Arc::new(Mutex::new(HashMap::from([
            ("/repos/owner/acme".to_string(), ok_owned(repo_json("main"))),
            (
                "/repos/owner/acme/commits/main".to_string(),
                ok_owned(commit_json("sha1234")),
            ),
            (
                "/repos/owner/acme/git/trees/sha1234".to_string(),
                ok_owned(tree_json(
                    false,
                    vec![
                        tree_dir("skills"),
                        tree_dir("skills/alpha"),
                        tree_blob("skills/alpha/SKILL.md", 40),
                    ],
                )),
            ),
            (
                "/owner/acme/sha1234/skills/alpha/SKILL.md".to_string(),
                ok("---\ndescription: Does alpha\n---\n\nDo alpha things.\n"),
            ),
        ])));
        let hits = Arc::new(Mutex::new(Vec::new()));
        let stub = github_stub(routes, hits.clone()).await;
        let state = state_with_github(client_at(stub, None)).await;
        let addr = serve(state.clone()).await;
        let client = client();
        let response = client
            .post(format!("http://{addr}/api/v1/teams/team-a/skills/repos"))
            .json(&json!({ "repo": "owner/acme" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let added: Value = response.json().await.unwrap();
        assert_eq!(added["repo"], "owner/acme");
        assert_eq!(added["sha"], "sha1234");
        assert_eq!(added["package_count"], 1);
        assert_eq!(added["enabled"], true);
        assert_eq!(added["last_error"], serde_json::Value::Null);
        // The add resolved the default branch, then fetched the commit, the
        // tree, and the package file.
        let requested: Vec<String> = hits
            .lock()
            .unwrap()
            .iter()
            .map(|hit| hit.path.clone())
            .collect();
        assert_eq!(requested.len(), 4);
        assert!(requested[0] == "/repos/owner/acme", "{requested:?}");
        assert!(
            requested[1] == "/repos/owner/acme/commits/main",
            "{requested:?}"
        );
        let repos: Value = client
            .get(format!("http://{addr}/api/v1/teams/team-a/skills/repos"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(repos.as_array().unwrap().len(), 1);
        assert_eq!(repos[0]["repo"], "owner/acme");
        assert_eq!(
            repos[0]["ref"],
            serde_json::Value::Null,
            "a repo added without a ref tracks the default branch"
        );
        // The package is stored and loads through the store.
        let (instructions, paths) = state
            .store
            .load_skill_package("github.com/owner/acme/skills/alpha")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(instructions, "\n\nDo alpha things.\n");
        assert!(paths.is_empty());
    }

    #[tokio::test]
    async fn adding_a_duplicate_skill_repo_is_a_conflict() {
        let routes = Arc::new(Mutex::new(HashMap::from([
            ("/repos/owner/acme".to_string(), ok_owned(repo_json("main"))),
            (
                "/repos/owner/acme/commits/main".to_string(),
                ok_owned(commit_json("sha1234")),
            ),
            (
                "/repos/owner/acme/git/trees/sha1234".to_string(),
                ok_owned(tree_json(
                    false,
                    vec![tree_blob("skills/alpha/SKILL.md", 40)],
                )),
            ),
            (
                "/owner/acme/sha1234/skills/alpha/SKILL.md".to_string(),
                ok("---\ndescription: Does alpha\n---\n\nDo alpha things.\n"),
            ),
        ])));
        let hits = Arc::new(Mutex::new(Vec::new()));
        let stub = github_stub(routes, hits.clone()).await;
        let state = state_with_github(client_at(stub, None)).await;
        let addr = serve(state.clone()).await;
        let client = client();
        let url = format!("http://{addr}/api/v1/teams/team-a/skills/repos");
        let response = client
            .post(&url)
            .json(&json!({ "repo": "owner/acme" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response = client
            .post(&url)
            .json(&json!({ "repo": "owner/acme" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(error_code(response).await, "repo_already_exists");
        // The conflict was refused before any fetch: the stub saw exactly the
        // first add's four requests.
        assert_eq!(hits.lock().unwrap().len(), 4);
        let repos: Value = client.get(&url).send().await.unwrap().json().await.unwrap();
        assert_eq!(repos.as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn adding_a_malformed_skill_repo_is_bad_request_and_records_last_error() {
        let routes = Arc::new(Mutex::new(HashMap::new()));
        let hits = Arc::new(Mutex::new(Vec::new()));
        let stub = github_stub(routes, hits.clone()).await;
        let state = state_with_github(client_at(stub, None)).await;
        let addr = serve(state.clone()).await;
        let client = client();
        let response = client
            .post(format!("http://{addr}/api/v1/teams/team-a/skills/repos"))
            .json(&json!({ "repo": "a/b/c" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(error_code(response).await, "skill_repo_fetch");
        assert!(
            hits.lock().unwrap().is_empty(),
            "no request reaches the stub"
        );
        // The row is stored with the failure, so the pane can show it.
        let repos: Value = client
            .get(format!("http://{addr}/api/v1/teams/team-a/skills/repos"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(repos[0]["repo"], "a/b/c");
        assert_eq!(repos[0]["sha"], serde_json::Value::Null);
        assert!(
            repos[0]["last_error"]
                .as_str()
                .unwrap()
                .contains("malformed"),
            "the last error records the refusal"
        );
    }

    #[tokio::test]
    async fn adding_an_unknown_skill_repo_404s_and_records_last_error() {
        // An empty route table: the default-branch call answers 404, which
        // the client reports as a missing repository.
        let routes = Arc::new(Mutex::new(HashMap::new()));
        let hits = Arc::new(Mutex::new(Vec::new()));
        let stub = github_stub(routes, hits.clone()).await;
        let state = state_with_github(client_at(stub, None)).await;
        let addr = serve(state.clone()).await;
        let client = client();
        let response = client
            .post(format!("http://{addr}/api/v1/teams/team-a/skills/repos"))
            .json(&json!({ "repo": "owner/ghost" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(error_code(response).await, "skill_repo_fetch");
        assert_eq!(
            hits.lock().unwrap().len(),
            1,
            "the add resolves the default branch and stops at the 404"
        );
        let repos: Value = client
            .get(format!("http://{addr}/api/v1/teams/team-a/skills/repos"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(repos[0]["repo"], "owner/ghost");
        assert_eq!(repos[0]["sha"], serde_json::Value::Null);
        assert_eq!(repos[0]["package_count"], 0);
        assert!(
            repos[0]["last_error"]
                .as_str()
                .unwrap()
                .contains("was not found")
        );
    }

    #[tokio::test]
    async fn updating_a_skill_repo_refetches_the_tracked_ref_and_replaces_packages() {
        let routes = Arc::new(Mutex::new(HashMap::from([
            (
                "/repos/owner/acme/commits/main".to_string(),
                ok_owned(commit_json("sha1")),
            ),
            (
                "/repos/owner/acme/git/trees/sha1".to_string(),
                ok_owned(tree_json(
                    false,
                    vec![
                        tree_dir("skills"),
                        tree_dir("skills/alpha"),
                        tree_blob("skills/alpha/SKILL.md", 40),
                    ],
                )),
            ),
            (
                "/owner/acme/sha1/skills/alpha/SKILL.md".to_string(),
                ok("---\ndescription: Does alpha\n---\n\nversion one instructions.\n"),
            ),
        ])));
        let hits = Arc::new(Mutex::new(Vec::new()));
        let stub = github_stub(routes.clone(), hits.clone()).await;
        let state = state_with_github(client_at(stub, None)).await;
        let addr = serve(state.clone()).await;
        let client = client();
        let response = client
            .post(format!("http://{addr}/api/v1/teams/team-a/skills/repos"))
            .json(&json!({ "repo": "owner/acme", "ref": "main" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.json::<Value>().await.unwrap()["sha"], "sha1");
        // The upstream moves main to a second commit that replaces the alpha
        // package and adds a beta one.
        routes.lock().unwrap().insert(
            "/repos/owner/acme/commits/main".to_string(),
            ok_owned(commit_json("sha2")),
        );
        routes.lock().unwrap().insert(
            "/repos/owner/acme/git/trees/sha2".to_string(),
            ok_owned(tree_json(
                false,
                vec![
                    tree_dir("skills"),
                    tree_dir("skills/alpha"),
                    tree_blob("skills/alpha/SKILL.md", 40),
                    tree_dir("skills/beta"),
                    tree_blob("skills/beta/SKILL.md", 44),
                ],
            )),
        );
        routes.lock().unwrap().insert(
            "/owner/acme/sha2/skills/alpha/SKILL.md".to_string(),
            ok("---\ndescription: Does alpha better\n---\n\nversion two instructions.\n"),
        );
        routes.lock().unwrap().insert(
            "/owner/acme/sha2/skills/beta/SKILL.md".to_string(),
            ok("---\ndescription: Does beta\n---\n\nbeta instructions.\n"),
        );
        let response = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/skills/repos/owner%2Facme/update"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let updated: Value = response.json().await.unwrap();
        assert_eq!(updated["sha"], "sha2");
        assert_eq!(updated["package_count"], 2);
        // The old version is gone: the alpha package holds the second
        // commit's instructions and the beta package exists.
        let (instructions, _) = state
            .store
            .load_skill_package("github.com/owner/acme/skills/alpha")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(instructions, "\n\nversion two instructions.\n");
        assert!(
            state
                .store
                .load_skill_package("github.com/owner/acme/skills/beta")
                .await
                .unwrap()
                .is_some()
        );
        // The update re-resolved the stored ref and never asked for the
        // default branch or the first commit's tree.
        let requested: Vec<String> = hits
            .lock()
            .unwrap()
            .iter()
            .map(|hit| hit.path.clone())
            .collect();
        assert!(
            !requested
                .iter()
                .any(|path| path.as_str() == "/repos/owner/acme"),
            "the update must not resolve the default branch: {requested:?}"
        );
        assert!(
            requested
                .iter()
                .any(|path| path.as_str() == "/repos/owner/acme/commits/main"),
            "the update must re-resolve the tracked ref: {requested:?}"
        );
        assert!(
            requested
                .iter()
                .any(|path| path.as_str() == "/repos/owner/acme/git/trees/sha2"),
            "the update must fetch the new commit's tree: {requested:?}"
        );
    }

    #[tokio::test]
    async fn updating_an_unknown_skill_repo_is_not_found() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let client = client();
        let response = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/skills/repos/owner%2Facme/update"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(error_code(response).await, "repo_not_found");
    }

    #[tokio::test]
    async fn removing_a_skill_repo_deletes_it_and_its_packages() {
        let routes = Arc::new(Mutex::new(one_package_routes("sha1234")));
        let hits = Arc::new(Mutex::new(Vec::new()));
        let stub = github_stub(routes, hits).await;
        let state = state_with_github(client_at(stub, None)).await;
        let store = state.store.clone();
        store
            .insert_skill_repo("owner/acme", "github.com", Some("main"))
            .await
            .unwrap();
        fetch_and_index(&state.github, &store, "owner/acme", Some("main"))
            .await
            .unwrap();
        let addr = serve(state.clone()).await;
        let client = client();
        let response = client
            .delete(format!(
                "http://{addr}/api/v1/teams/team-a/skills/repos/owner%2Facme"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let repos: Value = client
            .get(format!("http://{addr}/api/v1/teams/team-a/skills/repos"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(repos.as_array().unwrap().len(), 0);
        assert!(
            store.advertised_skill_packages().await.unwrap().is_empty(),
            "the packages disappear with the repo"
        );
        // Removing again is a 404: the row and its packages are gone.
        let response = client
            .delete(format!(
                "http://{addr}/api/v1/teams/team-a/skills/repos/owner%2Facme"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn the_skill_repo_enabled_toggle_flips_a_repo() {
        let state = test_state().await;
        state
            .store
            .insert_skill_repo("owner/acme", "github.com", None)
            .await
            .unwrap();
        let addr = serve(state.clone()).await;
        let client = client();
        let url = format!("http://{addr}/api/v1/teams/team-a/skills/repos/owner%2Facme");
        let response = client
            .patch(&url)
            .json(&json!({ "enabled": false }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let repos: Value = client
            .get(format!("http://{addr}/api/v1/teams/team-a/skills/repos"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(repos[0]["enabled"], false);
        let response = client
            .patch(&url)
            .json(&json!({ "enabled": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let repos: Value = client
            .get(format!("http://{addr}/api/v1/teams/team-a/skills/repos"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(repos[0]["enabled"], true);
        // An unknown repo toggles to a 404.
        let response = client
            .patch(format!(
                "http://{addr}/api/v1/teams/team-a/skills/repos/owner%2Facme2"
            ))
            .json(&json!({ "enabled": false }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_secret_is_set_listed_without_its_value_replaced_and_deleted() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let client = client();
        let url = format!("http://{addr}/api/v1/teams/team-a/secrets/GITHUB_TOKEN");

        let set = client
            .put(&url)
            .json(&json!({ "value": "ghp_first_value" }))
            .send()
            .await
            .unwrap();
        assert_eq!(set.status(), StatusCode::OK);
        let set: Value = set.json().await.unwrap();
        assert_eq!(set["name"], "GITHUB_TOKEN");
        assert_eq!(set["uses"], 0);
        assert!(set.get("value").is_none());

        let replaced = client
            .put(&url)
            .json(&json!({ "value": "ghp_second_value" }))
            .send()
            .await
            .unwrap();
        assert_eq!(replaced.status(), StatusCode::OK);

        let listed = client
            .get(format!("http://{addr}/api/v1/teams/team-a/secrets"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let rows: Value = serde_json::from_str(&listed).unwrap();
        assert_eq!(rows.as_array().unwrap().len(), 1);
        assert_eq!(rows[0]["name"], "GITHUB_TOKEN");
        assert!(!listed.contains("ghp_"), "the list holds a value: {listed}");
        let env = state
            .store
            .use_secrets(&["GITHUB_TOKEN".to_string()], 0)
            .await
            .unwrap();
        assert_eq!(env.0["GITHUB_TOKEN"], "ghp_second_value");

        let deleted = client.delete(&url).send().await.unwrap();
        assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
        let deleted = client.delete(&url).send().await.unwrap();
        assert_eq!(deleted.status(), StatusCode::NOT_FOUND);
        let body: Value = deleted.json().await.unwrap();
        assert_eq!(body["error"]["code"], "secret_not_found");
    }

    #[tokio::test]
    async fn a_secret_with_an_invalid_name_or_value_is_refused_before_writing() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let client = client();

        for (name, value, code) in [
            ("github_token", "ghp_long_value", "secret_name_invalid"),
            ("1TOKEN", "ghp_long_value", "secret_name_invalid"),
            ("GITHUB_TOKEN", "short", "secret_value_invalid"),
        ] {
            let response = client
                .put(format!("http://{addr}/api/v1/teams/team-a/secrets/{name}"))
                .json(&json!({ "value": value }))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{name}");
            let body: Value = response.json().await.unwrap();
            assert_eq!(body["error"]["code"], code, "{name}");
        }
        assert!(state.store.list_secrets().await.unwrap().is_empty());
    }

    /// A state whose persona `coder` runs on `test`, an OpenAI model from
    /// the catalogue, so a call needs the team's key.
    async fn state_with_a_catalogue_model() -> TestState {
        let models = Models::new(
            HashMap::from([(
                "test".to_string(),
                ModelSlot {
                    description: String::new(),
                    default: Some(ModelDefault {
                        provider: "openai".into(),
                        name: "gpt-test".into(),
                        base_url: Some("http://127.0.0.1:9".into()),
                        price_input_per_mtok: 0.0,
                        price_output_per_mtok: 0.0,
                    }),
                    max_output_tokens: None,
                    thinking_budget_tokens: None,
                },
            )]),
            client(),
            bosun_agent::model_url::TeamHttp::new(&reqwest::Client::new(), false).unwrap(),
        );
        let personas = HashMap::from([(
            "coder".to_string(),
            persona_config("test", Permission::ReadWrite, "*", None),
        )]);
        state_with_models_on(test_store().await, models, personas, Some("coder")).await
    }

    #[tokio::test]
    async fn a_session_whose_model_has_no_key_is_refused_before_the_node_sees_a_command() {
        let state = state_with_a_catalogue_model().await;
        enrol_test_node(state.directory.pool(), TEST_TEAM, "n1").await;
        state.registry.upsert(
            &state.team,
            "n1",
            "0.5.5",
            UpdateStatus::default(),
            SystemTime::now(),
        );
        let addr = serve(state.clone()).await;

        let response = client()
            .post(format!("http://{addr}/api/v1/teams/team-a/sessions"))
            .json(&json!({
                "node": "n1",
                "source": { "dir": { "path": "/tmp/x" } },
                "persona": "coder"
            }))
            .send()
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(error_code(response).await, "provider_key_missing");
        assert!(!state.commands.pending(&state.team, "n1"));
        assert!(state.store.list_sessions().await.unwrap().is_empty());
    }

    /// A state whose persona `coder` runs on slot `bare`, which has no
    /// default, so only a team model makes it usable.
    async fn state_with_a_slot_without_a_default() -> TestState {
        let models = Models::new(
            HashMap::from([(
                "bare".to_string(),
                ModelSlot {
                    description: String::new(),
                    default: None,
                    max_output_tokens: None,
                    thinking_budget_tokens: None,
                },
            )]),
            client(),
            bosun_agent::model_url::TeamHttp::new(&reqwest::Client::new(), false).unwrap(),
        );
        let personas = HashMap::from([(
            "coder".to_string(),
            persona_config("bare", Permission::ReadWrite, "*", None),
        )]);
        state_with_models_on(test_store().await, models, personas, Some("coder")).await
    }

    /// Maps slot `slot` of `store`'s team to a connection to the public
    /// OpenAI API.
    async fn map_slot(store: &TeamStore, slot: &str) {
        store
            .set_connection(
                "work",
                &bosun_store::team_models::ConnectionFields {
                    kind: "openai",
                    base_url: "",
                    label: "Work",
                    key: Some("sk-work"),
                },
                TEST_USER,
                0,
            )
            .await
            .unwrap();
        store
            .set_team_model(&TeamModel {
                slot: slot.to_string(),
                connection: "work".to_string(),
                model_name: "gpt-work".to_string(),
                price_input_per_mtok: None,
                price_output_per_mtok: None,
                max_output_tokens: None,
                thinking_budget_tokens: None,
                updated_by: TEST_USER.to_string(),
                updated_at_secs: 0,
            })
            .await
            .unwrap();
    }

    async fn start_session_on_n1(state: &Arc<AppState>) -> reqwest::Response {
        enrol_test_node(state.directory.pool(), TEST_TEAM, "n1").await;
        state.registry.upsert(
            &test_team(),
            "n1",
            "0.5.5",
            UpdateStatus::default(),
            SystemTime::now(),
        );
        let addr = serve(state.clone()).await;
        client()
            .post(format!("http://{addr}/api/v1/teams/team-a/sessions"))
            .json(&json!({
                "node": "n1",
                "source": { "dir": { "path": "/tmp/x" } },
                "persona": "coder"
            }))
            .send()
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_session_on_a_slot_that_is_not_set_up_is_refused_before_the_node_sees_a_command() {
        let state = state_with_a_slot_without_a_default().await;

        let response = start_session_on_n1(&state).await;

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body: ErrorBody = response.json().await.unwrap();
        assert_eq!(body.error.code, "model_not_set_up");
        assert!(
            body.error.message.contains("bare"),
            "{}",
            body.error.message
        );
        assert!(!state.commands.pending(&state.team, "n1"));
        assert!(state.store.list_sessions().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_session_on_a_slot_the_team_maps_reaches_the_node() {
        let state = state_with_a_slot_without_a_default().await;
        map_slot(&state.store, "bare").await;

        let request = tokio::spawn({
            let state = state.clone();
            async move { start_session_on_n1(&state).await }
        });

        wait_for("the node to receive the session's command", || {
            let state = state.clone();
            async move { state.commands.pending(&test_team(), "n1") }
        })
        .await;
        request.abort();
    }

    // A slot that is not set up is not a crash: the session's next call
    // tells the user, as a missing key does.
    #[tokio::test]
    async fn recover_keeps_running_a_session_on_a_slot_without_a_default() {
        for mapped in [true, false] {
            let state = state_with_a_slot_without_a_default().await;
            if mapped {
                map_slot(&state.store, "bare").await;
            }
            let mut running = session("s1");
            running.model = "bare".into();
            running.state = SessionState::Running;
            state
                .store
                .create_session(&running, TEST_USER)
                .await
                .unwrap();

            recover(&state).await;

            let session = state.store.get_session("s1").await.unwrap().unwrap();
            assert_eq!(session.state, SessionState::Running, "mapped: {mapped}");
            assert_eq!(session.interrupt_cause, None, "mapped: {mapped}");
            assert!(
                state.loops.subscribe(&state.team, "s1").is_some(),
                "mapped: {mapped}"
            );
        }
    }

    #[tokio::test]
    async fn a_session_whose_model_has_a_key_reaches_the_node() {
        let state = state_with_a_catalogue_model().await;
        enrol_test_node(state.directory.pool(), TEST_TEAM, "n1").await;
        state
            .store
            .set_provider_key("openai", "Team key", "sk-value", TEST_USER, 0)
            .await
            .unwrap();
        state.registry.upsert(
            &state.team,
            "n1",
            "0.5.5",
            UpdateStatus::default(),
            SystemTime::now(),
        );
        let addr = serve(state.clone()).await;

        let request = tokio::spawn(
            client()
                .post(format!("http://{addr}/api/v1/teams/team-a/sessions"))
                .json(&json!({
                    "node": "n1",
                    "source": { "dir": { "path": "/tmp/x" } },
                    "persona": "coder"
                }))
                .send(),
        );

        wait_for("the node to receive the session's command", || {
            let state = state.clone();
            async move { state.commands.pending(&test_team(), "n1") }
        })
        .await;
        request.abort();
    }

    #[tokio::test]
    async fn a_persona_switch_to_a_model_with_no_key_is_refused_and_changes_nothing() {
        let state = state_with_a_catalogue_model().await;
        let store = state.store.clone();
        let mut root = session("s1");
        root.persona = Some("old".into());
        store.create_session(&root, TEST_USER).await.unwrap();
        let addr = serve(state.clone()).await;

        let response = client()
            .patch(format!("http://{addr}/api/v1/teams/team-a/sessions/s1"))
            .json(&json!({ "persona": "coder" }))
            .send()
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(error_code(response).await, "provider_key_missing");
        let stored = store.get_session("s1").await.unwrap().unwrap();
        assert_eq!(stored.persona.as_deref(), Some("old"));
    }

    #[tokio::test]
    async fn a_persona_switch_to_a_slot_that_is_not_set_up_is_refused_and_changes_nothing() {
        let state = state_with_a_slot_without_a_default().await;
        let store = state.store.clone();
        let mut root = session("s1");
        root.persona = Some("old".into());
        store.create_session(&root, TEST_USER).await.unwrap();
        let addr = serve(state.clone()).await;

        let response = client()
            .patch(format!("http://{addr}/api/v1/teams/team-a/sessions/s1"))
            .json(&json!({ "persona": "coder" }))
            .send()
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(error_code(response).await, "model_not_set_up");
        let stored = store.get_session("s1").await.unwrap().unwrap();
        assert_eq!(stored.persona.as_deref(), Some("old"));
    }

    /// A state whose one model, `test`, is an OpenAI model.
    async fn state_with_an_openai_model() -> TestState {
        let unused: SocketAddr = "127.0.0.1:9".parse().unwrap();
        state_with_catalog(
            HashMap::from([("test".to_string(), openai_provider(unused))]),
            HashMap::new(),
            None,
        )
        .await
    }

    #[tokio::test]
    async fn a_provider_key_is_set_listed_without_its_value_replaced_and_deleted() {
        let state = state_with_an_openai_model().await;
        let addr = serve(state.clone()).await;
        let client = client();
        let url = format!("http://{addr}/api/v1/teams/team-a/keys/openai");

        let set = client
            .put(&url)
            .json(&json!({ "label": "Team key", "value": "sk-first-value" }))
            .send()
            .await
            .unwrap();
        assert_eq!(set.status(), StatusCode::OK);
        let set: Value = set.json().await.unwrap();
        assert_eq!(set["provider"], "openai");
        assert_eq!(set["label"], "Team key");
        assert!(set.get("value").is_none());

        let replaced = client
            .put(&url)
            .json(&json!({ "label": "New key", "value": "sk-second-value" }))
            .send()
            .await
            .unwrap();
        assert_eq!(replaced.status(), StatusCode::OK);

        let listed = client
            .get(format!("http://{addr}/api/v1/teams/team-a/keys"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let body: Value = serde_json::from_str(&listed).unwrap();
        assert_eq!(body["providers"], json!(["openai"]));
        assert_eq!(body["keys"].as_array().unwrap().len(), 1);
        assert_eq!(body["keys"][0]["label"], "New key");
        assert!(!listed.contains("sk-"), "the list holds a value: {listed}");
        assert_eq!(
            state.store.provider_key("openai").await.unwrap().as_deref(),
            Some("sk-second-value")
        );

        let deleted = client.delete(&url).send().await.unwrap();
        assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
        let deleted = client.delete(&url).send().await.unwrap();
        assert_eq!(
            (deleted.status(), error_code(deleted).await),
            (StatusCode::NOT_FOUND, "provider_key_not_found".to_string())
        );
    }

    #[tokio::test]
    async fn a_member_who_is_not_an_admin_reads_the_keys_but_cannot_change_them() {
        let state = state_with_an_openai_model().await;
        state
            .store
            .set_provider_key("openai", "Team key", "sk-value", TEST_USER, 100)
            .await
            .unwrap();
        signed_in_user(
            &state.test_store.database.pool,
            "user-2",
            "team-b",
            "token-b",
        )
        .await;
        state
            .test_store
            .database
            .pool
            .get()
            .await
            .unwrap()
            .execute(
                "INSERT INTO members (team_id, user_id, role) VALUES ('team-a', 'user-2', 'member')",
                &[],
            )
            .await
            .unwrap();
        let addr = serve(state.clone()).await;
        let member = session_cookie("token-b");

        for method in ["PUT", "DELETE"] {
            let response = reqwest::Client::new()
                .request(
                    method.parse().unwrap(),
                    format!("http://{addr}/api/v1/teams/team-a/keys/openai"),
                )
                .header(header::COOKIE, &member)
                .json(&json!({ "label": "Mine", "value": "sk-member-value" }))
                .send()
                .await
                .unwrap();
            assert_eq!(
                (response.status(), error_code(response).await),
                (StatusCode::FORBIDDEN, "forbidden".to_string()),
                "{method}"
            );
        }
        let listed = reqwest::Client::new()
            .get(format!("http://{addr}/api/v1/teams/team-a/keys"))
            .header(header::COOKIE, &member)
            .send()
            .await
            .unwrap();
        assert_eq!(listed.status(), StatusCode::OK);
        assert_eq!(
            state.store.provider_key("openai").await.unwrap().as_deref(),
            Some("sk-value")
        );
    }

    #[tokio::test]
    async fn an_unknown_provider_or_an_invalid_key_is_refused_before_writing() {
        let state = state_with_an_openai_model().await;
        let addr = serve(state.clone()).await;
        let client = client();
        let long_value = "k".repeat(MAX_PROVIDER_KEY_BYTES + 1);
        let long_label = "l".repeat(MAX_PROVIDER_KEY_LABEL_CHARS + 1);

        for (provider, label, value, code) in [
            ("anthropic", "Key", "sk-value", "provider_unknown"),
            ("openai", "Key", "", "provider_key_invalid"),
            ("openai", "Key", "   ", "provider_key_invalid"),
            ("openai", "Key", long_value.as_str(), "provider_key_invalid"),
            (
                "openai",
                long_label.as_str(),
                "sk-value",
                "provider_key_invalid",
            ),
        ] {
            let response = client
                .put(format!("http://{addr}/api/v1/teams/team-a/keys/{provider}"))
                .json(&json!({ "label": label, "value": value }))
                .send()
                .await
                .unwrap();
            assert_eq!(
                (response.status(), error_code(response).await),
                (StatusCode::BAD_REQUEST, code.to_string()),
                "{provider} {value:.10}"
            );
        }
        assert!(state.store.list_provider_keys().await.unwrap().is_empty());
    }

    /// Sends `method` to connection `name` of team A as the test user, with
    /// `body` when it is not null.
    async fn connection_request(
        addr: SocketAddr,
        method: &str,
        name: &str,
        body: Value,
    ) -> reqwest::Response {
        let mut request = client().request(
            method.parse().unwrap(),
            format!("http://{addr}/api/v1/teams/team-a/connections/{name}"),
        );
        if !body.is_null() {
            request = request.json(&body);
        }
        request.send().await.unwrap()
    }

    #[tokio::test]
    async fn a_connection_is_created_listed_without_its_key_changed_without_a_key_and_deleted() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;

        let created = connection_request(
            addr,
            "PUT",
            "work",
            json!({
                "kind": "openai",
                "base_url": "https://1.1.1.1/v1",
                "label": "Work",
                "key": "sk-first-value"
            }),
        )
        .await;
        assert_eq!(created.status(), StatusCode::OK);
        let created: Value = created.json().await.unwrap();
        assert_eq!(created["name"], "work");
        assert_eq!(created["base_url"], "https://1.1.1.1/v1");
        assert!(created.get("key").is_none());

        let changed = connection_request(
            addr,
            "PUT",
            "work",
            json!({ "kind": "openai", "base_url": "https://1.1.1.1/v1", "label": "Changed" }),
        )
        .await;
        assert_eq!(changed.status(), StatusCode::OK);

        let listed = client()
            .get(format!("http://{addr}/api/v1/teams/team-a/connections"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let body: Value = serde_json::from_str(&listed).unwrap();
        assert_eq!(body.as_array().unwrap().len(), 1);
        assert_eq!(body[0]["kind"], "openai");
        assert_eq!(body[0]["base_url"], "https://1.1.1.1/v1");
        assert_eq!(body[0]["label"], "Changed");
        assert_eq!(body[0]["used_by"], json!([]));
        assert!(!listed.contains("sk-"), "the list holds a key: {listed}");
        let stored = state.store.connection("work").await.unwrap().unwrap();
        assert_eq!(stored.key, "sk-first-value");

        let deleted = connection_request(addr, "DELETE", "work", Value::Null).await;
        assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
        let deleted = connection_request(addr, "DELETE", "work", Value::Null).await;
        assert_eq!(
            (deleted.status(), error_code(deleted).await),
            (StatusCode::NOT_FOUND, "connection_not_found".to_string())
        );
    }

    #[tokio::test]
    async fn a_connection_change_of_kind_or_base_url_needs_the_key() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let created = connection_request(
            addr,
            "PUT",
            "work",
            json!({ "kind": "openai", "base_url": "https://1.1.1.1/v1", "label": "Work", "key": "sk-value" }),
        )
        .await;
        assert_eq!(created.status(), StatusCode::OK);
        let before = state.store.list_connections().await.unwrap();

        for (kind, base_url) in [
            ("anthropic", "https://1.1.1.1/v1"),
            ("openai", "https://8.8.8.8/v1"),
        ] {
            let response = connection_request(
                addr,
                "PUT",
                "work",
                json!({ "kind": kind, "base_url": base_url, "label": "Work" }),
            )
            .await;
            assert_eq!(
                (response.status(), error_code(response).await),
                (
                    StatusCode::BAD_REQUEST,
                    "connection_key_missing".to_string()
                ),
                "{kind} {base_url}"
            );
        }
        assert_eq!(state.store.list_connections().await.unwrap(), before);

        let relabelled = connection_request(
            addr,
            "PUT",
            "work",
            json!({ "kind": "openai", "base_url": "https://1.1.1.1/v1", "label": "Renamed" }),
        )
        .await;
        assert_eq!(relabelled.status(), StatusCode::OK);
        let stored = state.store.connection("work").await.unwrap().unwrap();
        assert_eq!(stored.key, "sk-value");
    }

    #[tokio::test]
    async fn a_new_connection_without_a_key_is_refused() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;

        let response = connection_request(
            addr,
            "PUT",
            "work",
            json!({ "kind": "openai", "base_url": "", "label": "Work" }),
        )
        .await;
        assert_eq!(
            (response.status(), error_code(response).await),
            (
                StatusCode::BAD_REQUEST,
                "connection_key_missing".to_string()
            )
        );
        assert!(state.store.list_connections().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_connection_with_a_refused_base_url_answers_model_url_refused_with_the_reason() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;

        // No case for `NoHost`: the URL parser refuses an https URL without
        // a host, so it answers `CannotParse` instead.
        for (base_url, reason) in [
            ("not a url", ModelUrlRefused::CannotParse),
            ("http://1.1.1.1/v1", ModelUrlRefused::NotHttps),
            ("https://user:pw@1.1.1.1/v1", ModelUrlRefused::HasUserInfo),
            ("https://1.1.1.1/v1?a=1", ModelUrlRefused::HasQuery),
            ("https://1.1.1.1/v1#a", ModelUrlRefused::HasFragment),
            ("https://10.0.0.1/v1", ModelUrlRefused::RefusedAddress),
            ("https://[::1]/v1", ModelUrlRefused::RefusedAddress),
            ("https://localhost/v1", ModelUrlRefused::RefusedAddress),
            (
                "https://no-such-host.invalid/v1",
                ModelUrlRefused::CannotResolve,
            ),
        ] {
            let response = connection_request(
                addr,
                "PUT",
                "work",
                json!({ "kind": "openai", "base_url": base_url, "label": "Work", "key": "sk-value" }),
            )
            .await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{base_url}");
            let body: ErrorBody = response.json().await.unwrap();
            assert_eq!(
                (body.error.code.as_str(), body.error.message),
                ("model_url_refused", reason.to_string()),
                "{base_url}"
            );
        }
        assert!(state.store.list_connections().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_connection_to_a_private_url_passes_when_the_operator_allows_it() {
        let models = Models::new(
            HashMap::new(),
            client(),
            bosun_agent::model_url::TeamHttp::new(&reqwest::Client::new(), true).unwrap(),
        );
        let state = state_with_models_on(test_store().await, models, HashMap::new(), None).await;
        let addr = serve(state.clone()).await;

        let response = connection_request(
            addr,
            "PUT",
            "local",
            json!({
                "kind": "openai",
                "base_url": "http://127.0.0.1:8080/v1",
                "label": "Local",
                "key": "sk-value"
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn a_connection_with_an_invalid_name_kind_key_or_label_is_refused_before_writing() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let long_name = "n".repeat(MAX_NODE_NAME_BYTES + 1);
        let long_key = "k".repeat(MAX_PROVIDER_KEY_BYTES + 1);
        let long_label = "l".repeat(MAX_PROVIDER_KEY_LABEL_CHARS + 1);

        for (name, kind, label, key, code) in [
            (
                "bad%20name",
                "openai",
                "Work",
                "sk-value",
                "connection_name_invalid",
            ),
            (
                long_name.as_str(),
                "openai",
                "Work",
                "sk-value",
                "connection_name_invalid",
            ),
            (
                "work",
                "gemini",
                "Work",
                "sk-value",
                "connection_kind_unknown",
            ),
            ("work", "openai", "Work", "   ", "connection_key_invalid"),
            (
                "work",
                "openai",
                "Work",
                long_key.as_str(),
                "connection_key_invalid",
            ),
            (
                "work",
                "openai",
                long_label.as_str(),
                "sk-value",
                "connection_key_invalid",
            ),
        ] {
            let response = connection_request(
                addr,
                "PUT",
                name,
                json!({ "kind": kind, "base_url": "", "label": label, "key": key }),
            )
            .await;
            assert_eq!(
                (response.status(), error_code(response).await),
                (StatusCode::BAD_REQUEST, code.to_string()),
                "{name:.10} {kind} {key:.10}"
            );
        }
        assert!(state.store.list_connections().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_connection_a_team_model_uses_is_not_deleted() {
        let state = test_state().await;
        state
            .store
            .set_connection(
                "work",
                &ConnectionFields {
                    kind: "openai",
                    base_url: "",
                    label: "Work",
                    key: Some("sk-value"),
                },
                TEST_USER,
                100,
            )
            .await
            .unwrap();
        state
            .store
            .set_team_model(&TeamModel {
                slot: "flash".to_string(),
                connection: "work".to_string(),
                model_name: "gpt-test".to_string(),
                price_input_per_mtok: None,
                price_output_per_mtok: None,
                max_output_tokens: None,
                thinking_budget_tokens: None,
                updated_by: TEST_USER.to_string(),
                updated_at_secs: 100,
            })
            .await
            .unwrap();
        let addr = serve(state.clone()).await;

        let response = connection_request(addr, "DELETE", "work", Value::Null).await;
        assert_eq!(
            (response.status(), error_code(response).await),
            (StatusCode::CONFLICT, "connection_in_use".to_string())
        );
        let listed = client()
            .get(format!("http://{addr}/api/v1/teams/team-a/connections"))
            .send()
            .await
            .unwrap();
        let listed: Value = listed.json().await.unwrap();
        assert_eq!(listed[0]["used_by"], json!(["flash"]));
    }

    #[tokio::test]
    async fn a_member_who_is_not_an_admin_reads_the_connections_but_cannot_change_them() {
        let state = test_state().await;
        state
            .store
            .set_connection(
                "work",
                &ConnectionFields {
                    kind: "openai",
                    base_url: "",
                    label: "Work",
                    key: Some("sk-value"),
                },
                TEST_USER,
                100,
            )
            .await
            .unwrap();
        signed_in_user(
            &state.test_store.database.pool,
            "user-2",
            "team-b",
            "token-b",
        )
        .await;
        state
            .test_store
            .database
            .pool
            .get()
            .await
            .unwrap()
            .execute(
                "INSERT INTO members (team_id, user_id, role) VALUES ('team-a', 'user-2', 'member')",
                &[],
            )
            .await
            .unwrap();
        let addr = serve(state.clone()).await;
        let member = session_cookie("token-b");

        for method in ["PUT", "DELETE"] {
            let response = reqwest::Client::new()
                .request(
                    method.parse().unwrap(),
                    format!("http://{addr}/api/v1/teams/team-a/connections/work"),
                )
                .header(header::COOKIE, &member)
                .json(&json!({ "kind": "openai", "base_url": "", "label": "Mine", "key": "sk-member" }))
                .send()
                .await
                .unwrap();
            assert_eq!(
                (response.status(), error_code(response).await),
                (StatusCode::FORBIDDEN, "forbidden".to_string()),
                "{method}"
            );
        }
        let listed = reqwest::Client::new()
            .get(format!("http://{addr}/api/v1/teams/team-a/connections"))
            .header(header::COOKIE, &member)
            .send()
            .await
            .unwrap();
        assert_eq!(listed.status(), StatusCode::OK);
        let stored = state.store.connection("work").await.unwrap().unwrap();
        assert_eq!(
            (stored.key.as_str(), stored.kind.as_str()),
            ("sk-value", "openai")
        );
    }

    /// A slot with `provider`'s default, or with no default when `provider`
    /// is None.
    fn team_model_slot(provider: Option<&str>, description: &str) -> ModelSlot {
        ModelSlot {
            description: description.to_string(),
            default: provider.map(|provider| ModelDefault {
                provider: provider.to_string(),
                name: format!("{provider}-default"),
                base_url: Some(format!("https://{provider}.example/v1")),
                price_input_per_mtok: 1.0,
                price_output_per_mtok: 2.0,
            }),
            max_output_tokens: None,
            thinking_budget_tokens: None,
        }
    }

    /// A state whose slots are `deep` and `main` with an `anthropic`
    /// default, `spare` with an `openai` default and `flash` with none, with
    /// one persona per slot. The team has a key for `anthropic` and a
    /// connection `work`, and maps `deep` to it.
    async fn team_model_state() -> TestState {
        team_model_state_with(HashMap::from([
            ("deep".to_string(), team_model_slot(Some("anthropic"), "")),
            (
                "main".to_string(),
                team_model_slot(Some("anthropic"), "For most work"),
            ),
            ("spare".to_string(), team_model_slot(Some("openai"), "")),
            ("flash".to_string(), team_model_slot(None, "Fast and cheap")),
        ]))
        .await
    }

    /// [`team_model_state`] with `slots` and one persona per slot. The team's
    /// rows are the same, so `deep` may be mapped and not configured.
    async fn team_model_state_with(slots: HashMap<String, ModelSlot>) -> TestState {
        let personas = slots
            .keys()
            .map(|slot| {
                (
                    format!("{slot}-persona"),
                    persona_config(slot, Permission::ReadWrite, "*", None),
                )
            })
            .collect();
        let models = Models::new(
            slots,
            client(),
            bosun_agent::model_url::TeamHttp::new(&reqwest::Client::new(), false).unwrap(),
        );
        let test_store = test_store().await;
        test_store
            .store
            .set_provider_key("anthropic", "Main", "sk-anthropic", TEST_USER, 0)
            .await
            .unwrap();
        test_store
            .store
            .set_connection(
                "work",
                &ConnectionFields {
                    kind: "openai",
                    base_url: "",
                    label: "Work",
                    key: Some("sk-work"),
                },
                TEST_USER,
                0,
            )
            .await
            .unwrap();
        test_store
            .store
            .set_team_model(&TeamModel {
                slot: "deep".to_string(),
                connection: "work".to_string(),
                model_name: "gpt-deep".to_string(),
                price_input_per_mtok: Some(3.0),
                price_output_per_mtok: None,
                max_output_tokens: Some(8000),
                thinking_budget_tokens: None,
                updated_by: TEST_USER.to_string(),
                updated_at_secs: 0,
            })
            .await
            .unwrap();
        state_with_models_on(test_store, models, personas, None).await
    }

    /// Sends `method` to slot `slot` of team A as the test user, with `body`
    /// when it is not null.
    async fn team_model_request(
        addr: SocketAddr,
        method: &str,
        slot: &str,
        body: Value,
    ) -> reqwest::Response {
        let mut request = client().request(
            method.parse().unwrap(),
            format!("http://{addr}/api/v1/teams/team-a/models/{slot}"),
        );
        if !body.is_null() {
            request = request.json(&body);
        }
        request.send().await.unwrap()
    }

    async fn team_models_listed(addr: SocketAddr) -> Value {
        let response = client()
            .get(format!("http://{addr}/api/v1/teams/team-a/models"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        response.json().await.unwrap()
    }

    #[tokio::test]
    async fn team_model_list_answers_every_slot_in_order_with_its_state() {
        let state = team_model_state().await;
        let addr = serve(state.clone()).await;

        let listed = team_models_listed(addr).await;
        assert_eq!(
            listed,
            json!([
                {
                    "slot": "deep",
                    "description": "",
                    "default": {
                        "provider": "anthropic",
                        "name": "anthropic-default",
                        "base_url": "https://anthropic.example/v1"
                    },
                    "team_model": {
                        "connection": "work",
                        "model_name": "gpt-deep",
                        "price_input_per_mtok": 3.0,
                        "price_output_per_mtok": null,
                        "max_output_tokens": 8000,
                        "thinking_budget_tokens": null
                    },
                    "state": "team_model"
                },
                {
                    "slot": "flash",
                    "description": "Fast and cheap",
                    "default": null,
                    "team_model": null,
                    "state": "not_set_up"
                },
                {
                    "slot": "main",
                    "description": "For most work",
                    "default": {
                        "provider": "anthropic",
                        "name": "anthropic-default",
                        "base_url": "https://anthropic.example/v1"
                    },
                    "team_model": null,
                    "state": "default"
                },
                {
                    "slot": "spare",
                    "description": "",
                    "default": {
                        "provider": "openai",
                        "name": "openai-default",
                        "base_url": "https://openai.example/v1"
                    },
                    "team_model": null,
                    "state": "default_without_key"
                },
            ])
        );
    }

    #[tokio::test]
    async fn team_model_is_mapped_changed_and_removed() {
        let state = team_model_state().await;
        let addr = serve(state.clone()).await;

        let mapped = team_model_request(
            addr,
            "PUT",
            "flash",
            json!({ "connection": "work", "model_name": "gpt-flash" }),
        )
        .await;
        assert_eq!(mapped.status(), StatusCode::OK);
        let mapped: Value = mapped.json().await.unwrap();
        assert_eq!(mapped["slot"], "flash");
        assert_eq!(mapped["state"], "team_model");
        assert_eq!(mapped["team_model"]["model_name"], "gpt-flash");
        assert_eq!(mapped["team_model"]["price_input_per_mtok"], Value::Null);

        let changed = team_model_request(
            addr,
            "PUT",
            "flash",
            json!({
                "connection": "work",
                "model_name": "gpt-flash-2",
                "price_input_per_mtok": 0.5,
                "price_output_per_mtok": 1.5,
                "max_output_tokens": 4096,
                "thinking_budget_tokens": 0
            }),
        )
        .await;
        assert_eq!(changed.status(), StatusCode::OK);
        let stored = state.store.list_team_models().await.unwrap();
        let flash = stored.iter().find(|model| model.slot == "flash").unwrap();
        assert_eq!(
            (
                flash.model_name.as_str(),
                flash.price_input_per_mtok,
                flash.price_output_per_mtok,
                flash.max_output_tokens,
                flash.thinking_budget_tokens,
                flash.updated_by.as_str(),
            ),
            (
                "gpt-flash-2",
                Some(0.5),
                Some(1.5),
                Some(4096),
                Some(0),
                TEST_USER
            )
        );

        let removed = team_model_request(addr, "DELETE", "flash", Value::Null).await;
        assert_eq!(removed.status(), StatusCode::NO_CONTENT);
        let listed = team_models_listed(addr).await;
        assert_eq!(listed[1]["slot"], "flash");
        assert_eq!(listed[1]["state"], "not_set_up");
        assert_eq!(listed[1]["team_model"], Value::Null);

        let removed = team_model_request(addr, "DELETE", "main", Value::Null).await;
        assert_eq!(
            removed.status(),
            StatusCode::NO_CONTENT,
            "a slot without a team model stays on its default"
        );
    }

    #[tokio::test]
    async fn team_model_for_an_unknown_slot_or_connection_is_refused() {
        let state = team_model_state().await;
        let addr = serve(state.clone()).await;
        let before = state.store.list_team_models().await.unwrap();

        let response = team_model_request(
            addr,
            "PUT",
            "ghost",
            json!({ "connection": "work", "model_name": "gpt" }),
        )
        .await;
        assert_eq!(
            (response.status(), error_code(response).await),
            (StatusCode::NOT_FOUND, "model_not_found".to_string())
        );
        let response = team_model_request(addr, "DELETE", "ghost", Value::Null).await;
        assert_eq!(
            (response.status(), error_code(response).await),
            (StatusCode::NOT_FOUND, "model_not_found".to_string())
        );
        let response = team_model_request(
            addr,
            "PUT",
            "flash",
            json!({ "connection": "nowhere", "model_name": "gpt" }),
        )
        .await;
        assert_eq!(
            (response.status(), error_code(response).await),
            (StatusCode::NOT_FOUND, "connection_not_found".to_string())
        );
        assert_eq!(state.store.list_team_models().await.unwrap(), before);
    }

    #[tokio::test]
    async fn team_model_with_an_invalid_name_price_or_budget_is_refused() {
        let state = team_model_state().await;
        let addr = serve(state.clone()).await;
        let before = state.store.list_team_models().await.unwrap();
        let long_name = "m".repeat(MAX_MODEL_NAME_CHARS + 1);

        let invalid = (StatusCode::BAD_REQUEST, "team_model_invalid");
        // A negative budget does not fit the body's unsigned type.
        let not_a_budget = (StatusCode::UNPROCESSABLE_ENTITY, "invalid_json");
        for (body, (status, code)) in [
            (json!({ "model_name": "" }), invalid),
            (json!({ "model_name": "   " }), invalid),
            (json!({ "model_name": " gpt" }), invalid),
            (json!({ "model_name": "gpt\n" }), invalid),
            (json!({ "model_name": "gpt\u{7}x" }), invalid),
            (json!({ "model_name": long_name }), invalid),
            (json!({ "price_input_per_mtok": -0.1 }), invalid),
            (json!({ "price_output_per_mtok": -1.0 }), invalid),
            (json!({ "max_output_tokens": 0 }), invalid),
            (json!({ "max_output_tokens": -1 }), not_a_budget),
            (json!({ "thinking_budget_tokens": -1 }), not_a_budget),
        ] {
            let mut request = json!({ "connection": "work", "model_name": "gpt" });
            for (field, value) in body.as_object().unwrap() {
                request[field] = value.clone();
            }
            let response = team_model_request(addr, "PUT", "flash", request).await;
            assert_eq!(
                (response.status(), error_code(response).await),
                (status, code.to_string()),
                "{body:.40}"
            );
        }
        assert_eq!(state.store.list_team_models().await.unwrap(), before);
    }

    #[tokio::test]
    async fn team_model_of_a_slot_the_operator_removed_can_be_removed_with_its_connection() {
        let state = team_model_state_with(HashMap::from([(
            "main".to_string(),
            team_model_slot(Some("anthropic"), ""),
        )]))
        .await;
        let addr = serve(state.clone()).await;

        let removed = team_model_request(addr, "DELETE", "deep", Value::Null).await;
        assert_eq!(removed.status(), StatusCode::NO_CONTENT);
        let removed = connection_request(addr, "DELETE", "work", Value::Null).await;
        assert_eq!(removed.status(), StatusCode::NO_CONTENT);
        let removed = team_model_request(addr, "DELETE", "deep", Value::Null).await;
        assert_eq!(
            (removed.status(), error_code(removed).await),
            (StatusCode::NOT_FOUND, "model_not_found".to_string()),
            "with no team model left, the slot is unknown again"
        );
    }

    #[tokio::test]
    async fn team_model_writes_are_refused_for_a_member_who_is_not_an_admin() {
        let state = team_model_state().await;
        signed_in_user(
            &state.test_store.database.pool,
            "user-2",
            "team-b",
            "token-b",
        )
        .await;
        state
            .test_store
            .database
            .pool
            .get()
            .await
            .unwrap()
            .execute(
                "INSERT INTO members (team_id, user_id, role) VALUES ('team-a', 'user-2', 'member')",
                &[],
            )
            .await
            .unwrap();
        let addr = serve(state.clone()).await;
        let member = session_cookie("token-b");
        let before = state.store.list_team_models().await.unwrap();

        for (method, slot) in [("PUT", "flash"), ("DELETE", "deep")] {
            let response = reqwest::Client::new()
                .request(
                    method.parse().unwrap(),
                    format!("http://{addr}/api/v1/teams/team-a/models/{slot}"),
                )
                .header(header::COOKIE, &member)
                .json(&json!({ "connection": "work", "model_name": "gpt-member" }))
                .send()
                .await
                .unwrap();
            assert_eq!(
                (response.status(), error_code(response).await),
                (StatusCode::FORBIDDEN, "forbidden".to_string()),
                "{method}"
            );
        }
        let listed = reqwest::Client::new()
            .get(format!("http://{addr}/api/v1/teams/team-a/models"))
            .header(header::COOKIE, &member)
            .send()
            .await
            .unwrap();
        assert_eq!(listed.status(), StatusCode::OK);
        assert_eq!(state.store.list_team_models().await.unwrap(), before);
    }

    #[tokio::test]
    async fn team_model_state_is_in_each_personas_answer() {
        let state = team_model_state().await;
        let addr = serve(state.clone()).await;

        let response = client()
            .get(format!("http://{addr}/api/v1/teams/team-a/personas"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let personas: Value = response.json().await.unwrap();
        let states: Vec<(&str, &str)> = personas
            .as_array()
            .unwrap()
            .iter()
            .map(|persona| {
                (
                    persona["name"].as_str().unwrap(),
                    persona["state"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            states,
            [
                ("deep-persona", "team_model"),
                ("flash-persona", "not_set_up"),
                ("main-persona", "default"),
                ("spare-persona", "default_without_key"),
            ]
        );
    }

    #[tokio::test]
    async fn no_log_line_of_the_model_setup_routes_holds_a_key_or_a_base_url_path() {
        let logs = capture_logs();
        let marker = format!("marker-{}", uuid::Uuid::new_v4());
        let key = format!("sk-{marker}");
        let state = team_model_state().await;
        let addr = serve(state.clone()).await;

        for (base_url, status) in [
            (format!("https://1.1.1.1/{marker}"), StatusCode::OK),
            (
                format!("https://10.0.0.1/{marker}"),
                StatusCode::BAD_REQUEST,
            ),
        ] {
            let response = connection_request(
                addr,
                "PUT",
                "logged",
                json!({ "kind": "openai", "base_url": base_url, "label": "Logged", "key": key }),
            )
            .await;
            assert_eq!(response.status(), status, "{base_url}");
        }
        let response = team_model_request(
            addr,
            "PUT",
            "flash",
            json!({ "connection": "logged", "model_name": "gpt-logged" }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        for path in ["connections", "models", "personas"] {
            let response = client()
                .get(format!("http://{addr}/api/v1/teams/team-a/{path}"))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
        }
        let response = connection_request(addr, "DELETE", "logged", Value::Null).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let response = team_model_request(addr, "DELETE", "flash", Value::Null).await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let response = connection_request(addr, "DELETE", "logged", Value::Null).await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let text = logs.text();
        assert!(
            text.contains("set_connection{team_id=team-a user_id=user-1 connection=logged}"),
            "{text}"
        );
        assert!(text.contains("slot=flash"), "{text}");
        assert!(text.contains("model_url_refused"), "{text}");
        assert!(!text.contains(&marker), "{text}");
    }

    #[tokio::test]
    async fn the_mcp_servers_endpoint_lists_an_empty_store() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let client = client();
        let response = client
            .get(format!("http://{addr}/api/v1/teams/team-a/mcp/servers"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let servers: Value = response.json().await.unwrap();
        assert_eq!(servers.as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn creating_and_listing_an_mcp_server_returns_the_public_shape_without_secret_keys() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let client = client();
        let response = client
            .post(format!("http://{addr}/api/v1/teams/team-a/mcp/servers"))
            .json(&json!({
                "name": "srv",
                "url": "https://srv.example",
                "auth": "bearer",
                "bearer_token": "tok",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let created: Value = response.json().await.unwrap();
        assert_eq!(created["name"], "srv");
        assert_eq!(created["url"], "https://srv.example");
        assert_eq!(created["enabled"], true);
        assert_eq!(created["auth"], "bearer");
        assert_eq!(created["last_error"], serde_json::Value::Null);
        assert!(created.get("bearer_token").is_none());
        assert!(created.get("oauth_client_id").is_none());
        assert!(created.get("oauth_client_secret").is_none());
        assert!(created.get("oauth_access_token").is_none());
        assert!(created.get("oauth_refresh_token").is_none());

        let listed: Value = client
            .get(format!("http://{addr}/api/v1/teams/team-a/mcp/servers"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(listed.as_array().unwrap().len(), 1);
        assert_eq!(listed[0]["name"], "srv");
        assert!(listed[0].get("bearer_token").is_none());
    }

    #[tokio::test]
    async fn creating_an_oauth_mcp_server_stores_its_client_credentials() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let client = client();
        let response = client
            .post(format!("http://{addr}/api/v1/teams/team-a/mcp/servers"))
            .json(&json!({
                "name": "srv",
                "url": "https://srv.example",
                "auth": "oauth",
                "oauth_client_id": "client",
                "oauth_client_secret": "secret",
            }))
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success());

        let stored = state.store.load_mcp_server("srv").await.unwrap().unwrap();
        assert_eq!(stored.oauth_client_id.as_deref(), Some("client"));
        assert_eq!(stored.oauth_client_secret.as_deref(), Some("secret"));
    }

    #[tokio::test]
    async fn creating_a_duplicate_mcp_server_is_a_conflict() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let client = client();
        let url = format!("http://{addr}/api/v1/teams/team-a/mcp/servers");
        let body = json!({
            "name": "srv",
            "url": "https://srv.example",
            "auth": "none",
        });
        let response = client.post(&url).json(&body).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response = client.post(&url).json(&body).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let listed: Value = client.get(&url).send().await.unwrap().json().await.unwrap();
        assert_eq!(listed.as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn creating_an_mcp_server_with_a_malformed_url_is_bad_request_before_writing() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let client = client();
        let response = client
            .post(format!("http://{addr}/api/v1/teams/team-a/mcp/servers"))
            .json(&json!({
                "name": "srv",
                "url": "not a url",
                "auth": "none",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        // A non-http scheme parses but is still refused, also before writing.
        let response = client
            .post(format!("http://{addr}/api/v1/teams/team-a/mcp/servers"))
            .json(&json!({
                "name": "ftp",
                "url": "ftp://srv.example",
                "auth": "none",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let listed: Value = client
            .get(format!("http://{addr}/api/v1/teams/team-a/mcp/servers"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(listed.as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn updating_an_mcp_server_with_a_malformed_url_is_bad_request_and_leaves_the_row() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let client = client();
        let response = client
            .post(format!("http://{addr}/api/v1/teams/team-a/mcp/servers"))
            .json(&json!({
                "name": "srv",
                "url": "https://srv.example",
                "auth": "none",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response = client
            .patch(format!("http://{addr}/api/v1/teams/team-a/mcp/servers/srv"))
            .json(&json!({
                "url": "not a url",
                "auth": "none",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let listed: Value = client
            .get(format!("http://{addr}/api/v1/teams/team-a/mcp/servers"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(listed[0]["url"], "https://srv.example");
    }

    #[tokio::test]
    async fn unknown_mcp_server_update_delete_and_enabled_are_not_found() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let client = client();
        let update = client
            .patch(format!(
                "http://{addr}/api/v1/teams/team-a/mcp/servers/ghost"
            ))
            .json(&json!({
                "url": "https://ghost.example",
                "auth": "none",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(update.status(), StatusCode::NOT_FOUND);
        // An unknown name is 404 even when the body would otherwise be a 400:
        // the name check runs before the URL validation.
        let update = client
            .patch(format!(
                "http://{addr}/api/v1/teams/team-a/mcp/servers/ghost"
            ))
            .json(&json!({
                "url": "not a url",
                "auth": "none",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(update.status(), StatusCode::NOT_FOUND);
        let remove = client
            .delete(format!(
                "http://{addr}/api/v1/teams/team-a/mcp/servers/ghost"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(remove.status(), StatusCode::NOT_FOUND);
        let toggle = client
            .patch(format!(
                "http://{addr}/api/v1/teams/team-a/mcp/servers/ghost"
            ))
            .json(&json!({ "enabled": false }))
            .send()
            .await
            .unwrap();
        assert_eq!(toggle.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn the_mcp_server_enabled_toggle_round_trips() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let client = client();
        let created: Value = client
            .post(format!("http://{addr}/api/v1/teams/team-a/mcp/servers"))
            .json(&json!({
                "name": "srv",
                "url": "https://srv.example",
                "auth": "none",
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(created["enabled"], true);
        let url = format!("http://{addr}/api/v1/teams/team-a/mcp/servers/srv");
        let response = client
            .patch(&url)
            .json(&json!({ "enabled": false }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let listed: Value = client
            .get(format!("http://{addr}/api/v1/teams/team-a/mcp/servers"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(listed[0]["enabled"], false);
        assert_eq!(
            listed[0]["url"], "https://srv.example",
            "a patch that names only enabled keeps the url"
        );
        let response = client
            .patch(&url)
            .json(&json!({ "enabled": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let listed: Value = client
            .get(format!("http://{addr}/api/v1/teams/team-a/mcp/servers"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(listed[0]["enabled"], true);
    }

    async fn add_bearer_mcp_server(client: &reqwest::Client, addr: SocketAddr) {
        let response = client
            .post(format!("http://{addr}/api/v1/teams/team-a/mcp/servers"))
            .json(&json!({
                "name": "srv",
                "url": "https://srv.example",
                "auth": "bearer",
                "bearer_token": "secret",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn an_mcp_patch_naming_only_the_url_keeps_the_auth_and_enabled() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let client = client();
        add_bearer_mcp_server(&client, addr).await;
        let row: Value = client
            .patch(format!("http://{addr}/api/v1/teams/team-a/mcp/servers/srv"))
            .json(&json!({ "url": "https://other.example" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(row["url"], "https://other.example");
        assert_eq!(row["auth"], "bearer");
        assert_eq!(row["enabled"], true);
        let stored = state.store.load_mcp_server("srv").await.unwrap().unwrap();
        assert_eq!(stored.bearer_token.as_deref(), Some("secret"));
        assert!(state.mcp.for_team(&team_store(&state)).is_running("srv"));
    }

    #[tokio::test]
    async fn an_mcp_patch_naming_the_url_and_disabled_stops_the_server() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let client = client();
        add_bearer_mcp_server(&client, addr).await;
        assert!(state.mcp.for_team(&team_store(&state)).is_running("srv"));
        let row: Value = client
            .patch(format!("http://{addr}/api/v1/teams/team-a/mcp/servers/srv"))
            .json(&json!({ "url": "https://other.example", "enabled": false }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(row["url"], "https://other.example");
        assert_eq!(row["enabled"], false);
        assert!(!state.mcp.for_team(&team_store(&state)).is_running("srv"));
    }

    #[tokio::test]
    async fn an_mcp_patch_naming_no_fields_leaves_the_connection_alone() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let client = client();
        add_bearer_mcp_server(&client, addr).await;
        state.mcp.for_team(&team_store(&state)).stop("srv");
        let response = client
            .patch(format!("http://{addr}/api/v1/teams/team-a/mcp/servers/srv"))
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            !state.mcp.for_team(&team_store(&state)).is_running("srv"),
            "an empty patch does not connect the server"
        );
    }

    #[tokio::test]
    async fn a_skill_repo_patch_naming_no_fields_changes_nothing() {
        let state = test_state().await;
        state
            .store
            .insert_skill_repo("owner/acme", "github.com", None)
            .await
            .unwrap();
        let addr = serve(state.clone()).await;
        let response = client()
            .patch(format!(
                "http://{addr}/api/v1/teams/team-a/skills/repos/owner%2Facme"
            ))
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let row = state
            .store
            .get_skill_repo("owner/acme")
            .await
            .unwrap()
            .unwrap();
        assert!(row.enabled);
    }

    #[tokio::test]
    async fn updating_an_mcp_server_preserves_a_missing_bearer_token() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let client = client();
        let response = client
            .post(format!("http://{addr}/api/v1/teams/team-a/mcp/servers"))
            .json(&json!({
                "name": "srv",
                "url": "https://srv.example",
                "auth": "bearer",
                "bearer_token": "keep-me",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let updated = client
            .patch(format!("http://{addr}/api/v1/teams/team-a/mcp/servers/srv"))
            .json(&json!({
                "url": "https://srv.example/v2",
                "auth": "bearer",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(updated.status(), StatusCode::OK);
        let loaded = state.store.load_mcp_server("srv").await.unwrap().unwrap();
        assert_eq!(loaded.url, "https://srv.example/v2");
        assert_eq!(loaded.auth, McpAuth::Bearer);
        assert_eq!(loaded.bearer_token.as_deref(), Some("keep-me"));
    }

    /// The MCP credential fields a team enters.
    const MCP_CREDENTIAL_FIELDS: [&str; 3] =
        ["bearer_token", "oauth_client_id", "oauth_client_secret"];

    #[tokio::test]
    async fn adding_an_mcp_server_with_an_env_credential_is_refused_and_stores_nothing() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let client = client();
        for field in MCP_CREDENTIAL_FIELDS {
            let mut body = json!({
                "name": "srv",
                "url": "https://srv.example",
                "auth": "bearer",
            });
            body[field] = json!("env:BOSUN_MASTER_KEY");
            let response = client
                .post(format!("http://{addr}/api/v1/teams/team-a/mcp/servers"))
                .json(&body)
                .send()
                .await
                .unwrap();
            assert_eq!(
                (response.status(), error_code(response).await),
                (
                    StatusCode::BAD_REQUEST,
                    "credential_env_not_allowed".to_string()
                ),
                "{field}"
            );
        }
        assert!(state.store.list_mcp_servers().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn updating_an_mcp_server_with_an_env_credential_is_refused_and_changes_nothing() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let client = client();
        let response = client
            .post(format!("http://{addr}/api/v1/teams/team-a/mcp/servers"))
            .json(&json!({
                "name": "srv",
                "url": "https://srv.example",
                "auth": "oauth",
                "bearer_token": "token",
                "oauth_client_id": "client",
                "oauth_client_secret": "secret",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        for field in MCP_CREDENTIAL_FIELDS {
            let mut body = json!({ "url": "https://srv.example/v2" });
            body[field] = json!("env:BOSUN_MASTER_KEY");
            let response = client
                .patch(format!("http://{addr}/api/v1/teams/team-a/mcp/servers/srv"))
                .json(&body)
                .send()
                .await
                .unwrap();
            assert_eq!(
                (response.status(), error_code(response).await),
                (
                    StatusCode::BAD_REQUEST,
                    "credential_env_not_allowed".to_string()
                ),
                "{field}"
            );
        }
        let loaded = state.store.load_mcp_server("srv").await.unwrap().unwrap();
        assert_eq!(loaded.url, "https://srv.example");
        assert_eq!(loaded.bearer_token.as_deref(), Some("token"));
        assert_eq!(loaded.oauth_client_id.as_deref(), Some("client"));
        assert_eq!(loaded.oauth_client_secret.as_deref(), Some("secret"));
    }

    #[tokio::test]
    async fn updating_an_mcp_server_replaces_editable_fields_and_returns_the_public_shape() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let client = client();
        let response = client
            .post(format!("http://{addr}/api/v1/teams/team-a/mcp/servers"))
            .json(&json!({
                "name": "srv",
                "url": "https://srv.example",
                "auth": "bearer",
                "bearer_token": "old",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let updated: Value = client
            .patch(format!("http://{addr}/api/v1/teams/team-a/mcp/servers/srv"))
            .json(&json!({
                "url": "https://srv.example/v2",
                "auth": "oauth",
                "oauth_client_id": "client",
                "oauth_client_secret": "secret",
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(updated["url"], "https://srv.example/v2");
        assert_eq!(updated["auth"], "oauth");
        assert!(updated.get("oauth_client_id").is_none());
        assert!(updated.get("oauth_client_secret").is_none());
        assert!(updated.get("bearer_token").is_none());
        assert_eq!(updated["enabled"], true);
    }

    #[tokio::test]
    async fn retrying_an_unknown_mcp_server_is_not_found() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let client = client();

        let response = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/mcp/servers/ghost/retry"
            ))
            .send()
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn retrying_a_known_mcp_server_attempts_a_connection() {
        let state = test_state().await;
        // The row is written without the add route, so no task has run yet
        // and only the retry route can start one. A port nothing listens on
        // fails the attempt at once without touching the network.
        state
            .store
            .insert_mcp_server(&McpServerSecret {
                name: "srv".to_string(),
                url: "http://127.0.0.1:1/mcp".to_string(),
                enabled: true,
                auth: McpAuth::None,
                bearer_token: None,
                oauth_client_id: None,
                oauth_client_secret: None,
                oauth_access_token: None,
                oauth_refresh_token: None,
                oauth_expires_at_secs: None,
                oauth_scope: None,
                added_at_secs: 1,
                updated_at_secs: None,
                last_error: None,
            })
            .await
            .unwrap();
        let addr = serve(state.clone()).await;
        let client = client();

        let retry = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/mcp/servers/srv/retry"
            ))
            .send()
            .await
            .unwrap();

        assert_eq!(retry.status(), StatusCode::ACCEPTED);
        // The attempt runs in the server's own task, so the failure it hits
        // is what proves the route asked for one.
        wait_for("the retry to record its failure", || {
            let store = state.store.clone();
            async move {
                store
                    .get_mcp_server("srv")
                    .await
                    .unwrap()
                    .unwrap()
                    .last_error
                    .is_some()
            }
        })
        .await;
    }

    #[tokio::test]
    async fn retrying_a_disabled_mcp_server_is_bad_request() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let client = client();
        let response = client
            .post(format!("http://{addr}/api/v1/teams/team-a/mcp/servers"))
            .json(&json!({
                "name": "srv",
                "url": "http://127.0.0.1:1/mcp",
                "auth": "none",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let disabled = client
            .patch(format!("http://{addr}/api/v1/teams/team-a/mcp/servers/srv"))
            .json(&json!({ "enabled": false }))
            .send()
            .await
            .unwrap();
        assert_eq!(disabled.status(), StatusCode::OK);

        let retry = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/mcp/servers/srv/retry"
            ))
            .send()
            .await
            .unwrap();

        assert_eq!(retry.status(), StatusCode::BAD_REQUEST);
    }

    /// A stub MCP server: the modern handshake, `tool` in its list with a
    /// minute of cache, and an open change stream. Returns its URL.
    async fn mcp_stub(tool: &str) -> String {
        let tool = tool.to_string();
        stub_endpoint(
            move |request| match request.message().as_str() {
                "server/discover" => discover_ok(request),
                "tools/list" => json_ok(result_message(
                    request.id(),
                    json!({
                        "tools": [{
                            "name": tool,
                            "inputSchema": { "type": "object", "properties": {} },
                        }],
                        "ttlMs": 60_000,
                    }),
                )),
                "subscriptions/listen" => sse_ok(&[], true),
                other => panic!("unexpected method {other}"),
            },
            empty_log(),
        )
        .await
    }

    /// The store of the team `TestState` signs its user in to, for code
    /// that holds only the state.
    fn team_store(state: &AppState) -> TeamStore {
        TeamStore::for_team(
            state.directory.pool().clone(),
            &test_master_key(),
            TeamId::trusted(TEST_TEAM.to_string()).unwrap(),
        )
    }

    /// The tool names the control plane's manager holds for one server, empty
    /// while it is not connected.
    fn connected_tools(state: &AppState, name: &str) -> Vec<String> {
        state
            .mcp
            .for_team(&team_store(state))
            .servers(&[name.to_string()])
            .servers
            .first()
            .map(|(_, tools)| tools.iter().map(|tool| tool.name.clone()).collect())
            .unwrap_or_default()
    }

    /// Creates one server through the route and waits until it is connected.
    async fn create_connected_mcp_server(addr: SocketAddr, state: &Arc<AppState>, url: &str) {
        let created = client()
            .post(format!("http://{addr}/api/v1/teams/team-a/mcp/servers"))
            .json(&json!({ "name": "srv", "url": url, "auth": "none" }))
            .send()
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::OK);
        wait_for("the created server to connect", || {
            let state = state.clone();
            async move { !connected_tools(&state, "srv").is_empty() }
        })
        .await;
    }

    #[tokio::test]
    async fn adding_an_mcp_server_connects_it() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let url = mcp_stub("added").await;

        create_connected_mcp_server(addr, &state, &url).await;

        assert_eq!(connected_tools(&state, "srv"), vec!["added".to_string()]);
    }

    /// The step-up URL the manager holds for a challenged server is what the
    /// registry rows carry, which is what the pane navigates to.
    #[tokio::test]
    async fn the_mcp_server_rows_carry_the_step_up_url_the_manager_holds() {
        let state =
            test_state_with_redirect_uri(Some("https://control.example/mcp/oauth/callback")).await;
        let addr = serve(state.clone()).await;
        let (url, _refreshes) = oauth_stub(
            |request| match request.message().as_str() {
                "server/discover" => discover_ok(request),
                "tools/list" => text_status(403, "insufficient scope").with_www_authenticate(
                    "Bearer error=\"insufficient_scope\", scope=\"files.write\"",
                ),
                other => panic!("unexpected method {other}"),
            },
            empty_log(),
            Arc::new(Mutex::new("stale".to_string())),
        )
        .await;
        state
            .store
            .insert_mcp_server(&McpServerSecret {
                name: "srv".to_string(),
                url: url.clone(),
                enabled: true,
                auth: McpAuth::OAuth,
                bearer_token: None,
                oauth_client_id: Some("client".to_string()),
                oauth_client_secret: None,
                oauth_access_token: Some("stale".to_string()),
                oauth_refresh_token: Some("refresh".to_string()),
                oauth_expires_at_secs: None,
                oauth_scope: Some("files.read".to_string()),
                added_at_secs: 1,
                updated_at_secs: None,
                last_error: None,
            })
            .await
            .unwrap();

        state.mcp.for_team(&team_store(&state)).connect("srv").await;
        wait_for("the manager's step-up URL", || {
            let state = state.clone();
            async move {
                state
                    .mcp
                    .for_team(&team_store(&state))
                    .reauthorize_url("srv")
                    .await
                    .is_some()
            }
        })
        .await;

        let expected = json!(
            state
                .mcp
                .for_team(&team_store(&state))
                .reauthorize_url("srv")
                .await
                .unwrap()
        );
        let client = client();
        let listed: Value = client
            .get(format!("http://{addr}/api/v1/teams/team-a/mcp/servers"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(listed[0]["reauthorize_url"], expected);
        // An update answers with the same row shape, so the edit path in the
        // pane sees the step-up too.
        let updated: Value = client
            .patch(format!("http://{addr}/api/v1/teams/team-a/mcp/servers/srv"))
            .json(&json!({ "url": url, "auth": "oauth" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(updated["reauthorize_url"], expected);
    }

    /// The listing that drops a step-up carries no reason for it: the manager
    /// clears the row's recorded error while it answers, and the rows are read
    /// after that.
    #[tokio::test]
    async fn a_listing_that_drops_a_step_up_carries_no_step_up_reason() {
        let state =
            test_state_with_redirect_uri(Some("https://control.example/mcp/oauth/callback")).await;
        let addr = serve(state.clone()).await;
        let (url, _refreshes) = oauth_stub(
            |request| match request.message().as_str() {
                "server/discover" => discover_ok(request),
                "subscriptions/listen" => sse_ok(&[], true),
                // Only the call needs the scope, so the server keeps serving
                // its tool list and stays connected.
                "tools/call" => text_status(403, "insufficient scope").with_www_authenticate(
                    "Bearer error=\"insufficient_scope\", scope=\"files.write\"",
                ),
                "tools/list" => json_ok(result_message(
                    request.id(),
                    json!({
                        "tools": [{
                            "name": "echo",
                            "inputSchema": { "type": "object", "properties": {} },
                        }],
                        "ttlMs": 60_000,
                    }),
                )),
                other => panic!("unexpected method {other}"),
            },
            empty_log(),
            Arc::new(Mutex::new("stale".to_string())),
        )
        .await;
        state
            .store
            .insert_mcp_server(&McpServerSecret {
                name: "srv".to_string(),
                url: url.clone(),
                enabled: true,
                auth: McpAuth::OAuth,
                bearer_token: None,
                oauth_client_id: Some("client".to_string()),
                oauth_client_secret: None,
                oauth_access_token: Some("stale".to_string()),
                oauth_refresh_token: Some("refresh".to_string()),
                oauth_expires_at_secs: None,
                oauth_scope: Some("files.read".to_string()),
                added_at_secs: 1,
                updated_at_secs: None,
                last_error: None,
            })
            .await
            .unwrap();

        state.mcp.for_team(&team_store(&state)).connect("srv").await;
        wait_for("the server to connect", || {
            let state = state.clone();
            async move { !connected_tools(&state, "srv").is_empty() }
        })
        .await;

        // A call meets the challenge, which offers the operator a step-up.
        let (delta, _deltas) = mpsc::unbounded_channel();
        let _ = state
            .mcp
            .for_team(&team_store(&state))
            .call("srv".to_string(), "echo".to_string(), json!({}), delta)
            .await;
        wait_for("the server to serve its tools again", || {
            let state = state.clone();
            async move { !connected_tools(&state, "srv").is_empty() }
        })
        .await;
        let offered = state
            .mcp
            .for_team(&team_store(&state))
            .reauthorize_url("srv")
            .await
            .expect("a step-up URL");

        // The callback refuses the flow, so the offering has nothing left to
        // complete.
        let state_param = reqwest::Url::parse(&offered)
            .unwrap()
            .query_pairs()
            .find(|(key, _)| key == "state")
            .map(|(_, value)| value.to_string())
            .unwrap();
        let query = OAuthCallbackQuery {
            code: Some("stub-code".to_string()),
            state: Some(state_param),
            error: None,
            iss: Some("http://elsewhere.example".to_string()),
        };
        assert!(
            state
                .mcp_oauth
                .callback(&state.directory, &query)
                .await
                .is_err()
        );

        // The URL goes and the reason goes with it, in the response itself.
        let listed: Value = client()
            .get(format!("http://{addr}/api/v1/teams/team-a/mcp/servers"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(listed[0]["reauthorize_url"], json!(null));
        assert_eq!(listed[0]["last_error"], json!(null));
    }

    #[tokio::test]
    async fn disabling_an_mcp_server_stops_it_and_enabling_it_connects_again() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let url = mcp_stub("served").await;
        create_connected_mcp_server(addr, &state, &url).await;
        let client = client();
        let enabled_url = format!("http://{addr}/api/v1/teams/team-a/mcp/servers/srv");

        let disabled = client
            .patch(&enabled_url)
            .json(&json!({ "enabled": false }))
            .send()
            .await
            .unwrap();
        assert_eq!(disabled.status(), StatusCode::OK);

        // The route stops the server before it answers, so it is unavailable
        // to every session from here.
        let availability = state
            .mcp
            .for_team(&team_store(&state))
            .servers(&["srv".to_string()]);
        assert!(availability.servers.is_empty());
        assert_eq!(availability.unavailable, vec!["srv".to_string()]);

        let enabled = client
            .patch(&enabled_url)
            .json(&json!({ "enabled": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(enabled.status(), StatusCode::OK);

        wait_for("the re-enabled server to connect", || {
            let state = state.clone();
            async move { !connected_tools(&state, "srv").is_empty() }
        })
        .await;
        assert_eq!(connected_tools(&state, "srv"), vec!["served".to_string()]);
    }

    #[tokio::test]
    async fn deleting_an_mcp_server_stops_it() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let url = mcp_stub("served").await;
        create_connected_mcp_server(addr, &state, &url).await;

        let deleted = client()
            .delete(format!("http://{addr}/api/v1/teams/team-a/mcp/servers/srv"))
            .send()
            .await
            .unwrap();
        assert_eq!(deleted.status(), StatusCode::NO_CONTENT);

        // A deleted server keeps no connection behind.
        let availability = state
            .mcp
            .for_team(&team_store(&state))
            .servers(&["srv".to_string()]);
        assert!(availability.servers.is_empty());
        assert_eq!(availability.unavailable, vec!["srv".to_string()]);
    }

    #[tokio::test]
    async fn updating_an_mcp_server_reconnects_it() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let url = mcp_stub("before").await;
        create_connected_mcp_server(addr, &state, &url).await;
        assert_eq!(connected_tools(&state, "srv"), vec!["before".to_string()]);

        // The edited URL serves a different tool, so a connection that was
        // not rebuilt still reports the old one.
        let moved_url = mcp_stub("after").await;
        let updated = client()
            .patch(format!("http://{addr}/api/v1/teams/team-a/mcp/servers/srv"))
            .json(&json!({ "url": moved_url, "auth": "none" }))
            .send()
            .await
            .unwrap();
        assert_eq!(updated.status(), StatusCode::OK);

        wait_for("the edited server to reconnect", || {
            let state = state.clone();
            async move { connected_tools(&state, "srv") == vec!["after".to_string()] }
        })
        .await;
    }

    #[tokio::test]
    async fn authorizing_a_non_oauth_server_is_bad_request() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let client = client();
        let response = client
            .post(format!("http://{addr}/api/v1/teams/team-a/mcp/servers"))
            .json(&json!({
                "name": "srv",
                "url": "https://srv.example",
                "auth": "none",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let authorize = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/mcp/servers/srv/authorize"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(authorize.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn authorizing_an_unknown_server_is_not_found() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let client = client();
        let response = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/mcp/servers/ghost/authorize"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn authorizing_without_a_redirect_uri_is_bad_request() {
        let state = test_state().await;
        state
            .store
            .insert_mcp_server(&McpServerSecret {
                name: "srv".to_string(),
                url: "https://srv.example".to_string(),
                enabled: true,
                auth: McpAuth::OAuth,
                bearer_token: None,
                oauth_client_id: Some("client".to_string()),
                oauth_client_secret: None,
                oauth_access_token: None,
                oauth_refresh_token: None,
                oauth_expires_at_secs: None,
                oauth_scope: None,
                added_at_secs: 1,
                updated_at_secs: None,
                last_error: None,
            })
            .await
            .unwrap();
        let addr = serve(state.clone()).await;
        let client = client();
        let response = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/mcp/servers/srv/authorize"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn the_oauth_callback_is_served_at_the_configured_path_and_rejects_an_unknown_state() {
        // The callback success path is covered against the context directly in
        // mcp_oauth.rs; here the route layer only confirms the callback is
        // served at the configured path and rejects a state it never issued.
        let state = test_state_with_redirect_uri(Some("http://127.0.0.1:8090/hooks/oauth")).await;
        let addr = serve(state.clone()).await;
        let client = client();
        // No pending flow: the callback must fail cleanly rather than panic.
        let callback = client
            .get(format!("http://{addr}/hooks/oauth?code=x&state=missing"))
            .send()
            .await
            .unwrap();
        assert_eq!(callback.status(), StatusCode::BAD_REQUEST);
        // The path the URI does not name is the front end's.
        let elsewhere = client
            .get(format!(
                "http://{addr}/mcp/oauth/callback?code=x&state=missing"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(elsewhere.status(), StatusCode::OK);
        assert_eq!(
            elsewhere.headers()[header::CACHE_CONTROL],
            "no-store",
            "the front end's page"
        );
    }

    #[tokio::test]
    async fn a_completed_oauth_callback_sends_the_browser_to_setup_of_its_team() {
        let (stub, issuer, ..) = crate::mcp_oauth::tests::oauth_stub().await;
        let state = test_state_with_redirect_uri(Some("http://127.0.0.1:8090/hooks/oauth")).await;
        state
            .store
            .insert_mcp_server(&crate::mcp_oauth::tests::test_server(&format!(
                "http://{stub}/mcp"
            )))
            .await
            .unwrap();
        let addr = serve(state.clone()).await;
        let client = client_builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();

        let authorization: Value = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/mcp/servers/srv/authorize"
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let authorize_url =
            reqwest::Url::parse(authorization["authorize_url"].as_str().unwrap()).unwrap();
        let flow = authorize_url
            .query_pairs()
            .find(|(key, _)| key == "state")
            .map(|(_, value)| value.to_string())
            .unwrap();
        let callback = client
            .get(format!("http://{addr}/hooks/oauth"))
            .query(&[("code", "stub-code"), ("state", &flow), ("iss", &issuer)])
            .send()
            .await
            .unwrap();

        assert_eq!(callback.status(), StatusCode::SEE_OTHER);
        // Back to Setup of the team the flow was started for.
        assert_eq!(callback.headers()[header::LOCATION], "/t/team-a/setup");
        let stored = state.store.load_mcp_server("srv").await.unwrap().unwrap();
        assert!(stored.oauth_access_token.is_some());
    }

    #[tokio::test]
    async fn an_oauth_callback_from_someone_outside_the_flows_team_stores_nothing_and_uses_up_the_state()
     {
        let (stub, issuer, ..) = crate::mcp_oauth::tests::oauth_stub().await;
        let state = test_state_with_redirect_uri(Some("http://127.0.0.1:8090/hooks/oauth")).await;
        signed_in_user(
            &state.test_store.database.pool,
            "user-2",
            "team-b",
            "token-b",
        )
        .await;
        state
            .store
            .insert_mcp_server(&crate::mcp_oauth::tests::test_server(&format!(
                "http://{stub}/mcp"
            )))
            .await
            .unwrap();
        let addr = serve(state.clone()).await;
        let other_user = session_cookie("token-b");

        for (cookie, refused) in [
            (None, (StatusCode::UNAUTHORIZED, "unauthenticated")),
            (
                Some(other_user.as_str()),
                (StatusCode::NOT_FOUND, "team_not_found"),
            ),
        ] {
            let authorization: Value = client()
                .post(format!(
                    "http://{addr}/api/v1/teams/team-a/mcp/servers/srv/authorize"
                ))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            let authorize_url =
                reqwest::Url::parse(authorization["authorize_url"].as_str().unwrap()).unwrap();
            let flow = authorize_url
                .query_pairs()
                .find(|(key, _)| key == "state")
                .map(|(_, value)| value.to_string())
                .unwrap();
            let query = [("code", "stub-code"), ("state", &flow), ("iss", &issuer)];

            let mut callback = reqwest::Client::new()
                .get(format!("http://{addr}/hooks/oauth"))
                .query(&query);
            if let Some(cookie) = cookie {
                callback = callback.header(header::COOKIE, cookie);
            }
            let response = callback.send().await.unwrap();
            assert_eq!(
                (response.status(), error_code(response).await),
                (refused.0, refused.1.to_string()),
                "{cookie:?}"
            );
            let stored = state.store.load_mcp_server("srv").await.unwrap().unwrap();
            assert_eq!(stored.oauth_access_token, None, "{cookie:?}");

            let member = client()
                .get(format!("http://{addr}/hooks/oauth"))
                .query(&query)
                .send()
                .await
                .unwrap();
            assert_eq!(
                member.status(),
                StatusCode::BAD_REQUEST,
                "the refused callback used up the state"
            );
        }
    }

    #[tokio::test]
    async fn a_colliding_oauth_redirect_uri_leaves_the_router_working() {
        // A bare origin resolves to "/", which is reserved, so the callback is
        // not registered there and the router still builds.
        let state = test_state_with_redirect_uri(Some("http://127.0.0.1:8090")).await;
        let addr = serve(state.clone()).await;
        let client = client();

        let root = client.get(format!("http://{addr}/")).send().await.unwrap();
        assert_eq!(root.status(), StatusCode::OK);
        assert_eq!(root.headers()[header::CACHE_CONTROL], "no-store");
        let sessions = client
            .get(format!("http://{addr}/api/v1/teams/team-a/sessions"))
            .send()
            .await
            .unwrap();
        assert_eq!(sessions.status(), StatusCode::OK);
        // The colliding callback was not registered.
        let callback = client
            .get(format!(
                "http://{addr}/api/v1/teams/team-a/mcp/oauth/callback"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(callback.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn oauth_callback_path_rejects_served_paths_and_accepts_a_free_one() {
        for redirect_uri in [
            "http://127.0.0.1:8090/",
            "http://127.0.0.1:8090",
            "http://127.0.0.1:8090/api/v1/teams/team-a/sessions",
            "http://127.0.0.1:8090/api/v1/teams/team-a/sessions/abc/crew",
            "http://127.0.0.1:8090/api/v1/teams/team-a/mcp/servers",
            "http://127.0.0.1:8090/api/v1/teams/team-a/push/subscriptions",
            "http://127.0.0.1:8090/api/v2/anything",
            "http://127.0.0.1:8090/node/v1/poll",
            "http://127.0.0.1:8090/node/v1/tunnel/n1",
            "http://127.0.0.1:8090/api",
            "http://127.0.0.1:8090/node",
            // The front end's files and client-side routes.
            "http://127.0.0.1:8090/assets/oauth/callback",
            "http://127.0.0.1:8090/index.html",
            "http://127.0.0.1:8090/work",
            "http://127.0.0.1:8090/setup/oauth",
            // A path the router cannot register at all: a missing scheme
            // leaves a path with no leading slash.
            "localhost:8090/mcp/oauth/callback",
            // A segment in axum's parameter syntax.
            "http://127.0.0.1:8090/:callback",
        ] {
            assert!(
                oauth_callback_path(redirect_uri).is_err(),
                "{redirect_uri} should be rejected"
            );
        }
        assert_eq!(
            oauth_callback_path("http://127.0.0.1:8090/mcp/oauth/callback").unwrap(),
            "/mcp/oauth/callback"
        );
        // The URL parser percent-encodes braces, so a brace path is a plain
        // literal path, not axum parameter syntax.
        assert_eq!(
            oauth_callback_path("http://127.0.0.1:8090/oauth/{code").unwrap(),
            "/oauth/%7Bcode"
        );
    }

    #[tokio::test]
    async fn an_env_var_github_token_reaches_fetches_as_a_bearer_token() {
        let var = "BOSUN_TEST_GITHUB_TOKEN";
        unsafe {
            std::env::set_var(var, "a-secret-token");
        }
        // With a token the file fetch goes through the API contents endpoint
        // instead of the public raw host.
        let routes = Arc::new(Mutex::new(HashMap::from([
            (
                "/repos/owner/acme/commits/main".to_string(),
                ok_owned(commit_json("sha1234")),
            ),
            (
                "/repos/owner/acme/git/trees/sha1234".to_string(),
                ok_owned(tree_json(
                    false,
                    vec![
                        tree_dir("skills"),
                        tree_dir("skills/alpha"),
                        tree_blob("skills/alpha/SKILL.md", 40),
                    ],
                )),
            ),
            (
                "/repos/owner/acme/contents/skills/alpha/SKILL.md".to_string(),
                ok("---\ndescription: Does alpha\n---\n\nDo alpha things.\n"),
            ),
        ])));
        let hits = Arc::new(Mutex::new(Vec::<StubHit>::new()));
        let stub = github_stub(routes, hits.clone()).await;
        let resolved = bosun_common::config::resolve_secret_value(&format!("env:{var}")).unwrap();
        let state = state_with_github(client_at(stub, Some(resolved))).await;
        let addr = serve(state.clone()).await;
        let client = client();
        let response = client
            .post(format!("http://{addr}/api/v1/teams/team-a/skills/repos"))
            .json(&json!({ "repo": "owner/acme", "ref": "main" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.json::<Value>().await.unwrap()["package_count"], 1);
        // Every request carried the resolved token.
        let requested: Vec<String> = hits
            .lock()
            .unwrap()
            .iter()
            .map(|hit| hit.path.clone())
            .collect();
        let recorded = hits.lock().unwrap();
        assert!(
            recorded.iter().all(|hit| hit.bearer),
            "every fetch request must carry the token: {requested:?}"
        );
        assert!(
            recorded
                .iter()
                .any(|hit| hit.path == "/repos/owner/acme/contents/skills/alpha/SKILL.md"),
            "a token-backed fetch reads files through the contents endpoint"
        );
        unsafe {
            std::env::remove_var(var);
        }
    }

    /// Starts [`fake_node`] as `name` and waits until the control plane
    /// takes it as up. Returns the commands the node receives.
    async fn start_fake_node(
        state: &Arc<AppState>,
        addr: SocketAddr,
        name: &'static str,
    ) -> Arc<Mutex<Vec<NodeCommand>>> {
        start_fake_node_in(state, addr, TEST_TEAM, name).await
    }

    /// [`start_fake_node`] for a node enrolled in `team`.
    async fn start_fake_node_in(
        state: &Arc<AppState>,
        addr: SocketAddr,
        team: &'static str,
        name: &'static str,
    ) -> Arc<Mutex<Vec<NodeCommand>>> {
        let seen: Arc<Mutex<Vec<NodeCommand>>> = Arc::new(Mutex::new(Vec::new()));
        fake_node_in(
            state,
            addr,
            team,
            name,
            seen.clone(),
            Arc::new(|| Box::pin(async {})),
        );
        let team_id = TeamId::trusted(team.to_string()).unwrap();
        wait_for("the fake node to register", || {
            let state = state.clone();
            let team_id = team_id.clone();
            async move {
                state
                    .registry
                    .node(&team_id, name, SystemTime::now())
                    .is_some()
            }
        })
        .await;
        seen
    }

    #[tokio::test]
    async fn creating_a_session_on_a_directory_opens_it_on_the_node_and_starts_the_loop() {
        let state = state_with_personas(&["test"], &[("coder", "test")], Some("coder")).await;
        let addr = serve(state.clone()).await;
        let seen = start_fake_node(&state, addr, "node-1").await;

        let response = client()
            .post(format!("http://{addr}/api/v1/teams/team-a/sessions"))
            .json(&json!({
                "node": "node-1",
                "source": { "dir": { "path": "/work/repo" } },
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let session: Session = response.json().await.unwrap();
        assert_eq!(session.node, "node-1");
        assert_eq!(session.dir, "/work/repo");
        assert_eq!(session.persona.as_deref(), Some("coder"));
        assert_eq!(session.parent_id, None);
        assert_eq!(session.state, SessionState::WaitingForInput);
        let commands = seen.lock().unwrap().clone();
        assert!(
            matches!(
                commands.as_slice(),
                [NodeCommand::Dev { dir, session_id, .. }]
                    if dir == std::path::Path::new("/work/repo") && *session_id == session.id
            ),
            "{commands:?}"
        );
    }

    #[tokio::test]
    async fn no_log_line_holds_the_prompt_a_message_a_tool_output_or_a_model_reply() {
        let logs = capture_logs();
        let marker = format!("marker-{}", uuid::Uuid::new_v4());
        let scripts = Arc::new(Mutex::new(VecDeque::from(vec![
            vec![tool_call_fragment(
                "call-1",
                "file_read",
                &json!({ "path": format!("{marker}.txt") }).to_string(),
            )],
            vec![text_chunk(&format!("the file says {marker}"))],
            vec![text_chunk(&format!("again {marker}"))],
        ])));
        let (state, requests, _) = state_with_provider(scripts).await;
        let addr = serve(state.clone()).await;
        start_fake_node(&state, addr, "node-1").await;
        let token = enrol_test_node(state.directory.pool(), TEST_TEAM, "node-1").await;
        answering_node_tunnel_with(
            addr,
            "node-1",
            &token,
            json!({ "content": format!("output {marker}") }),
        )
        .await;
        wait_for("the node's tunnel to register", || async {
            state.tunnels.has_tunnel(&state.team, "node-1")
        })
        .await;
        let client = client();

        let response = client
            .post(format!("http://{addr}/api/v1/teams/team-a/sessions"))
            .json(&json!({
                "node": "node-1",
                "source": { "dir": { "path": "/work/repo" } },
                "prompt": format!("read the file {marker}"),
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let session: Session = response.json().await.unwrap();
        let waits_after = |calls: usize| {
            let store = state.store.clone();
            let requests = requests.clone();
            let id = session.id.clone();
            move || {
                let store = store.clone();
                let requests = requests.clone();
                let id = id.clone();
                async move {
                    requests.load(Ordering::Relaxed) == calls
                        && store.get_session(&id).await.unwrap().unwrap().state
                            == SessionState::WaitingForInput
                }
            }
        };
        wait_for("the tool call and the answer", waits_after(2)).await;
        let response = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/{}/messages",
                session.id
            ))
            .json(&json!({ "content": format!("say it again {marker}") }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        wait_for("the second answer", waits_after(3)).await;

        let thread = thread_texts(&state.store.messages(&session.id, true).await.unwrap());
        assert!(
            thread.iter().filter(|text| text.contains(&marker)).count() >= 4,
            "the marker went through the session: {thread:?}"
        );
        let output = state
            .store
            .tool_calls(&session.id)
            .await
            .unwrap()
            .into_iter()
            .find(|call| call.call_id == "call-1")
            .and_then(|call| call.result)
            .expect("the tool call recorded a result");
        assert_eq!(output["content"], format!("output {marker}"));
        let text = logs.text();
        assert!(
            text.contains("create_session{team_id=team-a user_id=user-1}"),
            "the handler span records the caller's ids: {text}"
        );
        assert!(
            text.contains(&format!(
                "agent_loop{{team_id=team-a session_id={}}}",
                session.id
            )),
            "the loop span records the team and the session: {text}"
        );
        assert!(!text.contains(&marker), "a log line holds content: {text}");
    }

    #[tokio::test]
    async fn creating_a_session_from_a_clone_clones_on_the_node_and_runs_the_prompt() {
        let state = state_with_personas(&["test"], &[("coder", "test")], Some("coder")).await;
        let addr = serve(state.clone()).await;
        let seen = start_fake_node(&state, addr, "node-1").await;

        let response = client()
            .post(format!("http://{addr}/api/v1/teams/team-a/sessions"))
            .json(&json!({
                "node": "node-1",
                "source": { "clone": { "repo_url": "https://example.com/repo", "ref": "main" } },
                "prompt": "fix the bug",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let session: Session = response.json().await.unwrap();
        assert_eq!(
            session.repo_url.as_deref(),
            Some("https://example.com/repo")
        );
        assert_eq!(session.git_ref.as_deref(), Some("main"));
        assert_eq!(session.dir, format!("/work/{}", session.id));
        assert_eq!(session.prompt.as_deref(), Some("fix the bug"));
        let commands = seen.lock().unwrap().clone();
        assert!(
            matches!(
                commands.as_slice(),
                [NodeCommand::Clone { repo_url, git_ref, .. }]
                    if repo_url == "https://example.com/repo" && git_ref.as_deref() == Some("main")
            ),
            "{commands:?}"
        );
        let thread = state.store.messages(&session.id, true).await.unwrap();
        assert_eq!(thread_texts(&thread)[0], "fix the bug");
    }

    #[tokio::test]
    async fn creating_a_session_on_a_node_that_is_not_up_writes_nothing() {
        let state = state_with_personas(&["test"], &[("coder", "test")], Some("coder")).await;
        enrol_test_node(state.directory.pool(), TEST_TEAM, "node-1").await;
        let addr = serve(state.clone()).await;

        let response = client()
            .post(format!("http://{addr}/api/v1/teams/team-a/sessions"))
            .json(&json!({
                "node": "node-1",
                "source": { "dir": { "path": "/work/repo" } },
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!state.commands.pending(&state.team, "node-1"));
        assert!(state.store.list_sessions().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_session_without_a_node_runs_on_the_up_node_with_the_fewest_sessions() {
        let state = state_with_personas(&["test"], &[("coder", "test")], Some("coder")).await;
        for (id, node) in [("a-1", "node-a"), ("a-2", "node-a")] {
            let mut busy = session(id);
            busy.node = node.into();
            state.store.create_session(&busy, TEST_USER).await.unwrap();
        }
        let mut stopped = session("b-stopped");
        stopped.node = "node-b".into();
        stopped.state = SessionState::Stopped;
        state
            .store
            .create_session(&stopped, TEST_USER)
            .await
            .unwrap();
        let addr = serve(state.clone()).await;
        let seen_a = start_fake_node(&state, addr, "node-a").await;
        let seen_b = start_fake_node(&state, addr, "node-b").await;

        let response = client()
            .post(format!("http://{addr}/api/v1/teams/team-a/sessions"))
            .json(&json!({
                "source": { "clone": { "repo_url": "https://example.com/repo" } },
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let session: Session = response.json().await.unwrap();
        assert_eq!(session.node, "node-b");
        assert!(seen_a.lock().unwrap().is_empty());
        assert_eq!(seen_b.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_session_without_a_node_fails_when_no_node_is_up() {
        let state = state_with_personas(&["test"], &[("coder", "test")], Some("coder")).await;
        let addr = serve(state.clone()).await;

        let response = client()
            .post(format!("http://{addr}/api/v1/teams/team-a/sessions"))
            .json(&json!({
                "source": { "clone": { "repo_url": "https://example.com/repo" } },
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(error_code(response).await, "no_node_available");
        assert!(state.store.list_sessions().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_folder_session_without_a_node_is_refused() {
        let state = state_with_personas(&["test"], &[("coder", "test")], Some("coder")).await;
        let addr = serve(state.clone()).await;
        let _seen = start_fake_node(&state, addr, "node-1").await;

        let response = client()
            .post(format!("http://{addr}/api/v1/teams/team-a/sessions"))
            .json(&json!({
                "source": { "dir": { "path": "/work/repo" } },
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(error_code(response).await, "folder_needs_node");
        assert!(!state.commands.pending(&state.team, "node-1"));
        assert!(state.store.list_sessions().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn creating_a_session_with_an_enabled_mcp_server_stores_its_name() {
        let state = state_with_personas(&["test"], &[("coder", "test")], Some("coder")).await;
        state
            .store
            .insert_mcp_server(&McpServerSecret {
                name: "srv".into(),
                url: "https://srv.example".into(),
                enabled: true,
                auth: McpAuth::None,
                bearer_token: None,
                oauth_client_id: None,
                oauth_client_secret: None,
                oauth_access_token: None,
                oauth_refresh_token: None,
                oauth_expires_at_secs: None,
                oauth_scope: None,
                added_at_secs: 1_700_000_000,
                updated_at_secs: None,
                last_error: None,
            })
            .await
            .unwrap();
        let addr = serve(state.clone()).await;
        start_fake_node(&state, addr, "node-1").await;
        let client = client();
        let response = client
            .post(format!("http://{addr}/api/v1/teams/team-a/sessions"))
            .json(&json!({
                "node": "node-1",
                "source": { "dir": { "path": "/tmp/x" } },
                "persona": "coder",
                "mcp_servers": ["srv"],
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let session: Session = response.json().await.unwrap();
        assert_eq!(session.mcp_servers, "srv");
        let stored = state.store.get_session(&session.id).await.unwrap().unwrap();
        assert_eq!(stored.mcp_servers, "srv");
    }

    #[tokio::test]
    async fn creating_a_session_with_no_mcp_servers_stores_an_empty_selection() {
        let state = state_with_personas(&["test"], &[("coder", "test")], Some("coder")).await;
        let addr = serve(state.clone()).await;
        start_fake_node(&state, addr, "node-1").await;
        let client = client();
        let response = client
            .post(format!("http://{addr}/api/v1/teams/team-a/sessions"))
            .json(&json!({
                "node": "node-1",
                "source": { "dir": { "path": "/tmp/x" } },
                "persona": "coder",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let session: Session = response.json().await.unwrap();
        assert_eq!(session.mcp_servers, "");
        let stored = state.store.get_session(&session.id).await.unwrap().unwrap();
        assert_eq!(stored.mcp_servers, "");
    }

    #[tokio::test]
    async fn creating_a_session_with_an_unknown_mcp_server_is_bad_request() {
        let state = state_with_personas(&["test"], &[("coder", "test")], Some("coder")).await;
        enrol_test_node(state.directory.pool(), TEST_TEAM, "node-1").await;
        state.registry.upsert(
            &state.team,
            "node-1",
            "0.5.5",
            UpdateStatus::default(),
            SystemTime::now(),
        );
        let addr = serve(state.clone()).await;
        let client = client();
        let response = client
            .post(format!("http://{addr}/api/v1/teams/team-a/sessions"))
            .json(&json!({
                "node": "node-1",
                "source": { "dir": { "path": "/tmp/x" } },
                "persona": "coder",
                "mcp_servers": ["ghost"],
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn creating_a_session_with_a_disabled_mcp_server_is_bad_request() {
        let state = state_with_personas(&["test"], &[("coder", "test")], Some("coder")).await;
        enrol_test_node(state.directory.pool(), TEST_TEAM, "node-1").await;
        state
            .store
            .insert_mcp_server(&McpServerSecret {
                name: "srv".into(),
                url: "https://srv.example".into(),
                enabled: false,
                auth: McpAuth::None,
                bearer_token: None,
                oauth_client_id: None,
                oauth_client_secret: None,
                oauth_access_token: None,
                oauth_refresh_token: None,
                oauth_expires_at_secs: None,
                oauth_scope: None,
                added_at_secs: 1_700_000_000,
                updated_at_secs: None,
                last_error: None,
            })
            .await
            .unwrap();
        state.registry.upsert(
            &state.team,
            "node-1",
            "0.5.5",
            UpdateStatus::default(),
            SystemTime::now(),
        );
        let addr = serve(state.clone()).await;
        let client = client();
        let response = client
            .post(format!("http://{addr}/api/v1/teams/team-a/sessions"))
            .json(&json!({
                "node": "node-1",
                "source": { "dir": { "path": "/tmp/x" } },
                "persona": "coder",
                "mcp_servers": ["srv"],
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn resolve_mcp_servers_trims_deduplicates_and_preserves_order() {
        let state = test_state().await;
        for (name, enabled) in [("srv-a", true), ("srv-b", true)] {
            state
                .store
                .insert_mcp_server(&McpServerSecret {
                    name: name.into(),
                    url: format!("https://{name}.example"),
                    enabled,
                    auth: McpAuth::None,
                    bearer_token: None,
                    oauth_client_id: None,
                    oauth_client_secret: None,
                    oauth_access_token: None,
                    oauth_refresh_token: None,
                    oauth_expires_at_secs: None,
                    oauth_scope: None,
                    added_at_secs: 1_700_000_000,
                    updated_at_secs: None,
                    last_error: None,
                })
                .await
                .unwrap();
        }
        let resolved = resolve_mcp_servers(
            &state.store,
            &[
                " srv-b ".to_string(),
                "".to_string(),
                "srv-a".to_string(),
                "srv-b".to_string(),
            ],
        )
        .await
        .unwrap();
        assert_eq!(resolved, "srv-b,srv-a");
    }

    #[tokio::test]
    async fn a_browser_subscribes_to_push_with_the_served_key_and_unsubscribes() {
        use base64::Engine as _;
        let b64 = |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let client = client();

        let key: Value = client
            .get(format!("http://{addr}/api/v1/push/key"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let again: Value = client
            .get(format!("http://{addr}/api/v1/push/key"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(key, again, "every browser subscribes with the one key");
        assert_eq!(key["public_key"].as_str().unwrap().len(), 87, "65 bytes");

        let subscription = json!({
            "endpoint": "https://push.example/send/abc",
            "expirationTime": null,
            "keys": { "p256dh": b64(&[[4u8].as_slice(), &[9u8; 64]].concat()), "auth": b64(&[1u8; 16]) },
        });
        let added = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/push/subscriptions"
            ))
            .header("Origin", "https://pane.example")
            .json(&subscription)
            .send()
            .await
            .unwrap();
        assert_eq!(added.status(), StatusCode::NO_CONTENT);
        let stored = state.store.push_subscriptions().await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].subscription.origin, "https://pane.example");

        let mut plain = subscription.clone();
        plain["endpoint"] = json!("http://push.example/send/abc");
        let refused = client
            .post(format!(
                "http://{addr}/api/v1/teams/team-a/push/subscriptions"
            ))
            .json(&plain)
            .send()
            .await
            .unwrap();
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);

        let removed = client
            .delete(format!(
                "http://{addr}/api/v1/teams/team-a/push/subscriptions"
            ))
            .json(&json!({ "endpoint": "https://push.example/send/abc" }))
            .send()
            .await
            .unwrap();
        assert_eq!(removed.status(), StatusCode::NO_CONTENT);
        assert!(state.store.push_subscriptions().await.unwrap().is_empty());
    }

    /// Makes `user_id` a member of `TEST_TEAM` as well as of a personal team
    /// of its own, signed in with `token`.
    async fn second_member_of_the_test_team(state: &TestState, user_id: &str, token: &str) {
        let pool = &state.test_store.database.pool;
        signed_in_user(pool, user_id, &format!("{user_id}-team"), token).await;
        pool.get()
            .await
            .unwrap()
            .execute(
                "INSERT INTO members (team_id, user_id, role) VALUES ($1, $2, 'member')",
                &[&TEST_TEAM, &user_id],
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn one_member_cannot_remove_another_members_push_subscription() {
        let state = test_state().await;
        second_member_of_the_test_team(&state, "user-2", "token-2").await;
        let addr = serve(state.clone()).await;
        use base64::Engine as _;
        let url = format!("http://{addr}/api/v1/teams/team-a/push/subscriptions");
        let b64 = |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
        let added = client()
            .post(&url)
            .header("Origin", "https://pane.example")
            .json(&json!({
                "endpoint": "https://push.example/send/abc",
                "keys": { "p256dh": b64(&[[4u8].as_slice(), &[9u8; 64]].concat()), "auth": b64(&[1u8; 16]) },
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(added.status(), StatusCode::NO_CONTENT);
        let endpoint = json!({ "endpoint": "https://push.example/send/abc" });

        let other = reqwest::Client::new()
            .delete(&url)
            .header(header::COOKIE, session_cookie("token-2"))
            .json(&endpoint)
            .send()
            .await
            .unwrap();
        assert_eq!(other.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            state.store.push_subscriptions().await.unwrap().len(),
            1,
            "another member's removal leaves the subscription"
        );

        let own = client().delete(&url).json(&endpoint).send().await.unwrap();
        assert_eq!(own.status(), StatusCode::NO_CONTENT);
        assert!(state.store.push_subscriptions().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn two_members_of_one_team_keep_separate_reader_times() {
        let state = test_state().await;
        second_member_of_the_test_team(&state, "user-2", "token-2").await;
        let addr = serve(state.clone()).await;
        let reader = format!("http://{addr}/api/v1/teams/team-a/reader");
        let since = |cookie: String| {
            let url = format!("{reader}/since");
            async move {
                reqwest::Client::new()
                    .get(url)
                    .header(header::COOKIE, cookie)
                    .send()
                    .await
                    .unwrap()
                    .json::<Value>()
                    .await
                    .unwrap()["seen_at_ms"]
                    .clone()
            }
        };

        let seen = client()
            .put(&reader)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()["seen_at_ms"]
            .clone();
        assert!(seen.is_u64(), "{seen}");
        assert_eq!(since(session_cookie(TEST_SESSION_TOKEN)).await, seen);
        assert_eq!(
            since(session_cookie("token-2")).await,
            Value::Null,
            "the other member has never left the Work list"
        );
    }

    #[tokio::test]
    async fn the_project_map_routes_are_gone() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let client = client();
        for path in [
            "/api/v1/projects",
            "/api/v1/projects/p1",
            "/api/v1/projects/p1/events",
        ] {
            let response = client
                .get(format!("http://{addr}{path}"))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
            assert_eq!(error_code(response).await, "not_found", "{path}");
        }
    }

    /// One of each `ApiError` variant.
    async fn one_of_each_api_error() -> Vec<ApiError> {
        use axum::extract::FromRequest;
        use axum::extract::FromRequestParts;

        let id = || "s1".to_string();
        let json = Json::<Value>::from_request(HttpRequest::new(Body::empty()), &())
            .await
            .err()
            .unwrap();
        let (mut parts, ()) = HttpRequest::new(()).into_parts();
        let path = axum::extract::Path::<String>::from_request_parts(&mut parts, &())
            .await
            .err()
            .unwrap();
        let query =
            axum::extract::Query::<HashMap<String, i64>>::try_from_uri(&"/?n=x".parse().unwrap())
                .err()
                .unwrap();
        vec![
            ApiError::NodeNotUp { node: id() },
            ApiError::NodePredatesAutoUpdate { node: id() },
            ApiError::NodeRejected {
                node: id(),
                detail: id(),
            },
            ApiError::NodeUnreachable { node: id() },
            ApiError::SessionNotFound { id: id() },
            ApiError::ChildIsWatchOnly { id: id() },
            ApiError::ChildNotForkable { id: id() },
            ApiError::ForkModelNotConfigured {
                id: id(),
                model: id(),
            },
            ApiError::NotForkable {
                id: id(),
                state: id(),
            },
            ApiError::NoRepositoryToFork { id: id() },
            ApiError::NoPersona,
            ApiError::SessionRunning { id: id() },
            ApiError::SessionCreating { id: id() },
            ApiError::QuestionPending { id: id() },
            ApiError::NoQuestionOnScreen { id: id() },
            ApiError::MessageEmpty,
            ApiError::DecisionNotFound { id: 1 },
            ApiError::DecisionStateInvalid {
                id: 1,
                from: DecisionState::Changed,
                to: DecisionState::Kept,
            },
            ApiError::DecisionChanged { id: 1 },
            ApiError::ChatModelNotConfigured { id: 1, model: id() },
            ApiError::AnswersIncomplete { question: 1 },
            ApiError::AnswersInvalid(InvalidAnswers::UnknownQuestion { question: 2 }),
            ApiError::PersonaNotFound { persona: id() },
            ApiError::PersonaModelNotFound {
                persona: id(),
                model: id(),
            },
            ApiError::RepoAlreadyExists { repo: id() },
            ApiError::RepoNotFound { repo: id() },
            ApiError::McpServerNameRequired,
            ApiError::McpServerAlreadyExists { name: id() },
            ApiError::McpServerNotFound { name: id() },
            ApiError::McpServerUnavailable { name: id() },
            ApiError::McpServerNotOAuth { name: id() },
            ApiError::McpOAuth(McpOAuthError::StateMismatch),
            ApiError::McpServerUrlInvalid,
            ApiError::CredentialEnvNotAllowed {
                field: "bearer_token",
            },
            ApiError::SecretNameInvalid { name: id() },
            ApiError::SecretValueInvalid,
            ApiError::SecretNotFound { name: id() },
            ApiError::GithubTokenMissing,
            ApiError::NoWorkingCopy { id: id() },
            ApiError::PathInvalid { path: id() },
            ApiError::NoBranch { id: id() },
            ApiError::NoOrigin { id: id() },
            ApiError::NotOnGithub { id: id() },
            ApiError::TitleEmpty,
            ApiError::PushFailed { output: id() },
            ApiError::GithubFailed { detail: id() },
            ApiError::PackageRepoMismatch {
                repo: id(),
                address: id(),
                package_repo: id(),
            },
            ApiError::SkillRepoFetch(SkillsFetchError::MalformedRepo { repo: id() }),
            ApiError::PushSubscriptionInvalid(crate::push::SubscriptionError::Endpoint),
            ApiError::InvalidJson(json),
            ApiError::InvalidPath(path),
            ApiError::InvalidQuery(query),
            ApiError::TunnelUpgradeRequired { node: id() },
            ApiError::Unauthenticated,
            ApiError::EnrolmentTokenInvalid,
            ApiError::NodeNameInvalid { node: id() },
            ApiError::NodeNameTaken { node: id() },
            ApiError::NodeNotFound { node: id() },
            ApiError::Forbidden,
            ApiError::ProviderUnknown { provider: id() },
            ApiError::ProviderKeyInvalid,
            ApiError::ProviderKeyNotFound { provider: id() },
            ApiError::ProviderKeyMissing { provider: id() },
            ApiError::ModelNotSetUp { slot: id() },
            ApiError::ConnectionNotFound { name: id() },
            ApiError::ConnectionNameInvalid { name: id() },
            ApiError::ConnectionKindUnknown { kind: id() },
            ApiError::ConnectionKeyInvalid,
            ApiError::ModelUrlRefused(ModelUrlRefused::NotHttps),
            ApiError::ConnectionKeyMissing { name: id() },
            ApiError::ConnectionInUse {
                name: id(),
                slots: vec![id()],
            },
            ApiError::ModelNotFound { slot: id() },
            ApiError::TeamModelInvalid,
            ApiError::TeamNotFound { team: id() },
            ApiError::InvitationRequired,
            ApiError::InvitationInvalid,
            ApiError::ProviderNotFound { provider: id() },
            ApiError::SignInFailed { step: id() },
            ApiError::NotFound { path: id() },
            ApiError::MethodNotAllowed {
                method: id(),
                path: id(),
            },
            ApiError::NoNodeAvailable,
            ApiError::FolderNeedsNode,
            ApiError::Internal(anyhow::anyhow!("failed to read the sessions")),
        ]
    }

    /// Fails to compile when a variant is added, so the list above names it.
    fn listed(error: &ApiError) -> bool {
        match error {
            ApiError::NodeNotUp { .. }
            | ApiError::NoNodeAvailable
            | ApiError::FolderNeedsNode
            | ApiError::NodePredatesAutoUpdate { .. }
            | ApiError::NodeRejected { .. }
            | ApiError::NodeUnreachable { .. }
            | ApiError::SessionNotFound { .. }
            | ApiError::ChildIsWatchOnly { .. }
            | ApiError::ChildNotForkable { .. }
            | ApiError::ForkModelNotConfigured { .. }
            | ApiError::NotForkable { .. }
            | ApiError::NoRepositoryToFork { .. }
            | ApiError::NoPersona
            | ApiError::SessionRunning { .. }
            | ApiError::SessionCreating { .. }
            | ApiError::QuestionPending { .. }
            | ApiError::NoQuestionOnScreen { .. }
            | ApiError::MessageEmpty
            | ApiError::DecisionNotFound { .. }
            | ApiError::DecisionStateInvalid { .. }
            | ApiError::DecisionChanged { .. }
            | ApiError::ChatModelNotConfigured { .. }
            | ApiError::AnswersIncomplete { .. }
            | ApiError::AnswersInvalid(_)
            | ApiError::PersonaNotFound { .. }
            | ApiError::PersonaModelNotFound { .. }
            | ApiError::RepoAlreadyExists { .. }
            | ApiError::RepoNotFound { .. }
            | ApiError::McpServerNameRequired
            | ApiError::McpServerAlreadyExists { .. }
            | ApiError::McpServerNotFound { .. }
            | ApiError::McpServerUnavailable { .. }
            | ApiError::McpServerNotOAuth { .. }
            | ApiError::McpOAuth(_)
            | ApiError::McpServerUrlInvalid
            | ApiError::CredentialEnvNotAllowed { .. }
            | ApiError::SecretNameInvalid { .. }
            | ApiError::SecretValueInvalid
            | ApiError::SecretNotFound { .. }
            | ApiError::GithubTokenMissing
            | ApiError::NoWorkingCopy { .. }
            | ApiError::PathInvalid { .. }
            | ApiError::NoBranch { .. }
            | ApiError::NoOrigin { .. }
            | ApiError::NotOnGithub { .. }
            | ApiError::TitleEmpty
            | ApiError::PushFailed { .. }
            | ApiError::GithubFailed { .. }
            | ApiError::PackageRepoMismatch { .. }
            | ApiError::SkillRepoFetch(_)
            | ApiError::PushSubscriptionInvalid(_)
            | ApiError::InvalidJson(_)
            | ApiError::InvalidPath(_)
            | ApiError::InvalidQuery(_)
            | ApiError::TunnelUpgradeRequired { .. }
            | ApiError::Unauthenticated
            | ApiError::EnrolmentTokenInvalid
            | ApiError::NodeNameInvalid { .. }
            | ApiError::NodeNameTaken { .. }
            | ApiError::NodeNotFound { .. }
            | ApiError::Forbidden
            | ApiError::ProviderUnknown { .. }
            | ApiError::ProviderKeyInvalid
            | ApiError::ProviderKeyNotFound { .. }
            | ApiError::ProviderKeyMissing { .. }
            | ApiError::ModelNotSetUp { .. }
            | ApiError::ConnectionNotFound { .. }
            | ApiError::ConnectionNameInvalid { .. }
            | ApiError::ConnectionKindUnknown { .. }
            | ApiError::ConnectionKeyInvalid
            | ApiError::ModelUrlRefused(_)
            | ApiError::ConnectionKeyMissing { .. }
            | ApiError::ConnectionInUse { .. }
            | ApiError::ModelNotFound { .. }
            | ApiError::TeamModelInvalid
            | ApiError::TeamNotFound { .. }
            | ApiError::InvitationRequired
            | ApiError::InvitationInvalid
            | ApiError::ProviderNotFound { .. }
            | ApiError::SignInFailed { .. }
            | ApiError::NotFound { .. }
            | ApiError::MethodNotAllowed { .. }
            | ApiError::Internal(_) => true,
        }
    }

    /// `NodeNotUp` as `node_not_up`, and `McpOAuth` as `mcp_oauth`.
    fn snake_case(name: &str) -> String {
        let mut snake = String::new();
        let mut previous_lower = false;
        for c in name.chars() {
            if c.is_uppercase() && previous_lower {
                snake.push('_');
            }
            previous_lower = c.is_lowercase();
            snake.extend(c.to_lowercase());
        }
        snake
    }

    async fn error_body(error: ApiError) -> (StatusCode, ErrorBody) {
        let response = error.into_response();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn every_api_error_answers_with_its_variant_as_the_code_and_a_message() {
        let errors = one_of_each_api_error().await;
        let mut codes = std::collections::HashSet::new();
        for error in errors {
            assert!(listed(&error));
            let debug = format!("{error:?}");
            let variant = debug.split([' ', '(']).next().unwrap().to_string();
            let (status, body) = error_body(error).await;
            assert!(status.is_client_error() || status.is_server_error());
            assert_eq!(body.error.code, snake_case(&variant), "{debug}");
            assert!(!body.error.message.is_empty(), "{debug}");
            assert!(codes.insert(body.error.code), "{debug}");
        }
    }

    #[tokio::test]
    async fn an_internal_failure_is_internal_and_names_what_failed() {
        let errors = [
            ApiError::Internal(
                anyhow::anyhow!("token sk-1").context("failed to read the sessions"),
            ),
            ApiError::McpOAuth(McpOAuthError::Internal(
                anyhow::anyhow!("token sk-1").context("failed to read the sessions"),
            )),
            ApiError::SkillRepoFetch(SkillsFetchError::Internal(
                anyhow::anyhow!("token sk-1").context("failed to read the sessions"),
            )),
        ];
        for error in errors {
            let (status, body) = error_body(error).await;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(body.error.code, "internal");
            assert_eq!(
                body.error.message,
                "internal error: failed to read the sessions"
            );
        }
    }

    #[tokio::test]
    async fn a_bad_body_path_or_query_answers_in_the_error_format() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let client = client();
        let code = |response: reqwest::Response| async move {
            let status = response.status();
            let body: ErrorBody = response.json().await.unwrap();
            (status, body.error.code)
        };
        let response = client
            .post(format!("http://{addr}/api/v1/teams/team-a/sessions"))
            .header(header::CONTENT_TYPE, "application/json")
            .body("{")
            .send()
            .await
            .unwrap();
        assert_eq!(
            code(response).await,
            (StatusCode::BAD_REQUEST, "invalid_json".to_string())
        );
        let response = client
            .get(format!(
                "http://{addr}/api/v1/teams/team-a/sessions/s1/events/history?before=x"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(
            code(response).await,
            (StatusCode::BAD_REQUEST, "invalid_query".to_string())
        );
        // A path parameter that is not valid UTF-8 cannot be read.
        let response = client
            .get(format!("http://{addr}/api/v1/teams/team-a/sessions/%FF"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            code(response).await,
            (StatusCode::BAD_REQUEST, "invalid_path".to_string())
        );
    }

    /// Every route below `/api/v1/teams/{team}`, with its method, and `{team}`
    /// left in the path.
    const TEAM_ROUTES: &[(&str, &str)] = &[
        ("POST", "/push/subscriptions"),
        ("DELETE", "/push/subscriptions"),
        ("GET", "/nodes"),
        ("POST", "/nodes/enrolment"),
        ("DELETE", "/nodes/n1"),
        ("GET", "/nodes/n1/dirs"),
        ("POST", "/nodes/n1/update"),
        ("GET", "/sessions"),
        ("POST", "/sessions"),
        ("GET", "/sessions/s1"),
        ("PATCH", "/sessions/s1"),
        ("DELETE", "/sessions/s1"),
        ("POST", "/sessions/s1/messages"),
        ("POST", "/sessions/s1/reject"),
        ("POST", "/sessions/s1/fork"),
        ("POST", "/sessions/s1/clear"),
        ("POST", "/sessions/s1/interrupt"),
        ("GET", "/sessions/s1/model-calls"),
        ("GET", "/sessions/s1/events"),
        ("GET", "/sessions/s1/events/history?before=1"),
        ("GET", "/sessions/s1/crew"),
        ("GET", "/sessions/s1/crew/stream"),
        ("GET", "/trees"),
        ("PUT", "/reader"),
        ("GET", "/reader/since"),
        ("GET", "/sessions/s1/decisions"),
        ("PATCH", "/decisions/1"),
        ("POST", "/decisions/1/change"),
        ("POST", "/decisions/1/messages"),
        ("GET", "/sessions/s1/changes"),
        ("GET", "/sessions/s1/changes/diff?path=a"),
        ("POST", "/sessions/s1/changes/messages"),
        ("GET", "/sessions/s1/pull-request"),
        ("POST", "/sessions/s1/pull-request"),
        ("POST", "/sessions/s1/push"),
        ("GET", "/skills/repos"),
        ("POST", "/skills/repos"),
        ("PATCH", "/skills/repos/o%2Fr"),
        ("DELETE", "/skills/repos/o%2Fr"),
        ("POST", "/skills/repos/o%2Fr/update"),
        ("GET", "/mcp/servers"),
        ("POST", "/mcp/servers"),
        ("PATCH", "/mcp/servers/srv"),
        ("DELETE", "/mcp/servers/srv"),
        ("POST", "/mcp/servers/srv/authorize"),
        ("POST", "/mcp/servers/srv/retry"),
        ("GET", "/secrets"),
        ("PUT", "/secrets/NAME"),
        ("DELETE", "/secrets/NAME"),
        ("GET", "/keys"),
        ("PUT", "/keys/openai"),
        ("DELETE", "/keys/openai"),
        ("GET", "/connections"),
        ("PUT", "/connections/work"),
        ("DELETE", "/connections/work"),
    ];

    /// Sends `method` to `/api/v1/teams/{team}{path}` with `cookie`, if any,
    /// and returns the status and the error code.
    async fn team_route(
        addr: SocketAddr,
        method: &str,
        team: &str,
        path: &str,
        cookie: Option<&str>,
    ) -> (StatusCode, String) {
        let url = format!("http://{addr}/api/v1/teams/{team}{path}");
        let mut request = reqwest::Client::new().request(method.parse().unwrap(), url);
        if let Some(cookie) = cookie {
            request = request.header(header::COOKIE, cookie);
        }
        let response = request.send().await.unwrap();
        (response.status(), error_code(response).await)
    }

    #[tokio::test]
    async fn every_team_route_refuses_a_request_without_a_valid_sign_in() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let unknown = session_cookie("no-such-token");
        for (method, path) in TEAM_ROUTES {
            for cookie in [None, Some(unknown.as_str())] {
                assert_eq!(
                    team_route(addr, method, TEST_TEAM, path, cookie).await,
                    (StatusCode::UNAUTHORIZED, "unauthenticated".to_string()),
                    "{method} {path} with {cookie:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn every_team_route_answers_team_not_found_for_a_team_the_caller_is_not_in() {
        let state = test_state().await;
        signed_in_user(
            &state.test_store.database.pool,
            "user-2",
            "team-b",
            "token-b",
        )
        .await;
        let addr = serve(state.clone()).await;
        let other_user = session_cookie("token-b");
        let test_user = session_cookie(TEST_SESSION_TOKEN);
        for (method, path) in TEAM_ROUTES {
            for (team, cookie) in [
                (TEST_TEAM, &other_user),
                ("team-b", &test_user),
                ("no-such-team", &test_user),
            ] {
                assert_eq!(
                    team_route(addr, method, team, path, Some(cookie)).await,
                    (StatusCode::NOT_FOUND, "team_not_found".to_string()),
                    "{method} {path} in {team}"
                );
            }
        }
        let response = reqwest::Client::new()
            .get(format!("http://{addr}/api/v1/teams/team-b/sessions"))
            .header(header::COOKIE, &other_user)
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "a member reads their team"
        );
    }

    #[tokio::test]
    async fn a_team_route_whose_handler_does_not_take_caller_is_still_checked() {
        let state = test_state().await;
        signed_in_user(
            &state.test_store.database.pool,
            "user-2",
            "team-b",
            "token-b",
        )
        .await;
        let probe = Router::new().route("/probe", get(|| async { StatusCode::NO_CONTENT }));
        let app = Router::new()
            .nest("/api/v1/teams/{team}", members_only(probe, state.clone()))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let other_user = session_cookie("token-b");
        let test_user = session_cookie(TEST_SESSION_TOKEN);
        assert_eq!(
            team_route(addr, "GET", TEST_TEAM, "/probe", None).await,
            (StatusCode::UNAUTHORIZED, "unauthenticated".to_string())
        );
        assert_eq!(
            team_route(addr, "GET", TEST_TEAM, "/probe", Some(&other_user)).await,
            (StatusCode::NOT_FOUND, "team_not_found".to_string())
        );
        let response = reqwest::Client::new()
            .get(format!("http://{addr}/api/v1/teams/{TEST_TEAM}/probe"))
            .header(header::COOKIE, &test_user)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT, "a member");
    }

    #[tokio::test]
    async fn the_personas_and_the_push_key_need_a_sign_in() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        for path in ["/api/v1/teams/team-a/personas", "/api/v1/push/key"] {
            let response = reqwest::get(format!("http://{addr}{path}")).await.unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
            assert_eq!(error_code(response).await, "unauthenticated", "{path}");
            let response = signed_get(format!("http://{addr}{path}")).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
        }
    }

    #[tokio::test]
    async fn a_team_route_reads_only_the_team_in_its_path() {
        let state = test_state().await;
        signed_in_user(
            &state.test_store.database.pool,
            "user-2",
            "team-b",
            "token-b",
        )
        .await;
        let team_b = TeamStore::for_team(
            state.directory.pool().clone(),
            &test_master_key(),
            TeamId::trusted("team-b".to_string()).unwrap(),
        );
        state
            .store
            .create_session(&session("s1"), TEST_USER)
            .await
            .unwrap();
        let mut theirs = session("s1");
        theirs.dir = "/theirs".into();
        team_b.create_session(&theirs, "user-2").await.unwrap();
        let addr = serve(state.clone()).await;

        for (team, cookie, dir) in [
            (TEST_TEAM, session_cookie(TEST_SESSION_TOKEN), "/tmp/x"),
            ("team-b", session_cookie("token-b"), "/theirs"),
        ] {
            let view: Value = reqwest::Client::new()
                .get(format!("http://{addr}/api/v1/teams/{team}/sessions/s1"))
                .header(header::COOKIE, cookie)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(view["dir"], dir, "{team}");
        }
    }

    #[tokio::test]
    async fn a_recorded_token_use_sets_the_session_cookie_again() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let earlier = bosun_common::time::unix_secs(SystemTime::now()) - 120;
        state
            .test_store
            .database
            .app
            .execute("UPDATE auth_tokens SET last_used_at_secs = $1", &[&earlier])
            .await
            .unwrap();
        let session_set_cookie = |response: &reqwest::Response| {
            response
                .headers()
                .get_all(header::SET_COOKIE)
                .iter()
                .map(|value| value.to_str().unwrap().to_string())
                .find(|value| value.starts_with(crate::sign_in::SESSION_COOKIE))
        };

        let response = signed_get(format!("http://{addr}/api/v1/teams/team-a/sessions"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            session_set_cookie(&response).as_deref(),
            Some(
                "bosun_session=test-session-token; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age=2592000"
            ),
            "the use was recorded, so the cookie lasts 30 days from now"
        );
        let response = signed_get(format!("http://{addr}/api/v1/teams/team-a/sessions"))
            .await
            .unwrap();
        assert_eq!(
            session_set_cookie(&response),
            None,
            "a use within the minute is not recorded"
        );

        state
            .test_store
            .database
            .app
            .execute("UPDATE auth_tokens SET last_used_at_secs = $1", &[&earlier])
            .await
            .unwrap();
        let response = signed_get(format!("http://{addr}/api/v1/me"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            session_set_cookie(&response).is_some(),
            "/me records a use too"
        );
    }

    #[tokio::test]
    async fn an_unknown_api_path_or_method_answers_in_the_error_format() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let client = client();
        for path in [
            "/api",
            "/node",
            "/api/v1/nothing",
            "/node/v1/nothing",
            "/api/v2/sessions",
        ] {
            let response = client
                .get(format!("http://{addr}{path}"))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
            let body: ErrorBody = response.json().await.unwrap();
            assert_eq!(body.error.code, "not_found", "{path}");
        }
        let response = client
            .put(format!("http://{addr}/api/v1/teams/team-a/trees"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        let body: ErrorBody = response.json().await.unwrap();
        assert_eq!(body.error.code, "method_not_allowed");
        // A path outside the API is the front end's.
        let response = client
            .get(format!("http://{addr}/nothing"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn the_schema_route_serves_the_client_api_schema() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let response = signed_get(format!("http://{addr}/api/v1/schema.json"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let schema: Value = response.json().await.unwrap();
        assert!(schema["$defs"]["CrewFrame"].is_object());
    }

    #[tokio::test]
    async fn a_tunnel_request_that_is_no_upgrade_answers_in_the_error_format() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let response = enrolled_node_client(&state, "n1")
            .await
            .get(format!("http://{addr}/node/v1/tunnel/n1"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(error_code(response).await, "tunnel_upgrade_required");
    }
}
