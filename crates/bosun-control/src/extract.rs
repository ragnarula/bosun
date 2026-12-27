//! axum's body, JSON, path and query extractors, with a rejection that answers in
//! the API's error format, and the extractors that check who is calling.

use std::sync::Arc;
use std::time::SystemTime;

use axum::Json;
use axum::extract::FromRequest;
use axum::extract::FromRequestParts;
use axum::extract::Path;
use axum::extract::Query;
use axum::extract::Request;
use axum::http::header;
use axum::http::request::Parts;
use axum::middleware::Next;
use axum::response::Response;
use bosun_common::time::unix_secs;
use bosun_store::api_tokens::API_TOKEN_PREFIX;
use bosun_store::auth_token::token_hash;
use bosun_store::nodes::EnrolledNode;
use bosun_store::team_store::MemberRole;
use bosun_store::team_store::TeamId;
use bosun_store::team_store::TeamStore;
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::api::ApiError;
use crate::api::AppState;
use crate::sign_in::SessionRefresh;
use crate::sign_in::signed_in_user;

pub struct ApiJson<T>(pub T);

impl<T, S> FromRequest<S> for ApiJson<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> Result<Self, ApiError> {
        let Json(value) = Json::<T>::from_request(request, state).await?;
        Ok(ApiJson(value))
    }
}

pub struct ApiPath<T>(pub T);

impl<T, S> FromRequestParts<S> for ApiPath<T>
where
    T: DeserializeOwned + Send,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, ApiError> {
        let Path(value) = Path::<T>::from_request_parts(parts, state).await?;
        Ok(ApiPath(value))
    }
}

pub struct ApiQuery<T>(pub T);

impl<T, S> FromRequestParts<S> for ApiQuery<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, ApiError> {
        let Query(value) = Query::<T>::from_request_parts(parts, state).await?;
        Ok(ApiQuery(value))
    }
}

/// The user the request's `bosun_session` cookie signs in.
pub struct SignedIn {
    pub user_id: String,
}

impl FromRequestParts<Arc<AppState>> for SignedIn {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, ApiError> {
        let token_use = signed_in_user(&state.directory, &parts.headers).await?;
        if token_use.recorded
            && let Some(refresh) = parts.extensions.get::<SessionRefresh>()
        {
            refresh.request();
        }
        Ok(SignedIn {
            user_id: token_use.user_id,
        })
    }
}

/// The `{team}` segment of a team route's path. A route's other segments
/// are left to the handler.
#[derive(Deserialize)]
struct TeamPath {
    team: String,
}

/// A signed-in user who is a member of the team the path names, and that
/// team's store. A handler reaches team data only through this.
///
/// The request proves the user with the `bosun_session` cookie, or with an
/// API token of the team as `Authorization: Bearer`. A token acts as the
/// user who made it, with the role that user has now.
#[derive(Clone)]
pub struct Caller {
    pub user_id: String,
    pub team_id: TeamId,
    pub role: MemberRole,
    pub store: TeamStore,
    /// The id of the API token the request carries, or None for a browser.
    pub api_token_id: Option<String>,
}

impl FromRequestParts<Arc<AppState>> for Caller {
    type Rejection = ApiError;

    /// Takes the `Caller` that [`require_member`] checked, or checks the
    /// request itself when no layer did.
    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, ApiError> {
        match parts.extensions.remove::<Caller>() {
            Some(caller) => Ok(caller),
            None => Caller::check(parts, state).await,
        }
    }
}

impl Caller {
    async fn check(parts: &mut Parts, state: &Arc<AppState>) -> Result<Self, ApiError> {
        let ApiPath(TeamPath { team }) = ApiPath::from_request_parts(parts, state).await?;
        let (user_id, api_token_id) = match bearer_token(parts) {
            Some(token) => {
                let token_use = state
                    .directory
                    .use_api_token(&token_hash(token), unix_secs(SystemTime::now()))
                    .await?
                    .ok_or(ApiError::Unauthenticated)?;
                // A token of another team answers as a team the caller is
                // not a member of.
                if token_use.team_id.as_str() != team {
                    return Err(ApiError::TeamNotFound { team });
                }
                (token_use.user_id, Some(token_use.token_id))
            }
            None => {
                let SignedIn { user_id } = SignedIn::from_request_parts(parts, state).await?;
                (user_id, None)
            }
        };
        // A team that does not exist and a team the user is not a member of
        // answer the same, so the answer tells no one which teams exist.
        let role = state
            .directory
            .member_role(&team, &user_id)
            .await?
            .ok_or_else(|| ApiError::TeamNotFound { team: team.clone() })?;
        let team_id = TeamId::trusted(team.clone()).ok_or(ApiError::TeamNotFound { team })?;
        Ok(Caller {
            user_id,
            store: TeamStore::for_team(
                state.directory.pool().clone(),
                &state.master_key,
                team_id.clone(),
            ),
            team_id,
            role,
            api_token_id,
        })
    }

    /// Refuses a request that carries an API token, for a route that only a
    /// person in a signed-in browser may use.
    pub fn require_browser(&self) -> Result<(), ApiError> {
        match self.api_token_id {
            Some(_) => Err(ApiError::BrowserRequired),
            None => Ok(()),
        }
    }
}

/// The token of an `Authorization: Bearer` header that holds an API token.
/// Any other `Authorization` header is left alone, so the cookie still
/// decides.
fn bearer_token(parts: &Parts) -> Option<&str> {
    parts
        .headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .filter(|token| token.starts_with(API_TOKEN_PREFIX))
}

/// A `Caller` whose role in the team is `admin`. Any other member gets
/// `forbidden`.
pub struct Admin(pub Caller);

impl FromRequestParts<Arc<AppState>> for Admin {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, ApiError> {
        let caller = Caller::from_request_parts(parts, state).await?;
        if caller.role != MemberRole::Admin {
            return Err(ApiError::Forbidden);
        }
        Ok(Admin(caller))
    }
}

/// The enrolled node whose node token the request carries as
/// `Authorization: Bearer`. A request without a token, or with a token no
/// node has, gets `unauthenticated`.
pub struct AuthenticatedNode(pub EnrolledNode);

impl FromRequestParts<Arc<AppState>> for AuthenticatedNode {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, ApiError> {
        let token = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .ok_or(ApiError::Unauthenticated)?;
        let node = state
            .directory
            .node_by_token_hash(&token_hash(token))
            .await?
            .ok_or(ApiError::Unauthenticated)?;
        Ok(AuthenticatedNode(node))
    }
}

/// A route layer that answers `unauthenticated` or `team_not_found` before
/// the handler runs, so a team route whose handler does not take `Caller`
/// is still checked. The checked `Caller` goes to the handler in the
/// request's extensions, so the check runs once.
pub async fn require_member(caller: Caller, mut request: Request, next: Next) -> Response {
    request.extensions_mut().insert(caller);
    next.run(request).await
}
