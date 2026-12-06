//! Adapter factory: the model catalogue, and the provider adapter for one
//! model call built from a model's config and its team's key.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Context;
use bosun_common::config::ModelConfig;
use bosun_store::team_store::TeamStore;

use crate::anthropic::Anthropic;
use crate::openai::OpenAi;
use crate::provider::DEFAULT_MAX_OUTPUT_TOKENS;
use crate::provider::Provider;
use crate::provider::ProviderError;

/// The providers `provider_for` builds an adapter for.
pub const SUPPORTED_PROVIDERS: [&str; 2] = ["anthropic", "openai"];

/// Build the adapter for `model`'s provider with `api_key`. The adapter
/// sends its requests through `http`, so every call shares one client.
pub fn provider_for(
    model: &ModelConfig,
    api_key: &str,
    http: &reqwest::Client,
) -> Result<Box<dyn Provider>, ProviderError> {
    let max_output_tokens = model.max_output_tokens.unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS);
    match model.provider.as_str() {
        "anthropic" => Ok(Box::new(Anthropic::new(
            http.clone(),
            &model.name,
            api_key,
            model.base_url.as_deref(),
            max_output_tokens,
            model.thinking_budget_tokens,
        ))),
        "openai" => Ok(Box::new(OpenAi::new(
            http.clone(),
            &model.name,
            api_key,
            model.base_url.as_deref(),
            max_output_tokens,
        ))),
        other => Err(ProviderError::UnsupportedProvider {
            name: other.to_string(),
        }),
    }
}

/// Why a model call has no provider.
#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error("model {model} is not configured")]
    ModelNotConfigured { model: String },
    #[error("the team has no key for {provider}")]
    NoKey { provider: String },
    #[error("internal error")]
    Internal(#[from] anyhow::Error),
}

/// The configured models, keyed by model name, and what a model call is
/// sent through.
#[derive(Clone)]
pub struct Models {
    source: Arc<Source>,
}

enum Source {
    /// Each call reads the team's key for the model's provider and builds
    /// the adapter on the shared HTTP client.
    Catalogue {
        models: HashMap<String, ModelConfig>,
        http: reqwest::Client,
    },
    /// Fixed providers by model name, used without a key. A model with no
    /// entry uses `default` when there is one.
    #[cfg(any(test, feature = "testing"))]
    Fixed {
        providers: HashMap<String, Arc<dyn Provider>>,
        default: Option<Arc<dyn Provider>>,
    },
}

impl Models {
    pub fn new(models: HashMap<String, ModelConfig>, http: reqwest::Client) -> Self {
        Self {
            source: Arc::new(Source::Catalogue { models, http }),
        }
    }

    /// Models whose calls go to `providers` by model name, or to `default`
    /// for any other model, and need no key: for tests that script the
    /// provider.
    #[cfg(any(test, feature = "testing"))]
    pub fn fixed(
        providers: HashMap<String, Arc<dyn Provider>>,
        default: Option<Arc<dyn Provider>>,
    ) -> Self {
        Self {
            source: Arc::new(Source::Fixed { providers, default }),
        }
    }

    /// The provider of `model`, or None when the model is not configured.
    pub fn provider_of(&self, model: &str) -> Option<&str> {
        match &*self.source {
            Source::Catalogue { models, .. } => {
                models.get(model).map(|config| config.provider.as_str())
            }
            #[cfg(any(test, feature = "testing"))]
            Source::Fixed { providers, default } => providers
                .get(model)
                .or(default.as_ref())
                .map(|provider| provider.name()),
        }
    }

    pub fn contains(&self, model: &str) -> bool {
        self.provider_of(model).is_some()
    }

    /// The providers of the configured models, each once.
    pub fn providers(&self) -> BTreeSet<&str> {
        match &*self.source {
            Source::Catalogue { models, .. } => models
                .values()
                .map(|config| config.provider.as_str())
                .collect(),
            #[cfg(any(test, feature = "testing"))]
            Source::Fixed { providers, default } => providers
                .values()
                .chain(default.as_ref())
                .map(|provider| provider.name())
                .collect(),
        }
    }

    /// Fails with `NoKey` when `store`'s team has no key for `model`'s
    /// provider, and with `ModelNotConfigured` for an unknown model.
    pub async fn check_key(&self, store: &TeamStore, model: &str) -> Result<(), ConnectError> {
        match &*self.source {
            Source::Catalogue { models, .. } => {
                key(store, models, model).await?;
                Ok(())
            }
            #[cfg(any(test, feature = "testing"))]
            Source::Fixed { .. } => self.connect(store, model).await.map(|_| ()),
        }
    }

    /// The provider for one call of `model`, with the key `store`'s team has
    /// for its provider now. A key removed since the last call is not used.
    pub async fn connect(
        &self,
        store: &TeamStore,
        model: &str,
    ) -> Result<Arc<dyn Provider>, ConnectError> {
        match &*self.source {
            Source::Catalogue { models, http } => {
                let (config, api_key) = key(store, models, model).await?;
                let provider = provider_for(config, &api_key, http)
                    .with_context(|| format!("failed to build the provider for model {model}"))?;
                Ok(Arc::from(provider))
            }
            #[cfg(any(test, feature = "testing"))]
            Source::Fixed { providers, default } => providers
                .get(model)
                .or(default.as_ref())
                .cloned()
                .ok_or_else(|| ConnectError::ModelNotConfigured {
                    model: model.to_string(),
                }),
        }
    }
}

/// `model`'s config and the key `store`'s team has for its provider.
async fn key<'a>(
    store: &TeamStore,
    models: &'a HashMap<String, ModelConfig>,
    model: &str,
) -> Result<(&'a ModelConfig, String), ConnectError> {
    let config = models
        .get(model)
        .ok_or_else(|| ConnectError::ModelNotConfigured {
            model: model.to_string(),
        })?;
    let api_key = store
        .provider_key(&config.provider)
        .await
        .context("failed to read the provider key")?
        .ok_or_else(|| ConnectError::NoKey {
            provider: config.provider.clone(),
        })?;
    Ok((config, api_key))
}

#[cfg(test)]
mod tests {
    use bosun_store::testing::TEST_USER;
    use bosun_store::testing::test_store;

    use super::*;

    fn config(provider: &str, name: &str) -> ModelConfig {
        ModelConfig {
            provider: provider.into(),
            name: name.into(),
            base_url: None,
            price_input_per_mtok: 0.0,
            price_output_per_mtok: 0.0,
            max_output_tokens: None,
            thinking_budget_tokens: None,
        }
    }

    fn build(model: &ModelConfig) -> Result<Box<dyn Provider>, ProviderError> {
        provider_for(model, "sk-test", &reqwest::Client::new())
    }

    #[test]
    fn anthropic_model_builds_the_anthropic_adapter() {
        let provider = build(&config("anthropic", "claude-test")).unwrap();
        assert_eq!(provider.name(), "anthropic");
        assert_eq!(provider.model(), "claude-test");
        assert_eq!(provider.max_output_tokens(), DEFAULT_MAX_OUTPUT_TOKENS);
        assert_eq!(provider.thinking_budget(), None);
    }

    #[test]
    fn openai_model_builds_the_openai_adapter() {
        let provider = build(&config("openai", "gpt-test")).unwrap();
        assert_eq!(provider.name(), "openai");
        assert_eq!(provider.model(), "gpt-test");
        assert_eq!(provider.max_output_tokens(), DEFAULT_MAX_OUTPUT_TOKENS);
    }

    #[test]
    fn configured_output_budget_reaches_the_adapter() {
        let mut model = config("openai", "gpt-test");
        model.max_output_tokens = Some(16384);
        assert_eq!(build(&model).unwrap().max_output_tokens(), 16384);
    }

    #[test]
    fn configured_thinking_budget_reaches_the_adapter() {
        let mut model = config("anthropic", "claude-test");
        model.thinking_budget_tokens = Some(16000);
        assert_eq!(build(&model).unwrap().thinking_budget(), Some(16000));
    }

    #[test]
    fn every_supported_provider_builds_an_adapter() {
        for provider in SUPPORTED_PROVIDERS {
            assert_eq!(build(&config(provider, "m")).unwrap().name(), provider);
        }
    }

    #[test]
    fn unknown_provider_is_an_error() {
        let err = match build(&config("gemini", "gemini-test")) {
            Ok(_) => panic!("expected an error"),
            Err(err) => err,
        };
        assert!(matches!(err, ProviderError::UnsupportedProvider { .. }));
    }

    fn catalogue() -> Models {
        Models::new(
            HashMap::from([("main".to_string(), config("anthropic", "claude-test"))]),
            reqwest::Client::new(),
        )
    }

    #[tokio::test]
    async fn a_team_without_a_key_has_no_provider() {
        let store = test_store().await;
        let models = catalogue();
        assert!(matches!(
            models.connect(&store, "main").await,
            Err(ConnectError::NoKey { provider }) if provider == "anthropic"
        ));
        assert!(matches!(
            models.check_key(&store, "main").await,
            Err(ConnectError::NoKey { .. })
        ));
    }

    #[tokio::test]
    async fn a_team_with_a_key_gets_the_models_provider() {
        let store = test_store().await;
        store
            .set_provider_key("anthropic", "main", "sk-team", TEST_USER, 0)
            .await
            .unwrap();
        let models = catalogue();
        let provider = models.connect(&store, "main").await.unwrap();
        assert_eq!(provider.name(), "anthropic");
        assert_eq!(provider.model(), "claude-test");
        models.check_key(&store, "main").await.unwrap();
    }

    #[tokio::test]
    async fn an_unknown_model_is_not_configured() {
        let store = test_store().await;
        assert!(matches!(
            catalogue().connect(&store, "missing").await,
            Err(ConnectError::ModelNotConfigured { .. })
        ));
    }
}
