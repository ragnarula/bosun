//! Sign-in through an identity provider: the authorization-code flow with
//! PKCE. The start route sends the browser to the provider, the provider
//! sends it back to the callback route, and the callback finds the person's
//! account at the provider, signs in the user that account belongs to and
//! sets the `bosun_session` cookie. The provider's tokens are used once and
//! never kept or logged.
//!
//! The control plane keeps nothing for a sign-in in progress. The start
//! route seals what the callback needs into the `bosun_sign_in` cookie, so
//! only the browser that started a sign-in can finish it, and no number of
//! starts can push out another browser's sign-in.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use anyhow::Context;
use axum::Json;
use axum::extract::Request;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::http::HeaderValue;
use axum::http::StatusCode;
use axum::http::header;
use axum::middleware::Next;
use axum::response::IntoResponse;
use axum::response::Response;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bosun_common::error::ErrorExt;
use bosun_store::auth_token::AuthToken;
use bosun_store::auth_token::token_hash;
use bosun_store::team_store::Directory;
use bosun_store::team_store::ProviderIdentity;
use bosun_store::team_store::SignInOutcome;
use bosun_store::team_store::TokenUse;
use bosun_store::team_store::User;
use bosun_store::team_store::UserIdentity;
use bosun_store::team_store::UserTeam;
use jsonwebtoken::Algorithm;
use jsonwebtoken::DecodingKey;
use jsonwebtoken::Validation;
use jsonwebtoken::jwk::Jwk;
use jsonwebtoken::jwk::JwkSet;
use ring::aead;
use ring::rand::SecureRandom;
use ring::rand::SystemRandom;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use tracing::info;
use tracing::instrument;
use tracing::warn;

use crate::api::ApiError;
use crate::api::AppState;
use crate::extract::ApiPath;
use crate::extract::ApiQuery;
use crate::extract::SignedIn;
use crate::identity::IdentityProvider;
use crate::identity::ProviderEndpoints;
use crate::mcp_oauth::code_challenge;
use crate::mcp_oauth::code_verifier;
use crate::skills_repos::GITHUB_USER_AGENT;

/// The cookie that holds a signed-in browser's token.
pub const SESSION_COOKIE: &str = "bosun_session";
/// How long a sign-in lasts in the browser: 30 days.
const SESSION_MAX_AGE_SECS: u64 = 30 * 24 * 60 * 60;
/// The cookie that holds a sign-in in progress, sealed. It has no `__Host-`
/// prefix, which needs `Path=/`; so the control plane must not share a parent
/// domain with untrusted hosts, which could set a cookie for that domain.
const SIGN_IN_COOKIE: &str = "bosun_sign_in";
/// The only path the browser sends `bosun_sign_in` to.
const SIGN_IN_COOKIE_PATH: &str = "/api/v1/auth/callback";
/// How long a started sign-in waits for the provider to send the browser back.
const SIGN_IN_TTL_SECS: i64 = 10 * 60;
/// The longest `return_to` path a started sign-in keeps. It bounds the
/// sealed cookie well under the 4 KB browsers keep.
const MAX_RETURN_TO_BYTES: usize = 1024;
/// The longest invitation code a start accepts. A real code is 26 characters.
const MAX_INVITATION_BYTES: usize = 64;
/// The longest provider `error` value a log line names.
const MAX_PROVIDER_ERROR_CHARS: usize = 100;
/// How long a fetched JWKS is used before it is fetched again.
const JWKS_MAX_AGE: Duration = Duration::from_secs(60 * 60);
/// The least time between two JWKS fetches for one provider, so ID tokens
/// that name an unknown key cannot make a fetch each.
const JWKS_REFETCH_INTERVAL: Duration = Duration::from_secs(60);
/// The algorithms an ID token may be signed with. Each needs the provider's
/// public key, so a key from the JWKS can never act as a shared secret.
const ID_TOKEN_ALGORITHMS: &[Algorithm] = &[
    Algorithm::RS256,
    Algorithm::RS384,
    Algorithm::RS512,
    Algorithm::PS256,
    Algorithm::PS384,
    Algorithm::PS512,
    Algorithm::ES256,
    Algorithm::ES384,
    Algorithm::EdDSA,
];

/// What the callback needs to finish sign-ins, and the providers' signing
/// keys.
pub struct SignIn {
    client: reqwest::Client,
    /// None when no provider is configured, as boot requires it otherwise.
    public_url: Option<String>,
    random: SystemRandom,
    /// Seals the `bosun_sign_in` cookie. It is made at boot and kept only in
    /// memory, so a restart ends the sign-ins in progress: their browsers
    /// start again.
    cookie_key: aead::LessSafeKey,
    /// Each OpenID provider's signing keys by provider id. A request holds
    /// its provider's lock across a fetch, so requests at the same time wait
    /// for that one fetch.
    jwks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<KeptJwks>>>>,
    jwks_refetch_interval: Duration,
}

/// One provider's JWKS and when a fetch last started.
#[derive(Default)]
struct KeptJwks {
    /// The last set fetched, and when.
    set: Option<(Arc<JwkSet>, Instant)>,
    last_fetch: Option<Instant>,
}

/// What a started sign-in seals into the browser's `bosun_sign_in` cookie
/// until the provider sends the browser back.
#[derive(Serialize, Deserialize)]
struct PendingSignIn {
    provider: String,
    state: String,
    code_verifier: String,
    nonce: String,
    invitation: Option<String>,
    return_to: String,
    expires_at_secs: i64,
}

impl Default for SignIn {
    /// A `SignIn` with no public URL, for a control plane with no provider.
    fn default() -> Self {
        Self::new(reqwest::Client::new(), None)
            .expect("the system random generator makes a cookie key")
    }
}

impl SignIn {
    /// `client` makes every request to the providers; `public_url` starts
    /// the callback URL each provider redirects to.
    pub fn new(client: reqwest::Client, public_url: Option<String>) -> anyhow::Result<Self> {
        let random = SystemRandom::new();
        let mut key = [0u8; 32];
        random
            .fill(&mut key)
            .ok()
            .context("failed to make the sign-in cookie key")?;
        let key = aead::UnboundKey::new(&aead::AES_256_GCM, &key)
            .ok()
            .context("failed to make the sign-in cookie key")?;
        Ok(Self {
            client,
            public_url,
            random,
            cookie_key: aead::LessSafeKey::new(key),
            jwks: Mutex::default(),
            jwks_refetch_interval: JWKS_REFETCH_INTERVAL,
        })
    }

    fn redirect_uri(&self, provider: &IdentityProvider) -> Result<String, ApiError> {
        let public_url = self
            .public_url
            .as_deref()
            .context("public_url is not set")?;
        Ok(format!(
            "{}/api/v1/auth/callback/{}",
            public_url.trim_end_matches('/'),
            provider.id
        ))
    }

    /// 128 random bits as 32 hex digits, for a `state` or a `nonce`.
    fn random_value(&self) -> Result<String, ApiError> {
        let mut bytes = [0u8; 16];
        self.random
            .fill(&mut bytes)
            .ok()
            .context("failed to make a random sign-in value")?;
        Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
    }

    /// Starts a sign-in. Returns the provider URL to send the browser to and
    /// the sealed `bosun_sign_in` cookie value.
    fn begin(
        &self,
        provider: &IdentityProvider,
        invitation: Option<String>,
        return_to: Option<&str>,
    ) -> Result<(String, String), ApiError> {
        let (authorization_endpoint, nonce) = match &provider.endpoints {
            ProviderEndpoints::Oidc {
                authorization_endpoint,
                ..
            } => (authorization_endpoint, Some(self.random_value()?)),
            ProviderEndpoints::Github {
                authorization_endpoint,
                ..
            } => (authorization_endpoint, None),
        };
        let state = self.random_value()?;
        let verifier = code_verifier();
        let mut url =
            reqwest::Url::parse(authorization_endpoint).map_err(|_| ApiError::SignInFailed {
                step: "the provider's authorization endpoint is not a valid URL".into(),
            })?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("response_type", "code");
            query.append_pair("client_id", &provider.client_id);
            query.append_pair("redirect_uri", &self.redirect_uri(provider)?);
            query.append_pair("scope", &provider.scopes);
            query.append_pair("state", &state);
            query.append_pair("code_challenge", &code_challenge(&verifier));
            query.append_pair("code_challenge_method", "S256");
            if let Some(nonce) = &nonce {
                query.append_pair("nonce", nonce);
            }
        }
        let cookie = self.seal(&PendingSignIn {
            provider: provider.id.clone(),
            state,
            code_verifier: verifier,
            nonce: nonce.unwrap_or_default(),
            invitation,
            return_to: same_origin_path(return_to),
            expires_at_secs: now_secs() + SIGN_IN_TTL_SECS,
        })?;
        Ok((url.to_string(), cookie))
    }

    /// The sign-in as AES-256-GCM ciphertext: a random nonce, then the
    /// sealed JSON, in base64url.
    fn seal(&self, pending: &PendingSignIn) -> Result<String, ApiError> {
        let mut nonce = [0u8; aead::NONCE_LEN];
        self.random
            .fill(&mut nonce)
            .ok()
            .context("failed to make a sign-in cookie nonce")?;
        let mut sealed =
            serde_json::to_vec(pending).context("failed to write the sign-in cookie")?;
        self.cookie_key
            .seal_in_place_append_tag(
                aead::Nonce::assume_unique_for_key(nonce),
                aead::Aad::from(SIGN_IN_COOKIE),
                &mut sealed,
            )
            .ok()
            .context("failed to seal the sign-in cookie")?;
        let mut value = nonce.to_vec();
        value.extend_from_slice(&sealed);
        Ok(URL_SAFE_NO_PAD.encode(value))
    }

    /// The sign-in a `bosun_sign_in` cookie holds, when this control plane
    /// sealed it.
    fn open(&self, cookie: &str) -> Option<PendingSignIn> {
        let mut value = URL_SAFE_NO_PAD.decode(cookie).ok()?;
        if value.len() < aead::NONCE_LEN {
            return None;
        }
        let mut sealed = value.split_off(aead::NONCE_LEN);
        let nonce = aead::Nonce::try_assume_unique_for_key(&value).ok()?;
        let plain = self
            .cookie_key
            .open_in_place(nonce, aead::Aad::from(SIGN_IN_COOKIE), &mut sealed)
            .ok()?;
        serde_json::from_slice(plain).ok()
    }

    /// Exchanges the code for the provider's tokens. The client secret goes
    /// in the request body, which both GitHub and OpenID providers accept.
    async fn exchange_code(
        &self,
        provider: &IdentityProvider,
        token_endpoint: &str,
        code: &str,
        code_verifier: &str,
    ) -> Result<TokenResponse, ApiError> {
        let redirect_uri = self.redirect_uri(provider)?;
        let response = self
            .client
            .post(token_endpoint)
            .header(header::ACCEPT, "application/json")
            .form(&[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", &redirect_uri),
                ("code_verifier", code_verifier),
                ("client_id", &provider.client_id),
                ("client_secret", provider.client_secret.expose()),
            ])
            .send()
            .await
            .map_err(|error| sign_in_failed(format!("the token request failed: {error}")))?;
        let status = response.status();
        if !status.is_success() {
            return Err(sign_in_failed(format!(
                "the token endpoint answered {status}"
            )));
        }
        response
            .json()
            .await
            .map_err(|_| sign_in_failed("the token response is not valid JSON".into()))
    }

    /// The account an OpenID ID token names, after checking its signature
    /// and its `iss`, `aud`, `azp`, `exp` and `nonce`.
    async fn oidc_identity(
        &self,
        provider: &IdentityProvider,
        issuer: &str,
        jwks_uri: &str,
        id_token: &str,
        nonce: &str,
    ) -> Result<ProviderIdentity, ApiError> {
        let header = jsonwebtoken::decode_header(id_token)
            .map_err(|error| sign_in_failed(format!("the ID token is not a valid JWT: {error}")))?;
        if !ID_TOKEN_ALGORITHMS.contains(&header.alg) {
            return Err(sign_in_failed(format!(
                "the ID token is signed with {:?}, which is not allowed",
                header.alg
            )));
        }
        let jwk = self
            .signing_key(&provider.id, jwks_uri, header.kid.as_deref())
            .await?;
        let key = DecodingKey::from_jwk(&jwk).map_err(|error| {
            sign_in_failed(format!("the provider's signing key is not usable: {error}"))
        })?;
        let mut validation = Validation::new(header.alg);
        validation.set_issuer(&[issuer]);
        validation.set_audience(&[&provider.client_id]);
        validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        let claims = jsonwebtoken::decode::<IdTokenClaims>(id_token, &key, &validation)
            .map_err(|error| sign_in_failed(format!("the ID token failed its check: {error}")))?
            .claims;
        // OpenID Connect Core 1.0 section 3.1.3.7: a token for several
        // audiences must name this client as the party it was issued to.
        if claims.aud.as_array().is_some_and(|aud| aud.len() > 1)
            && claims.azp.as_deref() != Some(provider.client_id.as_str())
        {
            return Err(sign_in_failed(
                "the ID token has several audiences and its azp is not this client".into(),
            ));
        }
        if claims.nonce.as_deref() != Some(nonce) {
            return Err(sign_in_failed(
                "the ID token's nonce is not the sign-in's".into(),
            ));
        }
        Ok(ProviderIdentity {
            provider: provider.id.clone(),
            subject: claims.sub,
            email: claims.email,
        })
    }

    /// The provider's key `kid` names. The JWKS is fetched when no set is
    /// kept, when the kept set is older than `JWKS_MAX_AGE`, or when it
    /// lacks the key, as providers rotate keys; but at most once each
    /// `jwks_refetch_interval`. When no fetch is allowed or the fetch fails,
    /// the kept set is used whatever its age.
    async fn signing_key(
        &self,
        provider: &str,
        jwks_uri: &str,
        kid: Option<&str>,
    ) -> Result<Jwk, ApiError> {
        let kept = self
            .jwks
            .lock()
            .unwrap()
            .entry(provider.to_string())
            .or_default()
            .clone();
        let mut kept = kept.lock().await;
        let fresh = kept
            .set
            .as_ref()
            .filter(|(_, fetched)| fetched.elapsed() < JWKS_MAX_AGE);
        if let Some(jwk) = fresh.and_then(|(set, _)| find_key(set, kid)) {
            return Ok(jwk.clone());
        }
        let may_fetch = kept
            .last_fetch
            .is_none_or(|started| started.elapsed() >= self.jwks_refetch_interval);
        if may_fetch {
            kept.last_fetch = Some(Instant::now());
            match self.fetch_jwks(jwks_uri).await {
                Ok(set) => kept.set = Some((Arc::new(set), Instant::now())),
                Err(error) if kept.set.is_some() => {
                    warn!(
                        provider,
                        error = %error.display_chain(),
                        "failed to fetch the JWKS again; using the kept set"
                    );
                }
                Err(error) => return Err(error),
            }
        }
        kept.set
            .as_ref()
            .and_then(|(set, _)| find_key(set, kid))
            .cloned()
            .ok_or_else(|| sign_in_failed("the provider has no key for the ID token".into()))
    }

    async fn fetch_jwks(&self, jwks_uri: &str) -> Result<JwkSet, ApiError> {
        let response = self
            .client
            .get(jwks_uri)
            .send()
            .await
            .map_err(|error| sign_in_failed(format!("the JWKS request failed: {error}")))?;
        let status = response.status();
        if !status.is_success() {
            return Err(sign_in_failed(format!(
                "the JWKS endpoint answered {status}"
            )));
        }
        response
            .json()
            .await
            .map_err(|error| sign_in_failed(format!("the JWKS is not valid: {error}")))
    }

    /// The GitHub account the access token belongs to. Its subject is the
    /// numeric `id`, which stays when the account is renamed.
    async fn github_identity(
        &self,
        provider: &IdentityProvider,
        user_endpoint: &str,
        access_token: &str,
    ) -> Result<ProviderIdentity, ApiError> {
        let response = self
            .client
            .get(user_endpoint)
            .bearer_auth(access_token)
            .header(header::ACCEPT, "application/vnd.github+json")
            .header(header::USER_AGENT, GITHUB_USER_AGENT)
            .send()
            .await
            .map_err(|error| sign_in_failed(format!("the GitHub user request failed: {error}")))?;
        let status = response.status();
        if !status.is_success() {
            return Err(sign_in_failed(format!(
                "the GitHub user endpoint answered {status}"
            )));
        }
        let user: GithubUser = response
            .json()
            .await
            .map_err(|_| sign_in_failed("the GitHub user is not valid JSON".into()))?;
        Ok(ProviderIdentity {
            provider: provider.id.clone(),
            subject: user.id.to_string(),
            email: user.email,
        })
    }
}

/// The token endpoint's answer. It has no `Debug`, so its tokens cannot reach
/// a log line.
#[derive(Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
    id_token: Option<String>,
}

#[derive(Deserialize)]
struct IdTokenClaims {
    sub: String,
    /// A string or an array of strings; `jsonwebtoken` has checked that it
    /// names this client.
    aud: serde_json::Value,
    azp: Option<String>,
    nonce: Option<String>,
    email: Option<String>,
}

#[derive(Deserialize)]
struct GithubUser {
    id: u64,
    email: Option<String>,
}

fn sign_in_failed(step: String) -> ApiError {
    ApiError::SignInFailed { step }
}

fn now_secs() -> i64 {
    bosun_common::time::unix_secs(SystemTime::now())
}

/// The key `kid` names. A token without a `kid` takes the only key of a set
/// that has one.
fn find_key<'a>(set: &'a JwkSet, kid: Option<&str>) -> Option<&'a Jwk> {
    match kid {
        Some(kid) => set.find(kid),
        None if set.keys.len() == 1 => set.keys.first(),
        None => None,
    }
}

/// `return_to` when it is a path on this origin, and `/` otherwise. A path
/// starts with one `/`; `//host` and `/\host` lead browsers to another host.
fn same_origin_path(return_to: Option<&str>) -> String {
    match return_to {
        Some(path)
            if path.starts_with('/')
                && !path.starts_with("//")
                && path.len() <= MAX_RETURN_TO_BYTES
                && path
                    .bytes()
                    .all(|byte| byte.is_ascii_graphic() && byte != b'\\') =>
        {
            path.to_string()
        }
        _ => "/".to_string(),
    }
}

/// A provider's `error` value as a log line may name it: the value when it is
/// a short word of `[A-Za-z0-9_.-]`, as OAuth error codes are, and `invalid`
/// otherwise, so a crafted callback cannot write into the log.
fn loggable_provider_error(error: &str) -> &str {
    let plain = !error.is_empty()
        && error.len() <= MAX_PROVIDER_ERROR_CHARS
        && error
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'));
    if plain { error } else { "invalid" }
}

/// The value of the cookie `name` the request carries, if any.
fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(cookie, _)| *cookie == name)
        .map(|(_, value)| value)
}

/// The `bosun_session` token the request's cookies carry, if any.
pub(crate) fn session_token(headers: &HeaderMap) -> Option<&str> {
    cookie(headers, SESSION_COOKIE)
}

/// The use of the request's `bosun_session` token: the user it signs in,
/// and whether this use was recorded. Every route that needs a signed-in
/// user calls this, so each use of a token counts toward keeping it.
pub(crate) async fn signed_in_user(
    directory: &Directory,
    headers: &HeaderMap,
) -> Result<TokenUse, ApiError> {
    let token = session_token(headers).ok_or(ApiError::Unauthenticated)?;
    directory
        .use_auth_token(&token_hash(token), now_secs())
        .await?
        .ok_or(ApiError::Unauthenticated)
}

/// The `Set-Cookie` value that keeps `token` in the browser for 30 days.
fn session_cookie(token: &str) -> String {
    format!(
        "{SESSION_COOKIE}={token}; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age={SESSION_MAX_AGE_SECS}"
    )
}

/// Set by an extractor when the request's token use was recorded. The
/// token stays valid for 30 days from its last use, so the cookie is set
/// again with a fresh `Max-Age` whenever a use is recorded.
#[derive(Clone, Default)]
pub(crate) struct SessionRefresh(Arc<AtomicBool>);

impl SessionRefresh {
    pub(crate) fn request(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Sets the `bosun_session` cookie again on the response when a route
/// recorded a use of the request's token.
pub(crate) async fn refresh_session_cookie(mut request: Request, next: Next) -> Response {
    let token = session_token(request.headers()).map(str::to_string);
    let refresh = SessionRefresh::default();
    request.extensions_mut().insert(refresh.clone());
    let mut response = next.run(request).await;
    if let Some(token) = token
        && refresh.0.load(Ordering::Relaxed)
        && let Ok(cookie) = HeaderValue::from_str(&session_cookie(&token))
    {
        response.headers_mut().append(header::SET_COOKIE, cookie);
    }
    response
}

/// A 302 to `location` that sets `cookies`.
fn found(location: &str, cookies: &[String]) -> Response {
    let mut response = StatusCode::FOUND.into_response();
    let location =
        HeaderValue::from_str(location).unwrap_or_else(|_| HeaderValue::from_static("/"));
    response.headers_mut().insert(header::LOCATION, location);
    for cookie in cookies {
        if let Ok(cookie) = HeaderValue::from_str(cookie) {
            response.headers_mut().append(header::SET_COOKIE, cookie);
        }
    }
    response
}

fn sign_in_cookie(value: &str, max_age_secs: i64) -> String {
    format!(
        "{SIGN_IN_COOKIE}={value}; HttpOnly; Secure; SameSite=Lax; Path={SIGN_IN_COOKIE_PATH}; Max-Age={max_age_secs}"
    )
}

/// The query of a sign-in start.
#[derive(Deserialize, JsonSchema)]
pub(crate) struct SignInStartQuery {
    /// An invitation code, for a person who has no account yet.
    invitation: Option<String>,
    /// The path to open after sign-in. Anything but a path on this origin
    /// becomes `/`.
    return_to: Option<String>,
}

/// Starts a sign-in through `provider`: seals it into the browser's
/// `bosun_sign_in` cookie and redirects the browser to the provider. A second
/// start, such as in another tab, replaces the cookie, so the first tab's
/// sign-in fails and that person starts again.
#[instrument(skip_all, fields(provider = %provider))]
pub(crate) async fn start(
    State(state): State<Arc<AppState>>,
    ApiPath(provider): ApiPath<String>,
    ApiQuery(query): ApiQuery<SignInStartQuery>,
) -> Result<Response, ApiError> {
    let provider =
        state
            .identity_providers
            .get(&provider)
            .ok_or_else(|| ApiError::ProviderNotFound {
                provider: provider.clone(),
            })?;
    if query
        .invitation
        .as_ref()
        .is_some_and(|code| code.len() > MAX_INVITATION_BYTES)
    {
        return Err(ApiError::InvitationInvalid);
    }
    let (url, sealed) =
        state
            .sign_in
            .begin(provider, query.invitation, query.return_to.as_deref())?;
    Ok(found(&url, &[sign_in_cookie(&sealed, SIGN_IN_TTL_SECS)]))
}

/// The query a provider sends the browser back with. It has no `Debug`, so
/// its code cannot reach a log line.
#[derive(Deserialize)]
pub(crate) struct SignInCallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

/// Finishes a sign-in. The browser opens this route, so a failure redirects
/// to the sign-in page with the error's code instead of answering JSON.
/// Every answer clears `bosun_sign_in`, so a browser uses a started sign-in
/// once. Nothing is kept here to refuse a replay: a replay within the ten
/// minutes needs the same browser's cookie and an unused authorization code,
/// and the provider refuses a used code.
#[instrument(skip_all, fields(provider = %provider))]
pub(crate) async fn callback(
    State(state): State<Arc<AppState>>,
    ApiPath(provider): ApiPath<String>,
    headers: HeaderMap,
    ApiQuery(query): ApiQuery<SignInCallbackQuery>,
) -> Response {
    let clear = sign_in_cookie("", 0);
    let checked = match check_callback(&state, &provider, &headers, query) {
        Ok(checked) => checked,
        Err(error) => {
            // The browser or whoever sent it here caused these failures, so
            // they are refusals, not faults of the control plane.
            let code = error.code();
            warn!(code, error = %(&error).display_chain(), "sign-in refused");
            return found(&format!("/signin?error={code}"), &[clear]);
        }
    };
    match finish(&state, &headers, checked).await {
        Ok((token, return_to)) => found(&return_to, &[clear, session_cookie(token.as_str())]),
        Err(error) => {
            error.log();
            found(&format!("/signin?error={}", error.code()), &[clear])
        }
    }
}

/// A callback that belongs to the sign-in its browser started.
struct CheckedCallback<'a> {
    provider: &'a IdentityProvider,
    pending: PendingSignIn,
    code: String,
}

/// Checks that the provider sent a code, and that the browser's
/// `bosun_sign_in` cookie is one this control plane sealed, unexpired, for
/// this provider and the query's `state`.
fn check_callback<'a>(
    state: &'a AppState,
    provider: &str,
    headers: &HeaderMap,
    query: SignInCallbackQuery,
) -> Result<CheckedCallback<'a>, ApiError> {
    let provider =
        state
            .identity_providers
            .get(provider)
            .ok_or_else(|| ApiError::ProviderNotFound {
                provider: provider.to_string(),
            })?;
    if let Some(error) = query.error {
        return Err(sign_in_failed(format!(
            "the provider refused the sign-in: {}",
            loggable_provider_error(&error)
        )));
    }
    let pending = cookie(headers, SIGN_IN_COOKIE)
        .and_then(|value| state.sign_in.open(value))
        .ok_or_else(|| sign_in_failed("the browser has no sign-in in progress".into()))?;
    if pending.expires_at_secs <= now_secs() {
        return Err(sign_in_failed("the sign-in expired".into()));
    }
    if query.state.as_deref() != Some(pending.state.as_str()) {
        return Err(sign_in_failed(
            "the state is not the one this browser's sign-in sent".into(),
        ));
    }
    if pending.provider != provider.id {
        return Err(sign_in_failed(
            "this browser's sign-in is with another provider".into(),
        ));
    }
    let code = query
        .code
        .ok_or_else(|| sign_in_failed("the provider sent no code".into()))?;
    Ok(CheckedCallback {
        provider,
        pending,
        code,
    })
}

/// The provider's account and the user it signs in. Returns the new token
/// and the path to open.
async fn finish(
    state: &AppState,
    headers: &HeaderMap,
    checked: CheckedCallback<'_>,
) -> Result<(AuthToken, String), ApiError> {
    let CheckedCallback {
        provider,
        pending,
        code,
    } = checked;
    let identity = match &provider.endpoints {
        ProviderEndpoints::Oidc {
            issuer,
            token_endpoint,
            jwks_uri,
            ..
        } => {
            let tokens = state
                .sign_in
                .exchange_code(provider, token_endpoint, &code, &pending.code_verifier)
                .await?;
            let id_token = tokens
                .id_token
                .ok_or_else(|| sign_in_failed("the token response has no ID token".into()))?;
            state
                .sign_in
                .oidc_identity(provider, issuer, jwks_uri, &id_token, &pending.nonce)
                .await?
        }
        ProviderEndpoints::Github {
            token_endpoint,
            user_endpoint,
            ..
        } => {
            let tokens = state
                .sign_in
                .exchange_code(provider, token_endpoint, &code, &pending.code_verifier)
                .await?;
            let access_token = tokens
                .access_token
                .ok_or_else(|| sign_in_failed("the token response has no access token".into()))?;
            state
                .sign_in
                .github_identity(provider, user_endpoint, &access_token)
                .await?
        }
    };
    let token = AuthToken::generate()?;
    match state
        .directory
        .sign_in(&identity, pending.invitation.as_deref(), &token.hash())
        .await?
    {
        SignInOutcome::SignedIn { user_id } => {
            info!(user_id = %user_id, "signed in");
            // The browser's earlier token is replaced by the new cookie, so
            // it is forgotten rather than left usable.
            if let Some(earlier) = session_token(headers)
                && let Err(error) = state
                    .directory
                    .delete_auth_token(&token_hash(earlier))
                    .await
            {
                warn!(error = %error.display_chain(), "failed to forget the browser's earlier sign-in token");
            }
            Ok((token, pending.return_to))
        }
        SignInOutcome::InvitationRequired => Err(ApiError::InvitationRequired),
        SignInOutcome::InvitationInvalid => Err(ApiError::InvitationInvalid),
    }
}

/// Whether an invitation can still make an account.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct InvitationStatus {
    /// True when the invitation is unused and unexpired.
    pub valid: bool,
}

/// Tells the front end, before sign-in, whether an invitation link still
/// works. It needs no sign-in, so it says nothing about the invitation but
/// `valid`.
#[instrument(skip_all)]
pub(crate) async fn invitation(
    State(state): State<Arc<AppState>>,
    ApiPath(code): ApiPath<String>,
) -> Result<Json<InvitationStatus>, ApiError> {
    let valid =
        code.len() <= MAX_INVITATION_BYTES && state.directory.invitation_valid(&code).await?;
    Ok(Json(InvitationStatus { valid }))
}

/// The signed-in user, the accounts that sign them in and their teams.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct Me {
    pub user: User,
    pub identities: Vec<UserIdentity>,
    pub teams: Vec<UserTeam>,
}

/// Tells the front end who is signed in.
#[instrument(skip_all, fields(user_id = %user_id))]
pub(crate) async fn me(
    State(state): State<Arc<AppState>>,
    SignedIn { user_id }: SignedIn,
) -> Result<Json<Me>, ApiError> {
    // A token's user cannot be removed while the token is kept, so a
    // missing user means the token went with it.
    let user = state
        .directory
        .user(&user_id)
        .await?
        .ok_or(ApiError::Unauthenticated)?;
    let identities = state.directory.identities(&user_id).await?;
    let teams = state.directory.user_teams(&user_id).await?;
    Ok(Json(Me {
        user,
        identities,
        teams,
    }))
}

/// Signs the browser out: forgets its token, if it has one, and clears the
/// cookie.
#[instrument(skip_all)]
pub(crate) async fn sign_out(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    if let Some(token) = session_token(&headers) {
        state
            .directory
            .delete_auth_token(&token_hash(token))
            .await?;
    }
    Ok((
        StatusCode::NO_CONTENT,
        [(
            header::SET_COOKIE,
            format!("{SESSION_COOKIE}=; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age=0"),
        )],
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use axum::Form;
    use axum::Router;
    use axum::routing::get;
    use axum::routing::post;
    use bosun_store::auth_token::UNUSED_TOKEN_LIMIT_SECS;
    use bosun_store::invitation::invitation_hash;
    use bosun_test_support::capture_logs;
    use jsonwebtoken::EncodingKey;
    use jsonwebtoken::Header;
    use serde_json::Value;
    use serde_json::json;
    use tokio::net::TcpListener;

    use super::*;
    use crate::api::tests::TestState;
    use crate::api::tests::error_code;
    use crate::api::tests::serve;
    use crate::api::tests::test_state_with;
    use crate::identity::IdentityProviders;
    use crate::identity::tests::github_settings;
    use crate::identity::tests::oidc_settings;

    const PUBLIC_URL: &str = "https://bosun.test";
    const KEY_A_PEM: &str = include_str!("../testdata/sign_in_key_a.pem");
    const KEY_A_N: &str = "qOLoCbYZZx_e96BfN38sqMk8pqz9PzwjxWfOaJ2QELLeWRxJWvxdcLtNhTyQASdo6zHPMGIsU7iuqFXeIsoa7Dl6QDpq7BFZPLKYd6toWyTcYWDuAp_AgiT-TtNIDuoooI9Aji8xgl3XTwMnXSYuYUeyF-AVmlyKj55IvJKlDc92xrUiQ6nQC5Zck6tLi_d-BDmcNCEGoN5Egzn2ccop1FSBOt71RjO7Sv-4nSglTOIp-41iRJrsKkcTMTHL0wKmPOC7Rw63CnQFw9lDG94leeL9JS6tKISuKfv8j9zLZycLxOi9uYUT9W_p3Rjpa77CfgdiyNgrSTulbYnfNrcLTQ";
    const KEY_B_PEM: &str = include_str!("../testdata/sign_in_key_b.pem");
    const KEY_B_N: &str = "u2uH39PFR_GKCFFtEVALzYPzK1GhDOvlt-srKburmOJGMa233oWT0zA1FsSduIyihgLtnidob-Rz2Ef_hGHA41a_o4W1L2LPf4OlHHZgGtsZQlZIg38G1Iv0I0NhCIwNWzBKMreMPM3G-MNvi1ydW5b3mgkC3NJ3EuyQJnHRzpojXIPKgc2mxzx8pnvLyGyMTLzkI-EDjgg50ptdHW2zKP8GKLYHQJhC7MhCs0vwAwKwUOA46T71ZfJXMh4kMeWazOj5YdgYYI-Kirok4O-HQOQK_6SrZdMkIkdrWsTIxpsKAGrxA4SVzK2y1ZXABcZn__e0Z5wMXQ9O80vqiNF4BQ";
    const GITHUB_ACCESS_TOKEN: &str = "gho_stub";
    const GITHUB_USER_ID: u64 = 4242;

    fn jwk(kid: &str, n: &str) -> Value {
        json!({"kty": "RSA", "kid": kid, "use": "sig", "alg": "RS256", "n": n, "e": "AQAB"})
    }

    /// One stub server for an OpenID provider (discovery, JWKS and token
    /// endpoint) and for GitHub (token endpoint and `/user`).
    #[derive(Clone)]
    struct Stub {
        url: String,
        /// The ID token the next token request answers with.
        id_token: Arc<Mutex<String>>,
        jwks: Arc<Mutex<Value>>,
        jwks_fetches: Arc<AtomicUsize>,
        /// When set, the JWKS endpoint answers 500.
        jwks_failing: Arc<AtomicBool>,
        token_forms: Arc<Mutex<Vec<HashMap<String, String>>>>,
    }

    impl Stub {
        async fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr: SocketAddr = listener.local_addr().unwrap();
            let stub = Stub {
                url: format!("http://{addr}"),
                id_token: Arc::default(),
                jwks: Arc::new(Mutex::new(json!({"keys": [jwk("key-a", KEY_A_N)]}))),
                jwks_fetches: Arc::default(),
                jwks_failing: Arc::default(),
                token_forms: Arc::default(),
            };
            let app = Router::new()
                .route(
                    "/.well-known/openid-configuration",
                    get(|State(stub): State<Stub>| async move {
                        Json(json!({
                            "issuer": stub.url,
                            "authorization_endpoint": format!("{}/authorize", stub.url),
                            "token_endpoint": format!("{}/token", stub.url),
                            "jwks_uri": format!("{}/jwks", stub.url),
                        }))
                    }),
                )
                .route(
                    "/jwks",
                    get(|State(stub): State<Stub>| async move {
                        stub.jwks_fetches.fetch_add(1, Ordering::SeqCst);
                        // Long enough for requests at the same time to
                        // overlap the fetch.
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        if stub.jwks_failing.load(Ordering::SeqCst) {
                            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                        }
                        Json(stub.jwks.lock().unwrap().clone()).into_response()
                    }),
                )
                .route(
                    "/token",
                    post(
                        |State(stub): State<Stub>, Form(form): Form<HashMap<String, String>>| async move {
                            stub.token_forms.lock().unwrap().push(form);
                            let id_token = stub.id_token.lock().unwrap().clone();
                            Json(json!({"access_token": "at", "token_type": "Bearer", "id_token": id_token}))
                        },
                    ),
                )
                .route(
                    "/login/oauth/access_token",
                    post(
                        |State(stub): State<Stub>, Form(form): Form<HashMap<String, String>>| async move {
                            stub.token_forms.lock().unwrap().push(form);
                            Json(json!({"access_token": GITHUB_ACCESS_TOKEN, "token_type": "bearer"}))
                        },
                    ),
                )
                .route(
                    "/user",
                    get(|headers: HeaderMap| async move {
                        let bearer = format!("Bearer {GITHUB_ACCESS_TOKEN}");
                        if headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok())
                            != Some(bearer.as_str())
                        {
                            return StatusCode::UNAUTHORIZED.into_response();
                        }
                        Json(json!({"id": GITHUB_USER_ID, "login": "ada", "email": null}))
                            .into_response()
                    }),
                )
                .with_state(stub.clone());
            tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            stub
        }

        fn issue(&self, id_token: String) {
            *self.id_token.lock().unwrap() = id_token;
        }
    }

    /// A control plane with the providers `corp` (OpenID) and `gh` (GitHub),
    /// both served by one stub.
    struct Harness {
        state: TestState,
        stub: Stub,
        base: String,
        http: reqwest::Client,
    }

    async fn harness() -> Harness {
        harness_with_refetch_interval(JWKS_REFETCH_INTERVAL).await
    }

    async fn harness_with_refetch_interval(interval: Duration) -> Harness {
        let stub = Stub::start().await;
        let providers = IdentityProviders::discover(
            &reqwest::Client::new(),
            vec![oidc_settings("corp", &stub.url), github_settings("gh")],
            &stub.url,
            &stub.url,
        )
        .await;
        let mut sign_in = SignIn::new(reqwest::Client::new(), Some(PUBLIC_URL.into())).unwrap();
        sign_in.jwks_refetch_interval = interval;
        let state = test_state_with(None, providers, sign_in).await;
        let addr = serve((*state).clone()).await;
        Harness {
            state,
            stub,
            base: format!("http://{addr}"),
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
        }
    }

    fn location(response: &reqwest::Response) -> String {
        response.headers()[header::LOCATION]
            .to_str()
            .unwrap()
            .to_string()
    }

    /// The `Set-Cookie` header of the answer that sets `name`.
    fn set_cookie(response: &reqwest::Response, name: &str) -> Option<String> {
        response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|value| value.to_str().unwrap().to_string())
            .find(|cookie| cookie.starts_with(&format!("{name}=")))
    }

    /// The value a `Set-Cookie` header sets.
    fn cookie_value(set_cookie: &str) -> String {
        let (_, rest) = set_cookie.split_once('=').unwrap();
        rest.split(';').next().unwrap().to_string()
    }

    fn query_value(url: &str, name: &str) -> Option<String> {
        reqwest::Url::parse(url)
            .unwrap()
            .query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    }

    fn sign(pem: &str, kid: &str, claims: &Value) -> String {
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some(kid.into());
        jsonwebtoken::encode(
            &header,
            claims,
            &EncodingKey::from_rsa_pem(pem.as_bytes()).unwrap(),
        )
        .unwrap()
    }

    /// A sign-in a browser started: the provider URL it was sent to and its
    /// `bosun_sign_in` cookie.
    struct Started {
        url: String,
        cookie: String,
    }

    impl Started {
        fn state(&self) -> String {
            query_value(&self.url, "state").unwrap()
        }
    }

    impl Harness {
        async fn start(&self, provider: &str, query: &str) -> Started {
            let response = self
                .http
                .get(format!(
                    "{}/api/v1/auth/start/{provider}?{query}",
                    self.base
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::FOUND);
            let cookie = set_cookie(&response, SIGN_IN_COOKIE).expect("a sign-in cookie");
            Started {
                url: location(&response),
                cookie: cookie_value(&cookie),
            }
        }

        /// The provider sending a browser back with `state`, the browser
        /// carrying the sign-in cookie `cookie`.
        async fn callback(
            &self,
            provider: &str,
            state: &str,
            cookie: Option<&str>,
        ) -> reqwest::Response {
            let mut request = self.http.get(format!(
                "{}/api/v1/auth/callback/{provider}?code=the-code&state={state}",
                self.base
            ));
            if let Some(cookie) = cookie {
                request = request.header(header::COOKIE, format!("{SIGN_IN_COOKIE}={cookie}"));
            }
            request.send().await.unwrap()
        }

        /// The provider sending back the browser that started `started`.
        async fn finish(&self, provider: &str, started: &Started) -> reqwest::Response {
            self.callback(provider, &started.state(), Some(&started.cookie))
                .await
        }

        /// Claims the stub's provider signs for subject `sub` in the sign-in
        /// `started`.
        fn claims(&self, sub: &str, started: &Started) -> Value {
            json!({
                "iss": self.stub.url,
                "aud": "client",
                "sub": sub,
                "iat": now_secs(),
                "exp": now_secs() + 600,
                "nonce": query_value(&started.url, "nonce").unwrap(),
                "email": "ada@example.com",
            })
        }

        /// Runs a full OpenID sign-in, where the provider signs `claims`
        /// edited by `edit`, and returns the callback's answer.
        async fn oidc_sign_in(
            &self,
            sub: &str,
            query: &str,
            edit: impl FnOnce(&mut Value),
            sign_with: (&str, &str),
        ) -> reqwest::Response {
            let started = self.start("corp", query).await;
            let mut claims = self.claims(sub, &started);
            edit(&mut claims);
            let (pem, kid) = sign_with;
            self.stub.issue(sign(pem, kid, &claims));
            self.finish("corp", &started).await
        }

        async fn known_user(&self, provider: &str, subject: &str) {
            self.state
                .test_store
                .database
                .app
                .execute(
                    "INSERT INTO users (id, email, created_at_secs) VALUES ('user-1', NULL, 0)",
                    &[],
                )
                .await
                .unwrap();
            self.state
                .test_store
                .database
                .app
                .execute(
                    "INSERT INTO identities (user_id, provider, subject) VALUES ('user-1', $1, $2)",
                    &[&provider, &subject],
                )
                .await
                .unwrap();
        }

        async fn count(&self, table: &str) -> i64 {
            self.state
                .test_store
                .database
                .app
                .query_one(&format!("SELECT COUNT(*) FROM {table}"), &[])
                .await
                .unwrap()
                .get(0)
        }

        /// The token in a sign-in answer's `bosun_session` cookie, after
        /// checking the cookie's attributes.
        fn session_cookie_token(response: &reqwest::Response) -> String {
            let cookie = set_cookie(response, SESSION_COOKIE).expect("a session cookie");
            assert!(
                cookie.ends_with("; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age=2592000"),
                "{cookie}"
            );
            cookie_value(&cookie)
        }

        async fn assert_refused(&self, response: reqwest::Response, code: &str) {
            assert_eq!(response.status(), StatusCode::FOUND);
            assert_eq!(location(&response), format!("/signin?error={code}"));
            assert_eq!(set_cookie(&response, SESSION_COOKIE), None);
            assert_sign_in_cookie_cleared(&response);
            assert_eq!(self.count("auth_tokens").await, 0);
        }
    }

    fn assert_sign_in_cookie_cleared(response: &reqwest::Response) {
        assert_eq!(
            set_cookie(response, SIGN_IN_COOKIE).as_deref(),
            Some(
                "bosun_sign_in=; HttpOnly; Secure; SameSite=Lax; Path=/api/v1/auth/callback; Max-Age=0"
            )
        );
    }

    fn no_edit(_: &mut Value) {}

    const KEY_A: (&str, &str) = (KEY_A_PEM, "key-a");

    #[tokio::test]
    async fn an_oidc_start_redirects_to_the_provider_with_pkce_state_and_nonce() {
        let harness = harness().await;
        let response = harness
            .http
            .get(format!("{}/api/v1/auth/start/corp", harness.base))
            .send()
            .await
            .unwrap();
        let cookie = set_cookie(&response, SIGN_IN_COOKIE).unwrap();
        assert!(
            cookie.ends_with(
                "; HttpOnly; Secure; SameSite=Lax; Path=/api/v1/auth/callback; Max-Age=600"
            ),
            "{cookie}"
        );
        let url = location(&response);
        assert!(url.starts_with(&format!("{}/authorize?", harness.stub.url)));
        assert_eq!(query_value(&url, "response_type").as_deref(), Some("code"));
        assert_eq!(query_value(&url, "client_id").as_deref(), Some("client"));
        assert_eq!(
            query_value(&url, "redirect_uri").as_deref(),
            Some("https://bosun.test/api/v1/auth/callback/corp")
        );
        assert_eq!(query_value(&url, "scope").as_deref(), Some("openid"));
        assert_eq!(
            query_value(&url, "code_challenge_method").as_deref(),
            Some("S256")
        );
        assert!(query_value(&url, "code_challenge").is_some());
        assert_eq!(query_value(&url, "state").unwrap().len(), 32);
        assert_eq!(query_value(&url, "nonce").unwrap().len(), 32);
    }

    #[tokio::test]
    async fn a_github_start_sends_no_nonce() {
        let harness = harness().await;
        let started = harness.start("gh", "").await;
        assert!(
            started
                .url
                .starts_with(&format!("{}/login/oauth/authorize?", harness.stub.url))
        );
        assert_eq!(query_value(&started.url, "nonce"), None);
    }

    #[tokio::test]
    async fn an_unknown_provider_is_not_found() {
        let harness = harness().await;
        let response = harness
            .http
            .get(format!("{}/api/v1/auth/start/nobody", harness.base))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(error_code(response).await, "provider_not_found");
    }

    #[tokio::test]
    async fn a_known_oidc_identity_signs_in_with_a_cookie_and_a_kept_token() {
        let harness = harness().await;
        harness.known_user("corp", "sub-1").await;

        let started = harness.start("corp", "return_to=%2Fwork%3Ftab%3D1").await;
        let claims = harness.claims("sub-1", &started);
        harness.stub.issue(sign(KEY_A_PEM, "key-a", &claims));
        let response = harness.finish("corp", &started).await;

        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(location(&response), "/work?tab=1");
        assert_sign_in_cookie_cleared(&response);
        let token = Harness::session_cookie_token(&response);
        let row = harness
            .state
            .directory
            .auth_token(&token_hash(&token))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.user_id, "user-1");
        let form = harness.stub.token_forms.lock().unwrap()[0].clone();
        assert_eq!(form["grant_type"], "authorization_code");
        assert_eq!(form["code"], "the-code");
        assert_eq!(form["client_secret"], "secret");
        assert_eq!(
            form["redirect_uri"],
            "https://bosun.test/api/v1/auth/callback/corp"
        );
        assert_eq!(
            code_challenge(&form["code_verifier"]),
            query_value(&started.url, "code_challenge").unwrap()
        );
    }

    #[tokio::test]
    async fn a_known_github_identity_signs_in_by_its_numeric_id() {
        let harness = harness().await;
        harness.known_user("gh", &GITHUB_USER_ID.to_string()).await;

        let started = harness.start("gh", "").await;
        let response = harness.finish("gh", &started).await;

        assert_eq!(location(&response), "/");
        let token = Harness::session_cookie_token(&response);
        assert!(
            harness
                .state
                .directory
                .auth_token(&token_hash(&token))
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn a_new_sign_in_forgets_the_browsers_earlier_token() {
        let harness = harness().await;
        harness.known_user("gh", &GITHUB_USER_ID.to_string()).await;
        let first = harness.start("gh", "").await;
        let earlier = Harness::session_cookie_token(&harness.finish("gh", &first).await);

        let second = harness.start("gh", "").await;
        let response = harness
            .http
            .get(format!(
                "{}/api/v1/auth/callback/gh?code=the-code&state={}",
                harness.base,
                second.state()
            ))
            .header(
                header::COOKIE,
                format!(
                    "{SESSION_COOKIE}={earlier}; {SIGN_IN_COOKIE}={}",
                    second.cookie
                ),
            )
            .send()
            .await
            .unwrap();

        let token = Harness::session_cookie_token(&response);
        let directory = &harness.state.directory;
        assert!(
            directory
                .auth_token(&token_hash(&token))
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(
            directory.auth_token(&token_hash(&earlier)).await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn an_unknown_identity_needs_a_valid_invitation_and_creates_no_user() {
        let harness = harness().await;
        for (query, code) in [
            ("", "invitation_required"),
            (
                "invitation=abcdefghijklmnopqrstuvwxyz",
                "invitation_invalid",
            ),
        ] {
            let response = harness.oidc_sign_in("sub-new", query, no_edit, KEY_A).await;
            harness.assert_refused(response, code).await;
        }
        assert_eq!(harness.count("users").await, 0);
        assert_eq!(harness.count("identities").await, 0);
    }

    #[tokio::test]
    async fn a_first_sign_in_with_an_invitation_creates_the_user_and_signs_in() {
        let harness = harness().await;
        let code = harness
            .state
            .directory
            .create_service_invitation(7)
            .await
            .unwrap();
        let query = format!("invitation={}&return_to=%2Fwork", code.as_str());

        let response = harness
            .oidc_sign_in("sub-new", &query, no_edit, KEY_A)
            .await;

        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(location(&response), "/work");
        let token = Harness::session_cookie_token(&response);
        let row = harness
            .state
            .directory
            .auth_token(&token_hash(&token))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            harness
                .state
                .directory
                .user_by_identity("corp", "sub-new")
                .await
                .unwrap(),
            Some(row.user_id)
        );

        let again = harness
            .oidc_sign_in("sub-other", &query, no_edit, KEY_A)
            .await;
        assert_eq!(location(&again), "/signin?error=invitation_invalid");
        assert_eq!(set_cookie(&again, SESSION_COOKIE), None);
        assert_eq!(harness.count("users").await, 1);
        assert_eq!(harness.count("auth_tokens").await, 1);
    }

    #[tokio::test]
    async fn no_log_line_holds_a_sign_ins_code_token_or_email() {
        let logs = capture_logs();
        let harness = harness().await;
        let unique = uuid::Uuid::new_v4();
        let email = format!("ada-{unique}@example.com");
        let provider_code = format!("code-{unique}");
        let invitation = harness
            .state
            .directory
            .create_service_invitation(7)
            .await
            .unwrap();
        let started = harness
            .start("corp", &format!("invitation={}", invitation.as_str()))
            .await;
        let mut claims = harness.claims("sub-new", &started);
        claims["email"] = json!(email);
        let id_token = sign(KEY_A_PEM, "key-a", &claims);
        harness.stub.issue(id_token.clone());

        let response = harness
            .http
            .get(format!(
                "{}/api/v1/auth/callback/corp?code={provider_code}&state={}",
                harness.base,
                started.state()
            ))
            .header(
                header::COOKIE,
                format!("{SIGN_IN_COOKIE}={}", started.cookie),
            )
            .send()
            .await
            .unwrap();
        let token = Harness::session_cookie_token(&response);
        let me = harness.me(Some(&token)).await;
        assert_eq!(me.status(), StatusCode::OK);
        let invitation_check = harness
            .http
            .get(format!(
                "{}/api/v1/invitations/{}",
                harness.base,
                invitation.as_str()
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(invitation_check.status(), StatusCode::OK);

        let text = logs.text();
        assert!(
            text.contains("signed in"),
            "the capture holds the sign-in: {text}"
        );
        for (what, value) in [
            ("invitation code", invitation.as_str()),
            ("provider code", provider_code.as_str()),
            ("ID token", id_token.as_str()),
            ("sign-in cookie", started.cookie.as_str()),
            ("session token", token.as_str()),
            ("email", email.as_str()),
        ] {
            assert!(!text.contains(value), "a log line holds the {what}: {text}");
        }
    }

    #[tokio::test]
    async fn an_invitation_answers_whether_it_is_valid_and_nothing_else() {
        let harness = harness().await;
        let directory = &harness.state.directory;
        let valid = directory.create_service_invitation(7).await.unwrap();
        let used = directory.create_service_invitation(7).await.unwrap();
        let identity = ProviderIdentity {
            provider: "corp".into(),
            subject: "sub-1".into(),
            email: None,
        };
        directory
            .sign_in(&identity, Some(used.as_str()), b"hash-1")
            .await
            .unwrap();
        let now = now_secs();
        harness
            .state
            .test_store
            .database
            .app
            .execute(
                "INSERT INTO invitations (code_hash, kind, team_id, created_at_secs, expires_at_secs)
                 VALUES ($1, 'service', NULL, $2, $3)",
                &[&invitation_hash("expired-code"), &(now - 100), &(now - 1)],
            )
            .await
            .unwrap();
        let overlong = "a".repeat(MAX_INVITATION_BYTES + 1);

        for (code, valid) in [
            (valid.as_str(), true),
            (used.as_str(), false),
            ("expired-code", false),
            ("unknown-code", false),
            (overlong.as_str(), false),
        ] {
            let response = harness
                .http
                .get(format!("{}/api/v1/invitations/{code}", harness.base))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{code}");
            let body: Value = response.json().await.unwrap();
            assert_eq!(body, json!({"valid": valid}), "{code}");
        }
    }

    #[tokio::test]
    async fn an_overlong_invitation_is_refused_at_the_start() {
        let harness = harness().await;
        let response = harness
            .http
            .get(format!(
                "{}/api/v1/auth/start/corp?invitation={}",
                harness.base,
                "a".repeat(MAX_INVITATION_BYTES + 1)
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(error_code(response).await, "invitation_invalid");
    }

    #[tokio::test]
    async fn a_callback_without_the_sign_in_cookie_is_refused() {
        let harness = harness().await;
        harness.known_user("gh", &GITHUB_USER_ID.to_string()).await;
        let started = harness.start("gh", "").await;
        let response = harness.callback("gh", &started.state(), None).await;
        harness.assert_refused(response, "sign_in_failed").await;
    }

    #[tokio::test]
    async fn a_callback_with_another_browsers_sign_in_is_refused() {
        let harness = harness().await;
        harness.known_user("gh", &GITHUB_USER_ID.to_string()).await;
        let attacker = harness.start("gh", "").await;
        let victim = harness.start("gh", "").await;
        let response = harness
            .callback("gh", &attacker.state(), Some(&victim.cookie))
            .await;
        harness.assert_refused(response, "sign_in_failed").await;
    }

    #[tokio::test]
    async fn a_tampered_sign_in_cookie_is_refused() {
        let harness = harness().await;
        harness.known_user("gh", &GITHUB_USER_ID.to_string()).await;
        let started = harness.start("gh", "").await;
        let mut tampered = started.cookie.clone().into_bytes();
        let middle = tampered.len() / 2;
        tampered[middle] = if tampered[middle] == b'A' { b'B' } else { b'A' };
        let tampered = String::from_utf8(tampered).unwrap();
        for cookie in [tampered.as_str(), "not-a-cookie", ""] {
            let response = harness.callback("gh", &started.state(), Some(cookie)).await;
            harness.assert_refused(response, "sign_in_failed").await;
        }
    }

    #[tokio::test]
    async fn an_expired_sign_in_cookie_is_refused() {
        let harness = harness().await;
        harness.known_user("gh", &GITHUB_USER_ID.to_string()).await;
        let cookie = harness
            .state
            .sign_in
            .seal(&PendingSignIn {
                provider: "gh".into(),
                state: "the-state".into(),
                code_verifier: code_verifier(),
                nonce: String::new(),
                invitation: None,
                return_to: "/".into(),
                expires_at_secs: now_secs() - 1,
            })
            .unwrap();
        let response = harness.callback("gh", "the-state", Some(&cookie)).await;
        harness.assert_refused(response, "sign_in_failed").await;
    }

    #[tokio::test]
    async fn a_sign_in_started_with_another_provider_is_refused() {
        let harness = harness().await;
        harness.known_user("corp", "sub-1").await;
        let started = harness.start("corp", "").await;
        let response = harness.finish("gh", &started).await;
        harness.assert_refused(response, "sign_in_failed").await;
    }

    #[tokio::test]
    async fn many_starts_leave_another_browsers_sign_in_working() {
        let harness = harness().await;
        harness.known_user("gh", &GITHUB_USER_ID.to_string()).await;
        let started = harness.start("gh", "").await;
        for _ in 0..1100 {
            harness.start("gh", "").await;
        }
        let response = harness.finish("gh", &started).await;
        Harness::session_cookie_token(&response);
    }

    #[tokio::test]
    async fn an_id_token_that_fails_its_check_is_refused() {
        type Case = (&'static str, fn(&mut Value), (&'static str, &'static str));
        let cases: [Case; 6] = [
            ("bad signature", no_edit, (KEY_B_PEM, "key-a")),
            (
                "wrong aud",
                |claims| claims["aud"] = json!("someone-else"),
                KEY_A,
            ),
            (
                "several audiences without azp",
                |claims| claims["aud"] = json!(["client", "other"]),
                KEY_A,
            ),
            (
                "wrong iss",
                |claims| claims["iss"] = json!("https://elsewhere.test"),
                KEY_A,
            ),
            (
                "wrong nonce",
                |claims| claims["nonce"] = json!("another-nonce"),
                KEY_A,
            ),
            (
                "expired",
                |claims| claims["exp"] = json!(now_secs() - 3600),
                KEY_A,
            ),
        ];
        for (name, edit, key) in cases {
            let harness = harness().await;
            harness.known_user("corp", "sub-1").await;
            let response = harness.oidc_sign_in("sub-1", "", edit, key).await;
            assert_eq!(
                location(&response),
                "/signin?error=sign_in_failed",
                "{name}"
            );
            harness.assert_refused(response, "sign_in_failed").await;
        }
    }

    #[tokio::test]
    async fn several_audiences_with_this_client_as_azp_sign_in() {
        let harness = harness().await;
        harness.known_user("corp", "sub-1").await;
        let response = harness
            .oidc_sign_in(
                "sub-1",
                "",
                |claims| {
                    claims["aud"] = json!(["client", "other"]);
                    claims["azp"] = json!("client");
                },
                KEY_A,
            )
            .await;
        Harness::session_cookie_token(&response);
    }

    #[tokio::test]
    async fn a_rotated_key_is_found_by_fetching_the_jwks_again() {
        let harness = harness_with_refetch_interval(Duration::ZERO).await;
        harness.known_user("corp", "sub-1").await;
        let first = harness.oidc_sign_in("sub-1", "", no_edit, KEY_A).await;
        Harness::session_cookie_token(&first);
        *harness.stub.jwks.lock().unwrap() = json!({"keys": [jwk("key-b", KEY_B_N)]});

        let second = harness
            .oidc_sign_in("sub-1", "", no_edit, (KEY_B_PEM, "key-b"))
            .await;

        Harness::session_cookie_token(&second);
        assert_eq!(harness.stub.jwks_fetches.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn an_unknown_key_soon_after_a_fetch_does_not_fetch_again() {
        let harness = harness().await;
        harness.known_user("corp", "sub-1").await;
        let first = harness.oidc_sign_in("sub-1", "", no_edit, KEY_A).await;
        Harness::session_cookie_token(&first);

        for _ in 0..3 {
            let response = harness
                .oidc_sign_in("sub-1", "", no_edit, (KEY_B_PEM, "key-unknown"))
                .await;
            assert_eq!(location(&response), "/signin?error=sign_in_failed");
        }

        assert_eq!(harness.stub.jwks_fetches.load(Ordering::SeqCst), 1);
    }

    /// A `SignIn` and the stub's JWKS URL, for the key tests.
    async fn key_source(interval: Duration) -> (Stub, Arc<SignIn>, String) {
        let stub = Stub::start().await;
        let mut sign_in = SignIn::new(reqwest::Client::new(), Some(PUBLIC_URL.into())).unwrap();
        sign_in.jwks_refetch_interval = interval;
        let uri = format!("{}/jwks", stub.url);
        (stub, Arc::new(sign_in), uri)
    }

    /// Makes the kept set of `corp` older than `JWKS_MAX_AGE`.
    async fn age_kept_set(sign_in: &SignIn) {
        let kept = sign_in.jwks.lock().unwrap()["corp"].clone();
        let mut kept = kept.lock().await;
        let (set, _) = kept.set.take().unwrap();
        let old = Instant::now()
            .checked_sub(JWKS_MAX_AGE + Duration::from_secs(60))
            .unwrap();
        kept.set = Some((set, old));
    }

    #[tokio::test]
    async fn sign_ins_at_the_same_time_share_one_jwks_fetch() {
        let (stub, sign_in, uri) = key_source(JWKS_REFETCH_INTERVAL).await;
        let keys = futures_util::future::join_all(
            (0..5).map(|_| sign_in.signing_key("corp", &uri, Some("key-a"))),
        )
        .await;
        assert!(keys.iter().all(Result::is_ok));
        assert_eq!(stub.jwks_fetches.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_kept_key_still_verifies_when_a_refetch_fails() {
        let (stub, sign_in, uri) = key_source(Duration::ZERO).await;
        sign_in
            .signing_key("corp", &uri, Some("key-a"))
            .await
            .unwrap();
        age_kept_set(&sign_in).await;
        stub.jwks_failing.store(true, Ordering::SeqCst);

        assert!(
            sign_in
                .signing_key("corp", &uri, Some("key-a"))
                .await
                .is_ok()
        );
        assert!(
            sign_in
                .signing_key("corp", &uri, Some("key-b"))
                .await
                .is_err()
        );
        assert_eq!(stub.jwks_fetches.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn an_old_set_is_used_while_a_refetch_is_not_allowed() {
        let (stub, sign_in, uri) = key_source(JWKS_REFETCH_INTERVAL).await;
        sign_in
            .signing_key("corp", &uri, Some("key-a"))
            .await
            .unwrap();
        age_kept_set(&sign_in).await;

        assert!(
            sign_in
                .signing_key("corp", &uri, Some("key-a"))
                .await
                .is_ok()
        );
        assert_eq!(stub.jwks_fetches.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn an_old_set_is_fetched_again() {
        let (stub, sign_in, uri) = key_source(Duration::ZERO).await;
        sign_in
            .signing_key("corp", &uri, Some("key-a"))
            .await
            .unwrap();
        age_kept_set(&sign_in).await;
        *stub.jwks.lock().unwrap() = json!({"keys": [jwk("key-b", KEY_B_N)]});

        assert!(
            sign_in
                .signing_key("corp", &uri, Some("key-a"))
                .await
                .is_err()
        );
        assert_eq!(stub.jwks_fetches.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_provider_error_redirects_to_the_sign_in_page() {
        let harness = harness().await;
        let started = harness.start("corp", "").await;
        let response = harness
            .http
            .get(format!(
                "{}/api/v1/auth/callback/corp?error=access_denied&state={}",
                harness.base,
                started.state()
            ))
            .header(
                header::COOKIE,
                format!("{SIGN_IN_COOKIE}={}", started.cookie),
            )
            .send()
            .await
            .unwrap();
        harness.assert_refused(response, "sign_in_failed").await;
    }

    #[tokio::test]
    async fn sign_out_deletes_the_token_and_clears_the_cookie() {
        let harness = harness().await;
        harness.known_user("corp", "sub-1").await;
        let response = harness.oidc_sign_in("sub-1", "", no_edit, KEY_A).await;
        let token = Harness::session_cookie_token(&response);

        let response = harness
            .http
            .post(format!("{}/api/v1/auth/signout", harness.base))
            .header(
                header::COOKIE,
                format!("theme=dark; {SESSION_COOKIE}={token}"),
            )
            .send()
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
        assert!(cookie.starts_with("bosun_session=;"), "{cookie}");
        assert!(cookie.ends_with("Max-Age=0"), "{cookie}");
        assert_eq!(harness.count("auth_tokens").await, 0);
    }

    impl Harness {
        /// Signs in `user-1` (identity `corp`/`sub-1`) and returns its token.
        async fn signed_in(&self) -> String {
            self.known_user("corp", "sub-1").await;
            let token = AuthToken::generate().unwrap();
            self.state
                .directory
                .create_auth_token(&token.hash(), "user-1")
                .await
                .unwrap();
            token.as_str().to_string()
        }

        async fn me(&self, token: Option<&str>) -> reqwest::Response {
            let mut request = self.http.get(format!("{}/api/v1/me", self.base));
            if let Some(token) = token {
                request = request.header(
                    header::COOKIE,
                    format!("theme=dark; {SESSION_COOKIE}={token}"),
                );
            }
            request.send().await.unwrap()
        }

        async fn set_last_used(&self, token: &str, last_used_at_secs: i64) {
            self.state
                .test_store
                .database
                .app
                .execute(
                    "UPDATE auth_tokens SET last_used_at_secs = $2 WHERE token_hash = $1",
                    &[&token_hash(token), &last_used_at_secs],
                )
                .await
                .unwrap();
        }

        async fn last_used(&self, token: &str) -> i64 {
            self.state
                .directory
                .auth_token(&token_hash(token))
                .await
                .unwrap()
                .expect("the token is kept")
                .last_used_at_secs
        }
    }

    #[tokio::test]
    async fn me_answers_the_signed_in_user_their_identities_and_teams() {
        let harness = harness().await;
        let token = harness.signed_in().await;
        harness
            .state
            .test_store
            .database
            .app
            .batch_execute(
                "UPDATE users SET email = 'ada@example.com' WHERE id = 'user-1';
                 INSERT INTO teams (id, name, personal_of) VALUES ('t-ada', 'Personal', 'user-1');
                 INSERT INTO members (team_id, user_id, role) VALUES ('t-ada', 'user-1', 'admin');",
            )
            .await
            .unwrap();

        let response = harness.me(Some(&token)).await;

        assert_eq!(response.status(), StatusCode::OK);
        let me: Value = response.json().await.unwrap();
        assert_eq!(
            me,
            json!({
                "user": {"id": "user-1", "email": "ada@example.com"},
                "identities": [{"provider": "corp", "email": null}],
                "teams": [{"id": "t-ada", "name": "Personal", "personal": true, "role": "admin"}],
            })
        );
    }

    #[tokio::test]
    async fn me_without_a_valid_token_is_unauthenticated() {
        let harness = harness().await;
        for token in [None, Some("not-a-kept-token")] {
            let response = harness.me(token).await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{token:?}");
            assert_eq!(error_code(response).await, "unauthenticated", "{token:?}");
        }
    }

    #[tokio::test]
    async fn a_token_unused_for_thirty_days_is_refused_and_deleted() {
        let harness = harness().await;
        let token = harness.signed_in().await;
        harness
            .set_last_used(&token, now_secs() - UNUSED_TOKEN_LIMIT_SECS - 1)
            .await;

        let response = harness.me(Some(&token)).await;

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(error_code(response).await, "unauthenticated");
        assert_eq!(harness.count("auth_tokens").await, 0);
    }

    #[tokio::test]
    async fn a_request_records_the_tokens_use_at_most_once_a_minute() {
        let harness = harness().await;
        let token = harness.signed_in().await;
        let recent = now_secs() - 30;
        harness.set_last_used(&token, recent).await;

        assert_eq!(harness.me(Some(&token)).await.status(), StatusCode::OK);
        assert_eq!(harness.last_used(&token).await, recent);

        let before = now_secs();
        harness.set_last_used(&token, before - 120).await;
        assert_eq!(harness.me(Some(&token)).await.status(), StatusCode::OK);
        assert!(harness.last_used(&token).await >= before);
    }

    #[tokio::test]
    async fn sign_out_without_a_cookie_still_clears_it() {
        let harness = harness().await;
        let response = harness
            .http
            .post(format!("{}/api/v1/auth/signout", harness.base))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(response.headers().contains_key(header::SET_COOKIE));
    }

    #[test]
    fn a_sealed_sign_in_opens_only_with_the_key_that_sealed_it() {
        let sign_in = SignIn::default();
        let pending = PendingSignIn {
            provider: "gh".into(),
            state: "s".into(),
            code_verifier: "v".into(),
            nonce: "n".into(),
            invitation: Some("code".into()),
            return_to: "/work".into(),
            expires_at_secs: 1,
        };
        let sealed = sign_in.seal(&pending).unwrap();
        let opened = sign_in.open(&sealed).unwrap();
        assert_eq!(opened.state, "s");
        assert_eq!(opened.invitation.as_deref(), Some("code"));
        assert!(SignIn::default().open(&sealed).is_none());
    }

    #[test]
    fn the_largest_sign_in_cookie_fits_a_browser() {
        let sign_in = SignIn::default();
        let sealed = sign_in
            .seal(&PendingSignIn {
                provider: "a".repeat(64),
                state: "s".repeat(32),
                code_verifier: code_verifier(),
                nonce: "n".repeat(32),
                invitation: Some("i".repeat(MAX_INVITATION_BYTES)),
                // Each `"` is written as two bytes in the JSON.
                return_to: "\"".repeat(MAX_RETURN_TO_BYTES),
                expires_at_secs: i64::MAX,
            })
            .unwrap();
        assert!(sign_in_cookie(&sealed, SIGN_IN_TTL_SECS).len() < 4096);
    }

    #[test]
    fn return_to_keeps_only_a_path_on_this_origin() {
        for kept in ["/", "/work", "/sessions/s1?tab=edits#top"] {
            assert_eq!(same_origin_path(Some(kept)), kept);
        }
        let long = format!("/{}", "a".repeat(MAX_RETURN_TO_BYTES));
        for refused in [
            None,
            Some(""),
            Some("//evil"),
            Some("https://evil"),
            Some("evil"),
            Some("/\\evil"),
            Some("/a b"),
            Some("/a\r\nSet-Cookie: x=y"),
            Some("/é"),
            Some(long.as_str()),
        ] {
            assert_eq!(same_origin_path(refused), "/", "{refused:?}");
        }
    }

    #[test]
    fn a_provider_error_is_logged_only_as_a_plain_word() {
        assert_eq!(loggable_provider_error("access_denied"), "access_denied");
        assert_eq!(
            loggable_provider_error("temporarily.unavailable-2"),
            "temporarily.unavailable-2"
        );
        for crafted in [
            "",
            "a b",
            "x\nlevel=error",
            "é",
            &"a".repeat(MAX_PROVIDER_ERROR_CHARS + 1),
        ] {
            assert_eq!(loggable_provider_error(crafted), "invalid", "{crafted:?}");
        }
    }

    #[test]
    fn the_session_token_is_read_from_any_cookie_header() {
        let mut headers = HeaderMap::new();
        assert_eq!(session_token(&headers), None);
        headers.append(header::COOKIE, HeaderValue::from_static("theme=dark"));
        headers.append(
            header::COOKIE,
            HeaderValue::from_static("a=1; bosun_session=tok; b=2"),
        );
        assert_eq!(session_token(&headers), Some("tok"));
    }
}
