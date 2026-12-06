//! The identity providers people sign in with: each `[[identity_providers]]`
//! entry with the endpoints boot found for it.

use anyhow::Context;
use bosun_common::config::IdentityProtocol;
use bosun_common::config::IdentityProviderKind;
use bosun_common::config::IdentityProviderSettings;
use bosun_common::error::ErrorExt;
use bosun_common::secrets::SecretString;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use tracing::error;
use tracing::info;

use crate::mcp_oauth::fetch_metadata;

/// The base of GitHub's OAuth pages.
pub const GITHUB_WEB_URL: &str = "https://github.com";
/// The base of GitHub's REST API.
pub const GITHUB_API_URL: &str = "https://api.github.com";

/// An identity provider in service.
#[derive(Debug, Clone)]
pub struct IdentityProvider {
    pub id: String,
    pub name: String,
    pub client_id: String,
    pub client_secret: SecretString,
    pub scopes: String,
    pub endpoints: ProviderEndpoints,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderEndpoints {
    Oidc {
        issuer: String,
        authorization_endpoint: String,
        token_endpoint: String,
        jwks_uri: String,
    },
    Github {
        authorization_endpoint: String,
        token_endpoint: String,
        user_endpoint: String,
    },
}

impl ProviderEndpoints {
    pub fn kind(&self) -> IdentityProviderKind {
        match self {
            ProviderEndpoints::Oidc { .. } => IdentityProviderKind::Oidc,
            ProviderEndpoints::Github { .. } => IdentityProviderKind::Github,
        }
    }
}

/// One identity provider as the sign-in page lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct IdentityProviderSummary {
    pub id: String,
    pub kind: IdentityProviderKind,
    pub name: String,
}

/// The identity providers in service, in `serve.toml` order. A provider
/// whose discovery failed at boot is not here.
#[derive(Debug, Clone, Default)]
pub struct IdentityProviders {
    providers: Vec<IdentityProvider>,
}

impl IdentityProviders {
    /// Finds the endpoints of each provider. An `oidc` provider's come from
    /// its discovery document; a provider whose discovery fails is logged
    /// and left out until the next boot. A `github` provider's are fixed
    /// paths under `github_web_url` and `github_api_url`.
    pub async fn discover(
        client: &reqwest::Client,
        settings: Vec<IdentityProviderSettings>,
        github_web_url: &str,
        github_api_url: &str,
    ) -> Self {
        let mut providers = Vec::new();
        for setting in settings {
            let endpoints = match &setting.protocol {
                IdentityProtocol::Oidc { issuer } => match discover_oidc(client, issuer).await {
                    Ok(endpoints) => endpoints,
                    Err(error) => {
                        error!(
                            provider = %setting.id,
                            error = %error.display_chain(),
                            "identity provider discovery failed; the provider is out of service until the next boot"
                        );
                        continue;
                    }
                },
                IdentityProtocol::Github => ProviderEndpoints::Github {
                    authorization_endpoint: format!("{github_web_url}/login/oauth/authorize"),
                    token_endpoint: format!("{github_web_url}/login/oauth/access_token"),
                    user_endpoint: format!("{github_api_url}/user"),
                },
            };
            info!(provider = %setting.id, kind = ?endpoints.kind(), "identity provider in service");
            providers.push(IdentityProvider {
                id: setting.id,
                name: setting.name,
                client_id: setting.client_id,
                client_secret: setting.client_secret,
                scopes: setting.scopes,
                endpoints,
            });
        }
        Self { providers }
    }

    pub fn get(&self, id: &str) -> Option<&IdentityProvider> {
        self.providers.iter().find(|provider| provider.id == id)
    }

    pub fn summaries(&self) -> Vec<IdentityProviderSummary> {
        self.providers
            .iter()
            .map(|provider| IdentityProviderSummary {
                id: provider.id.clone(),
                kind: provider.endpoints.kind(),
                name: provider.name.clone(),
            })
            .collect()
    }
}

/// The fields of an OpenID Connect discovery document the sign-in flow uses.
#[derive(Debug, Deserialize)]
struct OpenIdConfiguration {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    jwks_uri: String,
}

/// Reads `<issuer>/.well-known/openid-configuration` and checks that the
/// document names the same issuer, as OpenID Connect Discovery 1.0 section
/// 4.3 requires.
async fn discover_oidc(
    client: &reqwest::Client,
    issuer: &str,
) -> anyhow::Result<ProviderEndpoints> {
    let url = format!(
        "{}/.well-known/openid-configuration",
        issuer.trim_end_matches('/')
    );
    let document = fetch_metadata::<OpenIdConfiguration>(client, &url)
        .await
        .context("failed to fetch the OpenID configuration")?
        .with_context(|| format!("{url} answered with an error status"))?;
    if document.issuer != issuer {
        anyhow::bail!(
            "the OpenID configuration names issuer {}, not the configured {issuer}",
            document.issuer
        );
    }
    Ok(ProviderEndpoints::Oidc {
        issuer: document.issuer,
        authorization_endpoint: document.authorization_endpoint,
        token_endpoint: document.token_endpoint,
        jwks_uri: document.jwks_uri,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use std::net::SocketAddr;

    use axum::Json;
    use axum::Router;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::get;
    use serde_json::json;
    use tokio::net::TcpListener;

    use super::*;

    /// How a stub OpenID provider answers its discovery request.
    #[derive(Clone, Copy)]
    pub(crate) enum StubDiscovery {
        /// A valid document naming the stub as its issuer.
        Valid,
        /// A valid document naming another issuer.
        OtherIssuer,
        /// A 500 answer.
        Failing,
    }

    /// Serves `/.well-known/openid-configuration` on 127.0.0.1 and returns
    /// the stub's issuer URL.
    pub(crate) async fn stub_oidc(discovery: StubDiscovery) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr: SocketAddr = listener.local_addr().unwrap();
        let issuer = format!("http://{addr}");
        let document_issuer = match discovery {
            StubDiscovery::OtherIssuer => "https://elsewhere.example.com".to_string(),
            _ => issuer.clone(),
        };
        let app = Router::new().route(
            "/.well-known/openid-configuration",
            get(move || async move {
                match discovery {
                    StubDiscovery::Failing => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
                    _ => Json(json!({
                        "issuer": document_issuer,
                        "authorization_endpoint": format!("{document_issuer}/authorize"),
                        "token_endpoint": format!("{document_issuer}/token"),
                        "jwks_uri": format!("{document_issuer}/jwks"),
                    }))
                    .into_response(),
                }
            }),
        );
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        issuer
    }

    pub(crate) fn oidc_settings(id: &str, issuer: &str) -> IdentityProviderSettings {
        IdentityProviderSettings {
            id: id.into(),
            name: format!("{id} name"),
            protocol: IdentityProtocol::Oidc {
                issuer: issuer.into(),
            },
            client_id: "client".into(),
            client_secret: SecretString::new("secret".into()),
            scopes: "openid".into(),
        }
    }

    pub(crate) fn github_settings(id: &str) -> IdentityProviderSettings {
        IdentityProviderSettings {
            id: id.into(),
            name: "GitHub".into(),
            protocol: IdentityProtocol::Github,
            client_id: "client".into(),
            client_secret: SecretString::new("secret".into()),
            scopes: "read:user".into(),
        }
    }

    async fn discover(settings: Vec<IdentityProviderSettings>) -> IdentityProviders {
        IdentityProviders::discover(
            &reqwest::Client::new(),
            settings,
            GITHUB_WEB_URL,
            GITHUB_API_URL,
        )
        .await
    }

    #[tokio::test]
    async fn discovery_keeps_the_endpoints_of_the_document() {
        let issuer = stub_oidc(StubDiscovery::Valid).await;
        let providers = discover(vec![oidc_settings("corp", &issuer)]).await;
        assert_eq!(
            providers.get("corp").unwrap().endpoints,
            ProviderEndpoints::Oidc {
                issuer: issuer.clone(),
                authorization_endpoint: format!("{issuer}/authorize"),
                token_endpoint: format!("{issuer}/token"),
                jwks_uri: format!("{issuer}/jwks"),
            }
        );
    }

    #[tokio::test]
    async fn a_document_naming_another_issuer_leaves_the_provider_out() {
        let issuer = stub_oidc(StubDiscovery::OtherIssuer).await;
        let providers = discover(vec![oidc_settings("corp", &issuer)]).await;
        assert!(providers.get("corp").is_none());
    }

    #[tokio::test]
    async fn a_failing_discovery_leaves_only_that_provider_out() {
        let failing = stub_oidc(StubDiscovery::Failing).await;
        let valid = stub_oidc(StubDiscovery::Valid).await;
        let providers = discover(vec![
            oidc_settings("down", &failing),
            oidc_settings("up", &valid),
            oidc_settings("nobody", "http://127.0.0.1:1"),
        ])
        .await;
        let ids: Vec<String> = providers.summaries().into_iter().map(|p| p.id).collect();
        assert_eq!(ids, ["up"]);
    }

    #[tokio::test]
    async fn a_github_provider_takes_the_fixed_endpoints() {
        let providers = IdentityProviders::discover(
            &reqwest::Client::new(),
            vec![github_settings("gh")],
            "http://web.test",
            "http://api.test",
        )
        .await;
        assert_eq!(
            providers.get("gh").unwrap().endpoints,
            ProviderEndpoints::Github {
                authorization_endpoint: "http://web.test/login/oauth/authorize".into(),
                token_endpoint: "http://web.test/login/oauth/access_token".into(),
                user_endpoint: "http://api.test/user".into(),
            }
        );
    }
}
