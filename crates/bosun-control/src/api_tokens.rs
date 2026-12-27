//! The team routes that manage API tokens. A person in a signed-in browser
//! makes a token and gives it to a program, which sends it as
//! `Authorization: Bearer` to call the team's routes as that person.
//!
//! Only a browser can make, list or delete tokens, so a token that leaks
//! cannot make more tokens or keep itself alive. A member sees and deletes
//! their own tokens; an admin sees and deletes every token of the team.

use std::sync::Arc;
use std::time::SystemTime;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use bosun_common::time::unix_secs;
use bosun_store::api_tokens::ApiTokenInfo;
use bosun_store::api_tokens::CreatedApiToken;
use bosun_store::team_store::MemberRole;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use tracing::info;
use tracing::instrument;

use crate::api::ApiError;
use crate::api::AppState;
use crate::extract::ApiJson;
use crate::extract::ApiPath;
use crate::extract::Caller;

/// The longest name a token can have, in characters.
pub(crate) const MAX_API_TOKEN_NAME_CHARS: usize = 100;

/// The longest a token can be valid, in days.
pub(crate) const MAX_API_TOKEN_DAYS: i64 = 365;

/// How long a token is valid when the request names no number of days.
const DEFAULT_API_TOKEN_DAYS: i64 = 90;

const DAY_SECS: i64 = 24 * 60 * 60;

/// The body of `POST /api/v1/teams/{team}/api-tokens`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct CreateApiTokenRequest {
    /// What the token is for, such as "CI". 1 to 100 characters.
    pub name: String,
    /// How many days the token is valid: 1 to 365. 90 when left out.
    #[serde(default)]
    pub days: Option<i64>,
}

/// An API token, without the token itself.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct ApiTokenSummary {
    pub id: String,
    pub name: String,
    /// The user the token acts as.
    pub user_id: String,
    /// Whether the token is the caller's own.
    pub mine: bool,
    pub created_at_secs: i64,
    pub expires_at_secs: i64,
    /// When a request last used the token, to the minute. None if never.
    pub last_used_at_secs: Option<i64>,
}

/// The answer to `POST /api/v1/teams/{team}/api-tokens`.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct NewApiToken {
    /// The token. It is shown once: the store keeps only its hash. Send it
    /// as `Authorization: Bearer <token>`.
    pub token: String,
    #[serde(flatten)]
    pub summary: ApiTokenSummary,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ApiTokenPath {
    id: String,
}

fn summary(info: ApiTokenInfo, caller: &Caller) -> ApiTokenSummary {
    ApiTokenSummary {
        mine: info.user_id == caller.user_id,
        id: info.id,
        name: info.name,
        user_id: info.user_id,
        created_at_secs: info.created_at_secs,
        expires_at_secs: info.expires_at_secs,
        last_used_at_secs: info.last_used_at_secs,
    }
}

/// The user whose tokens the caller manages: None for an admin, who manages
/// every token of the team.
fn owner_filter(caller: &Caller) -> Option<&str> {
    match caller.role {
        MemberRole::Admin => None,
        MemberRole::Member => Some(caller.user_id.as_str()),
    }
}

/// The team's API tokens the caller can see, newest first.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id))]
pub(crate) async fn api_tokens(
    State(state): State<Arc<AppState>>,
    caller: Caller,
) -> Result<Json<Vec<ApiTokenSummary>>, ApiError> {
    caller.require_browser()?;
    let tokens = state
        .directory
        .api_tokens(&caller.team_id, owner_filter(&caller))
        .await?;
    Ok(Json(
        tokens
            .into_iter()
            .map(|info| summary(info, &caller))
            .collect(),
    ))
}

/// Makes an API token that acts as the caller in the team.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id))]
pub(crate) async fn create_api_token(
    State(state): State<Arc<AppState>>,
    caller: Caller,
    ApiJson(body): ApiJson<CreateApiTokenRequest>,
) -> Result<(StatusCode, Json<NewApiToken>), ApiError> {
    caller.require_browser()?;
    let name = body.name.trim();
    let days = body.days.unwrap_or(DEFAULT_API_TOKEN_DAYS);
    if name.is_empty()
        || name.chars().count() > MAX_API_TOKEN_NAME_CHARS
        || !(1..=MAX_API_TOKEN_DAYS).contains(&days)
    {
        return Err(ApiError::ApiTokenInvalid);
    }
    let now_secs = unix_secs(SystemTime::now());
    let created = state
        .directory
        .create_api_token(
            &caller.team_id,
            &caller.user_id,
            name,
            now_secs,
            now_secs + days * DAY_SECS,
        )
        .await?;
    let CreatedApiToken::Created { info, token } = created else {
        return Err(ApiError::TooManyApiTokens);
    };
    info!(token_id = %info.id, days, "API token made");
    Ok((
        StatusCode::CREATED,
        Json(NewApiToken {
            token: token.as_str().to_string(),
            summary: summary(info, &caller),
        }),
    ))
}

/// Deletes an API token: the caller's own, or any of the team's for an
/// admin. A request that uses the token is refused from then on.
#[instrument(skip_all, fields(team_id = %caller.team_id.as_str(), user_id = %caller.user_id, token_id = %path.id))]
pub(crate) async fn delete_api_token(
    State(state): State<Arc<AppState>>,
    caller: Caller,
    ApiPath(path): ApiPath<ApiTokenPath>,
) -> Result<StatusCode, ApiError> {
    caller.require_browser()?;
    let deleted = state
        .directory
        .delete_api_token(&caller.team_id, &path.id, owner_filter(&caller))
        .await?;
    if !deleted {
        return Err(ApiError::ApiTokenNotFound { id: path.id });
    }
    info!("API token deleted");
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use bosun_store::testing::TEST_TEAM;
    use bosun_store::testing::TEST_USER;
    use serde_json::Value;
    use serde_json::json;

    use super::*;
    use crate::api::tests::client;
    use crate::api::tests::error_code;
    use crate::api::tests::serve;
    use crate::api::tests::sign_in_a_member;
    use crate::api::tests::test_state;
    use crate::api::tests::with_team_b;

    fn url(addr: SocketAddr, team: &str, path: &str) -> String {
        format!("http://{addr}/api/v1/teams/{team}{path}")
    }

    /// Makes a token with the browser that `cookie` signs in, or as the
    /// test user when it is None, and answers the response's body.
    async fn made(addr: SocketAddr, cookie: Option<&str>, name: &str) -> Value {
        let mut request = client().post(url(addr, TEST_TEAM, "/api-tokens"));
        if let Some(cookie) = cookie {
            request = reqwest::Client::new()
                .post(url(addr, TEST_TEAM, "/api-tokens"))
                .header("cookie", cookie);
        }
        let response = request.json(&json!({ "name": name })).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        response.json().await.unwrap()
    }

    /// The status and error code of `method path` in `team` with `token`.
    async fn with_token(
        addr: SocketAddr,
        method: &str,
        team: &str,
        path: &str,
        token: &str,
    ) -> (StatusCode, String) {
        let response = reqwest::Client::new()
            .request(method.parse().unwrap(), url(addr, team, path))
            .bearer_auth(token)
            .json(&json!({ "name": "x" }))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let code = if status.is_success() {
            String::new()
        } else {
            error_code(response).await
        };
        (status, code)
    }

    #[tokio::test]
    async fn a_token_calls_the_teams_routes_as_its_user_and_is_shown_only_once() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let made = made(addr, None, " CI ").await;
        let token = made["token"].as_str().unwrap();
        assert!(token.starts_with("bosun_"));
        assert_eq!(made["name"], "CI");
        assert_eq!(made["user_id"], TEST_USER);
        assert_eq!(made["mine"], true);
        let days = (made["expires_at_secs"].as_i64().unwrap()
            - made["created_at_secs"].as_i64().unwrap())
            / DAY_SECS;
        assert_eq!(days, DEFAULT_API_TOKEN_DAYS);

        assert_eq!(
            with_token(addr, "GET", TEST_TEAM, "/nodes", token).await,
            (StatusCode::OK, String::new())
        );

        let listed: Value = client()
            .get(url(addr, TEST_TEAM, "/api-tokens"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(listed.as_array().unwrap().len(), 1);
        assert_eq!(listed[0]["id"], made["id"]);
        assert!(listed[0]["last_used_at_secs"].is_i64());
        assert!(listed[0].get("token").is_none());
    }

    #[tokio::test]
    async fn a_token_cannot_make_list_or_delete_tokens() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        let made = made(addr, None, "ci").await;
        let token = made["token"].as_str().unwrap();
        let id = made["id"].as_str().unwrap();
        for (method, path) in [
            ("GET", "/api-tokens".to_string()),
            ("POST", "/api-tokens".to_string()),
            ("DELETE", format!("/api-tokens/{id}")),
        ] {
            assert_eq!(
                with_token(addr, method, TEST_TEAM, &path, token).await,
                (StatusCode::FORBIDDEN, "browser_required".to_string()),
                "{method} {path}"
            );
        }
        assert_eq!(
            state
                .directory
                .api_tokens(&state.team, None)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn a_token_works_only_in_its_own_team() {
        let state = test_state().await;
        with_team_b(&state).await;
        let addr = serve(state.clone()).await;
        let made = made(addr, None, "ci").await;
        assert_eq!(
            with_token(
                addr,
                "GET",
                "team-b",
                "/nodes",
                made["token"].as_str().unwrap()
            )
            .await,
            (StatusCode::NOT_FOUND, "team_not_found".to_string())
        );
    }

    #[tokio::test]
    async fn a_deleted_token_and_the_token_of_a_removed_member_are_refused() {
        let state = test_state().await;
        let member = sign_in_a_member(&state).await;
        let addr = serve(state.clone()).await;
        let mine = made(addr, None, "mine").await;
        let theirs = made(addr, Some(&member), "theirs").await;

        let response = client()
            .delete(url(
                addr,
                TEST_TEAM,
                &format!("/api-tokens/{}", mine["id"].as_str().unwrap()),
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            with_token(
                addr,
                "GET",
                TEST_TEAM,
                "/nodes",
                mine["token"].as_str().unwrap()
            )
            .await,
            (StatusCode::UNAUTHORIZED, "unauthenticated".to_string())
        );

        let token = theirs["token"].as_str().unwrap();
        assert_eq!(
            with_token(addr, "GET", TEST_TEAM, "/nodes", token).await.0,
            StatusCode::OK
        );
        state
            .directory
            .pool()
            .get()
            .await
            .unwrap()
            .execute(
                "DELETE FROM members WHERE user_id = 'user-2' AND team_id = $1",
                &[&TEST_TEAM],
            )
            .await
            .unwrap();
        assert_eq!(
            with_token(addr, "GET", TEST_TEAM, "/nodes", token).await,
            (StatusCode::NOT_FOUND, "team_not_found".to_string())
        );
    }

    #[tokio::test]
    async fn a_token_has_the_role_its_user_has_now() {
        let state = test_state().await;
        let member = sign_in_a_member(&state).await;
        let addr = serve(state.clone()).await;
        let made = made(addr, Some(&member), "ci").await;
        let token = made["token"].as_str().unwrap();
        assert_eq!(
            with_token(addr, "POST", TEST_TEAM, "/nodes/enrolment", token).await,
            (StatusCode::FORBIDDEN, "forbidden".to_string())
        );
        state
            .directory
            .pool()
            .get()
            .await
            .unwrap()
            .execute(
                "UPDATE members SET role = 'admin' WHERE user_id = 'user-2' AND team_id = $1",
                &[&TEST_TEAM],
            )
            .await
            .unwrap();
        assert_eq!(
            with_token(addr, "POST", TEST_TEAM, "/nodes/enrolment", token)
                .await
                .0,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn a_member_manages_their_own_tokens_and_an_admin_every_token() {
        let state = test_state().await;
        let member = sign_in_a_member(&state).await;
        let addr = serve(state.clone()).await;
        let admins = made(addr, None, "admin's").await;
        let members = made(addr, Some(&member), "member's").await;

        let list = |cookie: Option<String>| async move {
            let mut request = client().get(url(addr, TEST_TEAM, "/api-tokens"));
            if let Some(cookie) = cookie {
                request = reqwest::Client::new()
                    .get(url(addr, TEST_TEAM, "/api-tokens"))
                    .header("cookie", cookie);
            }
            let listed: Value = request.send().await.unwrap().json().await.unwrap();
            listed
                .as_array()
                .unwrap()
                .iter()
                .map(|token| {
                    (
                        token["name"].as_str().unwrap().to_string(),
                        token["mine"].as_bool().unwrap(),
                    )
                })
                .collect::<Vec<_>>()
        };
        let mut all = list(None).await;
        all.sort();
        assert_eq!(
            all,
            [
                ("admin's".to_string(), true),
                ("member's".to_string(), false)
            ]
        );
        assert_eq!(
            list(Some(member.clone())).await,
            [("member's".to_string(), true)]
        );

        let delete = |cookie: Option<String>, id: String| async move {
            let mut request = client().delete(url(addr, TEST_TEAM, &format!("/api-tokens/{id}")));
            if let Some(cookie) = cookie {
                request = reqwest::Client::new()
                    .delete(url(addr, TEST_TEAM, &format!("/api-tokens/{id}")))
                    .header("cookie", cookie);
            }
            let response = request.send().await.unwrap();
            let status = response.status();
            (
                status,
                if status.is_success() {
                    String::new()
                } else {
                    error_code(response).await
                },
            )
        };
        assert_eq!(
            delete(
                Some(member.clone()),
                admins["id"].as_str().unwrap().to_string()
            )
            .await,
            (StatusCode::NOT_FOUND, "api_token_not_found".to_string())
        );
        assert_eq!(
            delete(None, members["id"].as_str().unwrap().to_string())
                .await
                .0,
            StatusCode::NO_CONTENT
        );
        assert_eq!(list(Some(member)).await, []);
    }

    #[tokio::test]
    async fn a_token_needs_a_name_and_a_number_of_days_in_range() {
        let state = test_state().await;
        let addr = serve(state.clone()).await;
        for body in [
            json!({ "name": " " }),
            json!({ "name": "x".repeat(MAX_API_TOKEN_NAME_CHARS + 1) }),
            json!({ "name": "ci", "days": 0 }),
            json!({ "name": "ci", "days": MAX_API_TOKEN_DAYS + 1 }),
        ] {
            let response = client()
                .post(url(addr, TEST_TEAM, "/api-tokens"))
                .json(&body)
                .send()
                .await
                .unwrap();
            assert_eq!(
                (response.status(), error_code(response).await),
                (StatusCode::BAD_REQUEST, "api_token_invalid".to_string()),
                "{body}"
            );
        }
        let response = client()
            .post(url(addr, TEST_TEAM, "/api-tokens"))
            .json(&json!({ "name": "ci", "days": MAX_API_TOKEN_DAYS }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
    }
}
