//! Adapter factory: the model catalogue, and the provider adapter for one
//! model call built from a model's config and its team's key.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Context;
use bosun_common::config::ModelDefault;
use bosun_common::config::ModelSlot;
use bosun_store::store::StoreError;
use bosun_store::team_models::TeamModel;
use bosun_store::team_store::TeamStore;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use tracing::instrument;

use crate::anthropic::Anthropic;
use crate::model_url::ModelUrlRefused;
use crate::model_url::TeamHttp;
use crate::openai::OpenAi;
use crate::provider::DEFAULT_MAX_OUTPUT_TOKENS;
use crate::provider::Provider;
use crate::provider::ProviderError;

/// The providers `provider_for` builds an adapter for.
pub const SUPPORTED_PROVIDERS: [&str; 2] = ["anthropic", "openai"];

/// Build the adapter of provider `kind` for model `name` with `api_key`.
/// The adapter sends its requests through `http`, so every call shares one
/// client.
pub fn provider_for(
    kind: &str,
    name: &str,
    base_url: Option<&str>,
    max_output_tokens: Option<u32>,
    thinking_budget_tokens: Option<u32>,
    api_key: &str,
    http: &reqwest::Client,
) -> Result<Box<dyn Provider>, ProviderError> {
    let max_output_tokens = max_output_tokens.unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS);
    match kind {
        "anthropic" => Ok(Box::new(Anthropic::new(
            http.clone(),
            name,
            api_key,
            base_url,
            max_output_tokens,
            thinking_budget_tokens,
        ))),
        "openai" => Ok(Box::new(OpenAi::new(
            http.clone(),
            name,
            api_key,
            base_url,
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
    #[error("model {slot} is not set up for the team")]
    NotSetUp { slot: String },
    #[error("connection {connection} cannot be used: {reason}")]
    Refused {
        connection: String,
        reason: ModelUrlRefused,
    },
    #[error("internal error")]
    Internal(#[from] anyhow::Error),
}

/// The provider for one model call, with what the call is metered and
/// recorded under.
pub struct Connected {
    pub provider: Arc<dyn Provider>,
    /// The prices per million input and output tokens, or None when they are
    /// unknown and the call's cost is unknown too.
    pub prices: Option<(f64, f64)>,
    /// Where the call goes.
    pub route: Route,
}

/// Where a model call goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// To the slot's default, with the team's key for its provider.
    Default,
    /// To one of the team's connections. `host` is the base URL's host, or
    /// None for the kind's public API; it is the only part of the URL that
    /// may be logged.
    Connection { name: String, host: Option<String> },
}

impl Route {
    /// The team connection's name, or None on the default path.
    pub fn connection(&self) -> Option<&str> {
        match self {
            Route::Default => None,
            Route::Connection { name, .. } => Some(name),
        }
    }
}

/// Where a team's calls for one slot go, or why they cannot go anywhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SlotState {
    /// To the team's own connection, through its team model.
    TeamModel,
    /// To the operator's default, with the team's key for its provider.
    Default,
    /// The slot has a default, but the team has no key for its provider.
    DefaultWithoutKey,
    /// The slot has no default and the team has no team model for it.
    NotSetUp,
}

/// The state of `slot` for a team that has a team model for it or not, and
/// that has a key for a provider when `has_key_for` says so. The order is
/// the resolution rule: the team model, then the default with the team's
/// key.
pub fn slot_state(
    slot: &ModelSlot,
    has_team_model: bool,
    has_key_for: impl Fn(&str) -> bool,
) -> SlotState {
    if has_team_model {
        return SlotState::TeamModel;
    }
    match &slot.default {
        Some(default) if has_key_for(&default.provider) => SlotState::Default,
        Some(_) => SlotState::DefaultWithoutKey,
        None => SlotState::NotSetUp,
    }
}

/// One configured slot as one team has it.
#[derive(Debug)]
pub struct TeamSlot<'a> {
    pub name: &'a str,
    pub slot: &'a ModelSlot,
    pub team_model: Option<TeamModel>,
    pub state: SlotState,
}

/// The configured slots, keyed by slot name, and what a model call is
/// sent through.
#[derive(Clone)]
pub struct Models {
    source: Arc<Source>,
}

enum Source {
    /// Each call resolves the slot for the team: calls to the team's own
    /// connection go through `team_http`, calls to the operator's default
    /// through `http`.
    Catalogue {
        models: HashMap<String, ModelSlot>,
        http: reqwest::Client,
        team_http: TeamHttp,
    },
    /// Fixed providers by model name, used without a key and metered at
    /// `prices`. A model with no entry uses `default` when there is one.
    #[cfg(any(test, feature = "testing"))]
    Fixed {
        providers: HashMap<String, Arc<dyn Provider>>,
        default: Option<Arc<dyn Provider>>,
        prices: Option<(f64, f64)>,
    },
}

impl Models {
    pub fn new(
        models: HashMap<String, ModelSlot>,
        http: reqwest::Client,
        team_http: TeamHttp,
    ) -> Self {
        Self {
            source: Arc::new(Source::Catalogue {
                models,
                http,
                team_http,
            }),
        }
    }

    /// Models whose calls go to `providers` by model name, or to `default`
    /// for any other model, need no key and cost nothing: for tests that
    /// script the provider.
    #[cfg(any(test, feature = "testing"))]
    pub fn fixed(
        providers: HashMap<String, Arc<dyn Provider>>,
        default: Option<Arc<dyn Provider>>,
    ) -> Self {
        Self::fixed_with_prices(providers, default, Some((0.0, 0.0)))
    }

    /// [`Models::fixed`] metered at `prices`.
    #[cfg(any(test, feature = "testing"))]
    pub fn fixed_with_prices(
        providers: HashMap<String, Arc<dyn Provider>>,
        default: Option<Arc<dyn Provider>>,
        prices: Option<(f64, f64)>,
    ) -> Self {
        Self {
            source: Arc::new(Source::Fixed {
                providers,
                default,
                prices,
            }),
        }
    }

    /// Whether a team connection's base URL may use `http://` and private
    /// addresses.
    pub fn allow_private_urls(&self) -> bool {
        match &*self.source {
            Source::Catalogue { team_http, .. } => team_http.allow_private(),
            #[cfg(any(test, feature = "testing"))]
            Source::Fixed { .. } => false,
        }
    }

    /// The configured slots by name, in order. Fixed models have none.
    pub fn slots(&self) -> Vec<(&str, &ModelSlot)> {
        match &*self.source {
            Source::Catalogue { models, .. } => {
                let mut slots: Vec<(&str, &ModelSlot)> = models
                    .iter()
                    .map(|(name, slot)| (name.as_str(), slot))
                    .collect();
                slots.sort_by_key(|(name, _)| *name);
                slots
            }
            #[cfg(any(test, feature = "testing"))]
            Source::Fixed { .. } => Vec::new(),
        }
    }

    /// The configured slot `name`, if there is one.
    pub fn slot(&self, name: &str) -> Option<&ModelSlot> {
        match &*self.source {
            Source::Catalogue { models, .. } => models.get(name),
            #[cfg(any(test, feature = "testing"))]
            Source::Fixed { .. } => None,
        }
    }

    /// Every configured slot in order, with `store`'s team's team model for
    /// it and its state for the team.
    pub async fn team_slots(&self, store: &TeamStore) -> Result<Vec<TeamSlot<'_>>, StoreError> {
        let mut team_models: HashMap<String, TeamModel> = store
            .list_team_models()
            .await?
            .into_iter()
            .map(|model| (model.slot.clone(), model))
            .collect();
        let key_providers = key_providers(store).await?;
        Ok(self
            .slots()
            .into_iter()
            .map(|(name, slot)| {
                let team_model = team_models.remove(name);
                let state = slot_state(slot, team_model.is_some(), |provider| {
                    key_providers.contains(provider)
                });
                TeamSlot {
                    name,
                    slot,
                    team_model,
                    state,
                }
            })
            .collect())
    }

    /// Whether `model` is a configured slot. A slot may still not be ready
    /// for a team: `check_ready` says whether it is.
    pub fn contains(&self, model: &str) -> bool {
        match &*self.source {
            Source::Catalogue { models, .. } => models.contains_key(model),
            #[cfg(any(test, feature = "testing"))]
            Source::Fixed {
                providers, default, ..
            } => default.is_some() || providers.contains_key(model),
        }
    }

    /// The providers of the slots' defaults, each once.
    pub fn providers(&self) -> BTreeSet<&str> {
        match &*self.source {
            Source::Catalogue { models, .. } => models
                .values()
                .filter_map(|slot| slot.default.as_ref())
                .map(|default| default.provider.as_str())
                .collect(),
            #[cfg(any(test, feature = "testing"))]
            Source::Fixed {
                providers, default, ..
            } => providers
                .values()
                .chain(default.as_ref())
                .map(|provider| provider.name())
                .collect(),
        }
    }

    /// Fails with `NoKey` when slot `model` would go to its default and
    /// `store`'s team has no key for the default's provider, with `NotSetUp`
    /// when the slot has neither a team model nor a default, and with
    /// `ModelNotConfigured` for an unknown slot.
    pub async fn check_ready(&self, store: &TeamStore, model: &str) -> Result<(), ConnectError> {
        match &*self.source {
            Source::Catalogue { models, .. } => {
                let slot = configured(models, model)?;
                let has_team_model = store
                    .team_model(model)
                    .await
                    .context("failed to read the team model")?
                    .is_some();
                let key_providers = key_providers(store)
                    .await
                    .context("failed to read the provider keys")?;
                match slot_state(slot, has_team_model, |provider| {
                    key_providers.contains(provider)
                }) {
                    SlotState::TeamModel | SlotState::Default => Ok(()),
                    SlotState::DefaultWithoutKey => Err(ConnectError::NoKey {
                        provider: slot
                            .default
                            .as_ref()
                            .map(|default| default.provider.clone())
                            .unwrap_or_default(),
                    }),
                    SlotState::NotSetUp => Err(ConnectError::NotSetUp {
                        slot: model.to_string(),
                    }),
                }
            }
            #[cfg(any(test, feature = "testing"))]
            Source::Fixed { .. } => self.connect(store, model).await.map(|_| ()),
        }
    }

    /// The provider for one call of slot `model`, resolved for `store`'s
    /// team now: the team's team model for the slot when it has one,
    /// otherwise the slot's default with the team's key for its provider.
    /// A team model or key removed since the last call is not used.
    // The span records the team and the slot, never the key or the base URL.
    #[instrument(skip_all, fields(team_id = %store.team_id().as_str(), slot = %model))]
    pub async fn connect(&self, store: &TeamStore, model: &str) -> Result<Connected, ConnectError> {
        match &*self.source {
            Source::Catalogue {
                models,
                http,
                team_http,
            } => {
                let slot = configured(models, model)?;
                let team_model = store
                    .team_model(model)
                    .await
                    .context("failed to read the team model")?;
                match team_model {
                    Some(team_model) => {
                        connect_team_model(store, team_http, slot, team_model).await
                    }
                    None => connect_default(store, http, model, slot).await,
                }
            }
            #[cfg(any(test, feature = "testing"))]
            Source::Fixed {
                providers,
                default,
                prices,
            } => providers
                .get(model)
                .or(default.as_ref())
                .map(|provider| Connected {
                    provider: provider.clone(),
                    prices: *prices,
                    route: Route::Default,
                })
                .ok_or_else(|| ConnectError::ModelNotConfigured {
                    model: model.to_string(),
                }),
        }
    }
}

/// Slot `model`, or `ModelNotConfigured` when there is none.
fn configured<'a>(
    models: &'a HashMap<String, ModelSlot>,
    model: &str,
) -> Result<&'a ModelSlot, ConnectError> {
    models
        .get(model)
        .ok_or_else(|| ConnectError::ModelNotConfigured {
            model: model.to_string(),
        })
}

/// The providers `store`'s team has a key for.
async fn key_providers(store: &TeamStore) -> Result<BTreeSet<String>, StoreError> {
    Ok(store
        .list_provider_keys()
        .await?
        .into_iter()
        .map(|key| key.provider)
        .collect())
}

/// The provider for a call through `team_model`'s connection. The stored
/// base URL is checked again before every call, because the team client's
/// resolver sees only names and the operator's setting may have changed
/// since the URL was saved. An empty base URL is the kind's public API.
async fn connect_team_model(
    store: &TeamStore,
    team_http: &TeamHttp,
    slot: &ModelSlot,
    team_model: TeamModel,
) -> Result<Connected, ConnectError> {
    let connection = store
        .connection(&team_model.connection)
        .await
        .context("failed to read the connection")?
        // The foreign key keeps a team model's connection while the team
        // model exists, so only a concurrent change gets here.
        .with_context(|| {
            format!(
                "team model {} names connection {}, which the team does not have",
                team_model.slot, team_model.connection
            )
        })?;
    let base_url = match connection.base_url.as_str() {
        "" => None,
        base_url => Some(
            team_http
                .check(base_url)
                .map_err(|reason| ConnectError::Refused {
                    connection: connection.name.clone(),
                    reason,
                })?,
        ),
    };
    let host = base_url
        .as_ref()
        .and_then(|url| url.host_str())
        .map(str::to_string);
    let provider = provider_for(
        &connection.kind,
        &team_model.model_name,
        base_url.as_ref().map(|_| connection.base_url.as_str()),
        team_model.max_output_tokens.or(slot.max_output_tokens),
        team_model
            .thinking_budget_tokens
            .or(slot.thinking_budget_tokens),
        &connection.key,
        team_http.client(),
    )
    .with_context(|| {
        format!(
            "failed to build the provider for connection {}",
            connection.name
        )
    })?;
    Ok(Connected {
        provider: Arc::from(provider),
        // A cost from one known price would look complete, so both are
        // needed.
        prices: team_model
            .price_input_per_mtok
            .zip(team_model.price_output_per_mtok),
        route: Route::Connection {
            name: connection.name,
            host,
        },
    })
}

/// The provider for a call through slot `model`'s default, with the key
/// `store`'s team has for the default's provider.
async fn connect_default(
    store: &TeamStore,
    http: &reqwest::Client,
    model: &str,
    slot: &ModelSlot,
) -> Result<Connected, ConnectError> {
    let default: &ModelDefault = slot
        .default
        .as_ref()
        .ok_or_else(|| ConnectError::NotSetUp {
            slot: model.to_string(),
        })?;
    let api_key = store
        .provider_key(&default.provider)
        .await
        .context("failed to read the provider key")?
        .ok_or_else(|| ConnectError::NoKey {
            provider: default.provider.clone(),
        })?;
    let provider = provider_for(
        &default.provider,
        &default.name,
        default.base_url.as_deref(),
        slot.max_output_tokens,
        slot.thinking_budget_tokens,
        &api_key,
        http,
    )
    .with_context(|| format!("failed to build the provider for model {model}"))?;
    Ok(Connected {
        provider: Arc::from(provider),
        prices: Some((default.price_input_per_mtok, default.price_output_per_mtok)),
        route: Route::Default,
    })
}

#[cfg(test)]
mod tests {
    use bosun_store::testing::TEST_USER;
    use bosun_store::testing::test_store;

    use super::*;

    fn config(provider: &str, name: &str) -> ModelSlot {
        ModelSlot {
            description: String::new(),
            default: Some(ModelDefault {
                provider: provider.into(),
                name: name.into(),
                base_url: None,
                price_input_per_mtok: 0.0,
                price_output_per_mtok: 0.0,
            }),
            max_output_tokens: None,
            thinking_budget_tokens: None,
        }
    }

    fn build(kind: &str, name: &str) -> Result<Box<dyn Provider>, ProviderError> {
        build_with_budgets(kind, name, None, None)
    }

    fn build_with_budgets(
        kind: &str,
        name: &str,
        max_output_tokens: Option<u32>,
        thinking_budget_tokens: Option<u32>,
    ) -> Result<Box<dyn Provider>, ProviderError> {
        provider_for(
            kind,
            name,
            None,
            max_output_tokens,
            thinking_budget_tokens,
            "sk-test",
            &reqwest::Client::new(),
        )
    }

    #[test]
    fn anthropic_model_builds_the_anthropic_adapter() {
        let provider = build("anthropic", "claude-test").unwrap();
        assert_eq!(provider.name(), "anthropic");
        assert_eq!(provider.model(), "claude-test");
        assert_eq!(provider.max_output_tokens(), DEFAULT_MAX_OUTPUT_TOKENS);
        assert_eq!(provider.thinking_budget(), None);
    }

    #[test]
    fn openai_model_builds_the_openai_adapter() {
        let provider = build("openai", "gpt-test").unwrap();
        assert_eq!(provider.name(), "openai");
        assert_eq!(provider.model(), "gpt-test");
        assert_eq!(provider.max_output_tokens(), DEFAULT_MAX_OUTPUT_TOKENS);
    }

    #[test]
    fn configured_output_budget_reaches_the_adapter() {
        let provider = build_with_budgets("openai", "gpt-test", Some(16384), None).unwrap();
        assert_eq!(provider.max_output_tokens(), 16384);
    }

    #[test]
    fn configured_thinking_budget_reaches_the_adapter() {
        let provider = build_with_budgets("anthropic", "claude-test", None, Some(16000)).unwrap();
        assert_eq!(provider.thinking_budget(), Some(16000));
    }

    #[test]
    fn every_supported_provider_builds_an_adapter() {
        for provider in SUPPORTED_PROVIDERS {
            assert_eq!(build(provider, "m").unwrap().name(), provider);
        }
    }

    #[test]
    fn unknown_provider_is_an_error() {
        let err = match build("gemini", "gemini-test") {
            Ok(_) => panic!("expected an error"),
            Err(err) => err,
        };
        assert!(matches!(err, ProviderError::UnsupportedProvider { .. }));
    }

    fn catalogue() -> Models {
        let no_default = ModelSlot {
            default: None,
            ..config("anthropic", "unused")
        };
        Models::new(
            HashMap::from([
                ("main".to_string(), config("anthropic", "claude-test")),
                ("flash".to_string(), no_default),
            ]),
            reqwest::Client::new(),
            TeamHttp::new(&reqwest::Client::new(), false).unwrap(),
        )
    }

    #[test]
    fn team_model_state_follows_the_team_model_then_the_default_and_its_key() {
        let with_default = config("anthropic", "claude-test");
        let no_default = ModelSlot {
            default: None,
            ..config("anthropic", "unused")
        };
        let has_anthropic = |provider: &str| provider == "anthropic";
        let has_none = |_: &str| false;
        assert_eq!(
            slot_state(&with_default, true, has_none),
            SlotState::TeamModel
        );
        assert_eq!(
            slot_state(&no_default, true, has_none),
            SlotState::TeamModel
        );
        assert_eq!(
            slot_state(&with_default, false, has_anthropic),
            SlotState::Default
        );
        assert_eq!(
            slot_state(&with_default, false, has_none),
            SlotState::DefaultWithoutKey
        );
        assert_eq!(
            slot_state(&no_default, false, has_anthropic),
            SlotState::NotSetUp
        );
    }

    #[tokio::test]
    async fn team_model_slots_are_sorted_with_each_state_for_the_team() {
        let store = test_store().await;
        store
            .set_provider_key("anthropic", "main", "sk-team", TEST_USER, 0)
            .await
            .unwrap();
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
        let team_model = bosun_store::team_models::TeamModel {
            slot: "flash".to_string(),
            connection: "work".to_string(),
            model_name: "gpt-test".to_string(),
            price_input_per_mtok: None,
            price_output_per_mtok: None,
            max_output_tokens: None,
            thinking_budget_tokens: None,
            updated_by: TEST_USER.to_string(),
            updated_at_secs: 0,
        };
        store.set_team_model(&team_model).await.unwrap();

        let models = catalogue();
        let slots = models.team_slots(&store).await.unwrap();
        let states: Vec<(&str, SlotState)> =
            slots.iter().map(|slot| (slot.name, slot.state)).collect();
        assert_eq!(
            states,
            vec![
                ("flash", SlotState::TeamModel),
                ("main", SlotState::Default)
            ]
        );
        assert_eq!(slots[0].team_model.as_ref(), Some(&team_model));
        assert_eq!(slots[1].team_model, None);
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
            models.check_ready(&store, "main").await,
            Err(ConnectError::NoKey { provider }) if provider == "anthropic"
        ));
    }

    #[tokio::test]
    async fn a_team_with_a_key_gets_the_defaults_provider_and_prices() {
        let store = test_store().await;
        store
            .set_provider_key("anthropic", "main", "sk-team", TEST_USER, 0)
            .await
            .unwrap();
        let models = catalogue();
        let connected = models.connect(&store, "main").await.unwrap();
        assert_eq!(connected.provider.name(), "anthropic");
        assert_eq!(connected.provider.model(), "claude-test");
        assert_eq!(connected.prices, Some((0.0, 0.0)));
        assert_eq!(connected.route, Route::Default);
        models.check_ready(&store, "main").await.unwrap();
    }

    #[tokio::test]
    async fn an_unknown_model_is_not_configured() {
        let store = test_store().await;
        assert!(!catalogue().contains("missing"));
        assert!(matches!(
            catalogue().connect(&store, "missing").await,
            Err(ConnectError::ModelNotConfigured { .. })
        ));
        assert!(matches!(
            catalogue().check_ready(&store, "missing").await,
            Err(ConnectError::ModelNotConfigured { .. })
        ));
    }

    #[tokio::test]
    async fn a_slot_with_no_default_and_no_team_model_is_not_set_up() {
        let store = test_store().await;
        store
            .set_provider_key("anthropic", "main", "sk-team", TEST_USER, 0)
            .await
            .unwrap();
        let models = catalogue();
        assert!(models.contains("flash"));
        assert_eq!(models.providers(), BTreeSet::from(["anthropic"]));
        assert!(matches!(
            models.connect(&store, "flash").await,
            Err(ConnectError::NotSetUp { slot }) if slot == "flash"
        ));
        assert!(matches!(
            models.check_ready(&store, "flash").await,
            Err(ConnectError::NotSetUp { slot }) if slot == "flash"
        ));
    }

    /// A fake endpoint that answers every request with a server error,
    /// which is enough to see where a call went.
    async fn endpoint() -> crate::test_support::FakeProvider {
        use axum::response::IntoResponse;
        crate::test_support::FakeProvider::start(|_| {
            axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response()
        })
        .await
    }

    /// Sends one call through `connected` and returns the request the
    /// endpoint saw.
    async fn send(
        connected: &Connected,
        server: &crate::test_support::FakeProvider,
    ) -> crate::test_support::CapturedRequest {
        use futures_util::StreamExt;
        // The loop sends the provider's own model name, as here.
        let mut call = crate::test_support::provider_call("unused");
        call.model = connected.provider.model();
        let mut stream = connected.provider.chat_stream(call).unwrap();
        let _ = stream.next().await;
        server.captured()
    }

    /// Models whose slot `main` goes by default to `default_url` with
    /// `anthropic`, and whose slot `flash` has no default; team connections
    /// may reach loopback when `allow_private` is set.
    fn catalogue_at(default_url: &str, allow_private: bool) -> Models {
        let mut main = config("anthropic", "claude-default");
        main.default.as_mut().unwrap().base_url = Some(default_url.to_string());
        main.default.as_mut().unwrap().price_input_per_mtok = 3.0;
        main.default.as_mut().unwrap().price_output_per_mtok = 15.0;
        main.max_output_tokens = Some(8000);
        main.thinking_budget_tokens = Some(2000);
        let flash = ModelSlot {
            default: None,
            ..config("anthropic", "unused")
        };
        Models::new(
            HashMap::from([("main".to_string(), main), ("flash".to_string(), flash)]),
            reqwest::Client::new(),
            TeamHttp::new(&reqwest::Client::new(), allow_private).unwrap(),
        )
    }

    async fn add_connection(store: &TeamStore, name: &str, base_url: &str, key: &str) {
        store
            .set_connection(
                name,
                &bosun_store::team_models::ConnectionFields {
                    kind: "openai",
                    base_url,
                    label: "Work",
                    key: Some(key),
                },
                TEST_USER,
                0,
            )
            .await
            .unwrap();
    }

    fn team_model(slot: &str, connection: &str, model_name: &str) -> TeamModel {
        TeamModel {
            slot: slot.to_string(),
            connection: connection.to_string(),
            model_name: model_name.to_string(),
            price_input_per_mtok: None,
            price_output_per_mtok: None,
            max_output_tokens: None,
            thinking_budget_tokens: None,
            updated_by: TEST_USER.to_string(),
            updated_at_secs: 0,
        }
    }

    #[tokio::test]
    async fn a_slot_with_a_team_model_goes_to_its_connections_url_with_its_key_and_model_name() {
        let store = test_store().await;
        let default = endpoint().await;
        let team = endpoint().await;
        store
            .set_provider_key("anthropic", "main", "sk-default", TEST_USER, 0)
            .await
            .unwrap();
        add_connection(&store, "work", &format!("{}/v1", team.url()), "sk-work").await;
        store
            .set_team_model(&team_model("main", "work", "gpt-work"))
            .await
            .unwrap();
        let models = catalogue_at(&default.url(), true);

        let connected = models.connect(&store, "main").await.unwrap();

        let request = send(&connected, &team).await;
        assert_eq!(request.path, "/v1/chat/completions");
        assert_eq!(request.headers["authorization"], "Bearer sk-work");
        assert_eq!(request.body["model"], "gpt-work");
        assert_eq!(
            connected.route,
            Route::Connection {
                name: "work".to_string(),
                host: Some("127.0.0.1".to_string()),
            }
        );
        models.check_ready(&store, "main").await.unwrap();
    }

    #[tokio::test]
    async fn removing_the_team_model_sends_the_next_call_to_the_default() {
        let store = test_store().await;
        let default = endpoint().await;
        let team = endpoint().await;
        store
            .set_provider_key("anthropic", "main", "sk-default", TEST_USER, 0)
            .await
            .unwrap();
        add_connection(&store, "work", &team.url(), "sk-work").await;
        store
            .set_team_model(&team_model("main", "work", "gpt-work"))
            .await
            .unwrap();
        let models = catalogue_at(&default.url(), true);
        assert!(matches!(
            models.connect(&store, "main").await.unwrap().route,
            Route::Connection { .. }
        ));

        store.delete_team_model("main").await.unwrap();

        let connected = models.connect(&store, "main").await.unwrap();
        let request = send(&connected, &default).await;
        assert_eq!(request.headers["x-api-key"], "sk-default");
        assert_eq!(request.body["model"], "claude-default");
        assert_eq!(connected.route, Route::Default);
    }

    #[tokio::test]
    async fn a_team_model_on_a_slot_with_no_default_is_ready() {
        let store = test_store().await;
        add_connection(&store, "work", "", "sk-work").await;
        store
            .set_team_model(&team_model("flash", "work", "gpt-flash"))
            .await
            .unwrap();
        let models = catalogue_at("http://127.0.0.1:9", false);

        models.check_ready(&store, "flash").await.unwrap();
        let connected = models.connect(&store, "flash").await.unwrap();
        assert_eq!(connected.provider.model(), "gpt-flash");
        // An empty base URL is the kind's public API, which is not checked.
        assert_eq!(
            connected.route,
            Route::Connection {
                name: "work".to_string(),
                host: None,
            }
        );
    }

    #[tokio::test]
    async fn a_team_model_without_both_prices_has_unknown_prices() {
        let store = test_store().await;
        add_connection(&store, "work", "", "sk-work").await;
        let models = catalogue_at("http://127.0.0.1:9", false);
        for (input, output, prices) in [
            (None, None, None),
            (Some(1.0), None, None),
            (None, Some(2.0), None),
            (Some(1.0), Some(2.0), Some((1.0, 2.0))),
        ] {
            store
                .set_team_model(&TeamModel {
                    price_input_per_mtok: input,
                    price_output_per_mtok: output,
                    ..team_model("flash", "work", "gpt-flash")
                })
                .await
                .unwrap();
            let connected = models.connect(&store, "flash").await.unwrap();
            assert_eq!(connected.prices, prices, "{input:?} {output:?}");
        }
    }

    #[tokio::test]
    async fn a_team_models_budgets_override_the_slots_which_override_the_built_in_default() {
        let store = test_store().await;
        add_connection(&store, "work", "", "sk-work").await;
        let models = catalogue_at("http://127.0.0.1:9", false);
        let budgets = async |slot: &str, max: Option<u32>, thinking: Option<u32>| {
            store
                .set_team_model(&TeamModel {
                    max_output_tokens: max,
                    thinking_budget_tokens: thinking,
                    ..team_model(slot, "work", "gpt")
                })
                .await
                .unwrap();
            let provider = models.connect(&store, slot).await.unwrap().provider;
            provider.max_output_tokens()
        };

        assert_eq!(budgets("main", Some(100), None).await, 100);
        assert_eq!(budgets("main", None, None).await, 8000);
        assert_eq!(
            budgets("flash", None, None).await,
            DEFAULT_MAX_OUTPUT_TOKENS
        );
    }

    #[tokio::test]
    async fn a_connection_to_a_private_literal_address_is_refused_before_the_call() {
        let store = test_store().await;
        add_connection(&store, "work", "https://10.0.0.5/v1", "sk-work").await;
        store
            .set_team_model(&team_model("flash", "work", "gpt-flash"))
            .await
            .unwrap();
        let models = catalogue_at("http://127.0.0.1:9", false);

        assert!(matches!(
            models.connect(&store, "flash").await,
            Err(ConnectError::Refused { connection, reason })
                if connection == "work" && reason == ModelUrlRefused::RefusedAddress
        ));
    }
}
