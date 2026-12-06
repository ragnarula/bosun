use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use thiserror::Error;

use crate::seal::MasterKey;
use crate::secrets::SecretString;
use crate::session::Permission;
use crate::tool::ALL_TOOLS;
use crate::tool::invalid_canonical_tool_names;

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ControlConfig {
    pub listen_addr: String,
    pub node_timeout_secs: u64,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    #[serde(default = "default_data_dir")]
    pub data_dir: PathBuf,
    /// The Postgres database the control plane connects to as `bosun_app`:
    /// a literal URL, or `"env:VAR"` read from the environment at boot by
    /// `resolve_secret_value`. Required; empty fails boot.
    pub database_url: String,
    /// A URL for the role that owns the tables, in the same forms. When set,
    /// boot applies the migrations with it; when not, boot fails unless the
    /// database already has every migration.
    pub database_owner_url: Option<String>,
    /// The URL people open the control plane at, such as
    /// `https://bosun.example.com`. Links the control plane prints, such as
    /// an invitation link, start with it.
    pub public_url: Option<String>,
    /// `"env:VAR"`: the environment variable that holds the master key, 32
    /// bytes in base64. Each team's key is derived from it. Required.
    pub master_key: Option<SecretString>,
    /// Whether the agent loop appends its `[harness nudge]` message when a
    /// turn ends with prose and no tool call. Off leaves such a wake waiting
    /// for the operator instead of buying another turn.
    pub nudge: bool,
    pub models: HashMap<String, ModelSlot>,
    /// Whether a team's model connection may use `http://` and private or
    /// loopback addresses. For self-hosted installations only.
    pub allow_private_model_urls: bool,
    pub personas: HashMap<String, PersonaConfig>,
    pub default_persona: Option<String>,
    /// Token for fetching private skill repos from GitHub: a literal, or
    /// `"env:VAR"` read from the environment at boot by `resolve_secret_value`.
    /// Never serialized back to TOML or exposed through the API.
    pub github_token: Option<String>,
    /// The control-plane URL the MCP OAuth callback is served at. No default:
    /// a server that needs OAuth cannot be authorised until this is set, and
    /// a wrong value fails the flow with a clear error.
    pub oauth_redirect_uri: Option<String>,
    /// Origins other than the control plane's own that may call the client
    /// API, such as a desktop shell's. Empty allows the same origin only.
    pub cors_origins: Vec<String>,
    /// How many days a tree that needs nothing and does nothing stays to
    /// review before it is parked.
    pub parked_after_days: u64,
    /// The identity providers people sign in with, as `[[identity_providers]]`.
    pub identity_providers: Vec<IdentityProviderConfig>,
}

fn default_data_dir() -> PathBuf {
    PathBuf::from("data")
}

impl ControlConfig {
    /// Boot validation of `master_key`: it must be `env:VAR`, and `env`,
    /// which reads one environment variable, must give 32 bytes in base64.
    pub fn master_key(
        &self,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<MasterKey, MasterKeyError> {
        use base64::Engine;

        let setting = self.master_key.as_ref().ok_or(MasterKeyError::Missing)?;
        let var = setting
            .expose()
            .strip_prefix("env:")
            .filter(|var| !var.is_empty())
            .ok_or(MasterKeyError::NotEnv)?;
        let encoded =
            zeroize::Zeroizing::new(env(var).filter(|value| !value.is_empty()).ok_or_else(
                || MasterKeyError::EnvUnset {
                    var: var.to_string(),
                },
            )?);
        let bytes = zeroize::Zeroizing::new(
            base64::engine::general_purpose::STANDARD
                .decode(encoded.trim())
                .map_err(|_| MasterKeyError::NotBase64 {
                    var: var.to_string(),
                })?,
        );
        MasterKey::from_slice(&bytes).ok_or_else(|| MasterKeyError::WrongLength {
            var: var.to_string(),
        })
    }

    /// Boot validation of the persona catalog. A persona's `model` must name
    /// a configured model, its `allowed_tools` must be `"*"` or canonical
    /// tool names, and a set `default_persona` must name a persona. The error
    /// carries one message per problem found, so a boot failure reports them
    /// all at once.
    pub fn validate_personas(&self) -> Result<(), PersonaConfigError> {
        let mut problems = Vec::new();
        // The canonical surface is fixed; a name a strict provider would
        // reject must fail startup, not every turn it is advertised.
        for name in invalid_canonical_tool_names() {
            problems.push(format!(
                "canonical tool name {name} violates the provider name pattern (1-64 of [a-zA-Z0-9_-])"
            ));
        }
        let mut names: Vec<&String> = self.personas.keys().collect();
        names.sort();
        for name in names {
            let persona = &self.personas[name];
            if !self.models.contains_key(&persona.model) {
                problems.push(format!(
                    "persona {name} references model {} which is not configured",
                    persona.model
                ));
            }
            if let Err(error) = crate::tool::parse_allowed_tools(&persona.allowed_tools) {
                problems.push(format!(
                    "persona {name} allows unknown tool(s): {}",
                    error.unknown.join(", ")
                ));
            }
        }
        if let Some(default) = &self.default_persona
            && !self.personas.contains_key(default)
        {
            problems.push(format!(
                "default_persona {default} is not a configured persona"
            ));
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(PersonaConfigError { problems })
        }
    }

    /// Reads each persona's prompt body from `<data dir>/personas/<name>.md`
    /// when the file exists. A persona without a prompt file contributes no
    /// role layer, so the session runs on the harness contract alone.
    pub fn load_persona_prompts(&mut self) -> Result<(), anyhow::Error> {
        let dir = self.data_dir.join("personas");
        let mut names: Vec<String> = self.personas.keys().cloned().collect();
        names.sort();
        for name in names {
            let path = dir.join(format!("{name}.md"));
            let persona = self
                .personas
                .get_mut(&name)
                .expect("cloned from the keys above");
            persona.system_prompt = match std::fs::read_to_string(&path) {
                Ok(text) => Some(text),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("failed to read persona prompt from {}", path.display())
                    });
                }
            };
        }
        Ok(())
    }

    /// Boot validation of `identity_providers`. It checks every entry and
    /// resolves each `client_secret` through `env`, which reads one
    /// environment variable. The error carries every problem found, so a
    /// boot failure reports them all at once.
    pub fn identity_provider_settings(
        &self,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Vec<IdentityProviderSettings>, IdentityProviderConfigError> {
        let mut problems = Vec::new();
        if !self.identity_providers.is_empty()
            && self.public_url.as_deref().is_none_or(str::is_empty)
        {
            problems.push(IdentityProviderProblem::PublicUrlMissing);
        }
        let mut seen = HashSet::new();
        let mut duplicates = HashSet::new();
        let mut settings = Vec::new();
        for provider in &self.identity_providers {
            let id = provider.id.clone();
            if !identity_provider_id_is_valid(&id) {
                problems.push(IdentityProviderProblem::InvalidId { id: id.clone() });
            }
            if !seen.insert(id.clone()) && duplicates.insert(id.clone()) {
                problems.push(IdentityProviderProblem::DuplicateId { id: id.clone() });
            }
            let issuer = provider.issuer.clone().filter(|issuer| !issuer.is_empty());
            let protocol = match (provider.kind, issuer) {
                (IdentityProviderKind::Oidc, Some(issuer)) => {
                    Some(IdentityProtocol::Oidc { issuer })
                }
                (IdentityProviderKind::Oidc, None) => {
                    problems.push(IdentityProviderProblem::IssuerMissing { id: id.clone() });
                    None
                }
                (IdentityProviderKind::Github, None) => Some(IdentityProtocol::Github),
                (IdentityProviderKind::Github, Some(_)) => {
                    problems.push(IdentityProviderProblem::IssuerNotAllowed { id: id.clone() });
                    None
                }
            };
            let client_secret = match provider.client_secret.expose().strip_prefix("env:") {
                Some(var) => match env(var).filter(|value| !value.is_empty()) {
                    Some(value) => Some(SecretString::new(value)),
                    None => {
                        problems.push(IdentityProviderProblem::ClientSecretEnvUnset {
                            id: id.clone(),
                            var: var.to_string(),
                        });
                        None
                    }
                },
                None => Some(provider.client_secret.clone()),
            };
            if let (Some(protocol), Some(client_secret)) = (protocol, client_secret) {
                settings.push(IdentityProviderSettings {
                    name: provider.name.clone().unwrap_or_else(|| id.clone()),
                    scopes: provider
                        .scopes
                        .clone()
                        .unwrap_or_else(|| provider.kind.default_scopes().to_string()),
                    id,
                    protocol,
                    client_id: provider.client_id.clone(),
                    client_secret,
                });
            }
        }
        if problems.is_empty() {
            Ok(settings)
        } else {
            Err(IdentityProviderConfigError { problems })
        }
    }
}

/// Whether `id` matches `[a-z0-9-]+`.
fn identity_provider_id_is_valid(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

/// One `[[identity_providers]]` entry as `serve.toml` writes it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdentityProviderConfig {
    /// `[a-z0-9-]+`. Sign-in paths name the provider by it.
    pub id: String,
    pub kind: IdentityProviderKind,
    /// The name the sign-in page shows. Defaults to `id`.
    #[serde(default)]
    pub name: Option<String>,
    /// The OpenID issuer URL. Required for `oidc`; `github` takes none.
    #[serde(default)]
    pub issuer: Option<String>,
    pub client_id: String,
    /// A literal, or `"env:VAR"` read from the environment at boot.
    pub client_secret: SecretString,
    /// OAuth scopes, separated by spaces. Defaults to the kind's
    /// `default_scopes`.
    #[serde(default)]
    pub scopes: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum IdentityProviderKind {
    Oidc,
    Github,
}

impl IdentityProviderKind {
    pub fn default_scopes(self) -> &'static str {
        match self {
            IdentityProviderKind::Oidc => "openid email profile",
            IdentityProviderKind::Github => "read:user user:email",
        }
    }
}

/// How the control plane talks to an identity provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentityProtocol {
    Oidc { issuer: String },
    Github,
}

/// One identity provider after boot validation: defaults applied and the
/// client secret resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentityProviderSettings {
    pub id: String,
    pub name: String,
    pub protocol: IdentityProtocol,
    pub client_id: String,
    pub client_secret: SecretString,
    pub scopes: String,
}

/// One problem `identity_provider_settings` found. Each message names the
/// field at fault.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum IdentityProviderProblem {
    #[error("public_url is required when identity_providers lists a provider")]
    PublicUrlMissing,
    #[error("identity_providers id {id:?} must match [a-z0-9-]+")]
    InvalidId { id: String },
    #[error("identity_providers id {id} is listed more than once")]
    DuplicateId { id: String },
    #[error("identity provider {id}: issuer is required for kind oidc")]
    IssuerMissing { id: String },
    #[error("identity provider {id}: issuer is not used by kind github; remove it")]
    IssuerNotAllowed { id: String },
    #[error(
        "identity provider {id}: client_secret names environment variable {var}, which is not set"
    )]
    ClientSecretEnvUnset { id: String, var: String },
}

/// `identity_providers` failed validation.
#[derive(Debug, Error)]
#[error(
    "invalid identity provider configuration:\n{}",
    self.problems.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n")
)]
pub struct IdentityProviderConfigError {
    pub problems: Vec<IdentityProviderProblem>,
}

/// `master_key` failed validation. Each message names the field.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum MasterKeyError {
    #[error(
        "master_key is required: set it to \"env:VAR\", where VAR holds 32 random bytes in base64"
    )]
    Missing,
    #[error("master_key must be \"env:VAR\", naming the environment variable that holds the key")]
    NotEnv,
    #[error("master_key names environment variable {var}, which is not set")]
    EnvUnset { var: String },
    #[error("master_key: environment variable {var} is not base64")]
    NotBase64 { var: String },
    #[error("master_key: environment variable {var} does not decode to exactly 32 bytes")]
    WrongLength { var: String },
}

/// The persona catalog failed validation. `problems` holds one sentence per
/// problem, so the control plane can report them all at boot.
#[derive(Debug, Error)]
#[error("invalid persona configuration:\n{}", self.problems.join("\n"))]
pub struct PersonaConfigError {
    pub problems: Vec<String>,
}

impl Default for ControlConfig {
    fn default() -> Self {
        Self {
            listen_addr: "127.0.0.1:8090".into(),
            node_timeout_secs: 30,
            tls_cert: None,
            tls_key: None,
            data_dir: default_data_dir(),
            database_url: String::new(),
            database_owner_url: None,
            public_url: None,
            master_key: None,
            nudge: true,
            models: HashMap::new(),
            allow_private_model_urls: false,
            personas: HashMap::new(),
            default_persona: None,
            github_token: None,
            oauth_redirect_uri: None,
            cors_origins: Vec::new(),
            parked_after_days: 3,
            identity_providers: Vec::new(),
        }
    }
}

/// One `[models.*]` entry: a slot that personas, sessions and model calls
/// name. It holds no key: each team stores its own key for each provider.
#[derive(Debug, Clone, Deserialize)]
#[serde(try_from = "ModelEntry")]
pub struct ModelSlot {
    /// What the slot is for, shown to the user.
    pub description: String,
    /// Where the slot's calls go when the team maps nothing. None means
    /// only a team mapping makes the slot usable.
    pub default: Option<ModelDefault>,
    /// Maximum output tokens per completion, counting reasoning tokens where
    /// the provider reports them. Defaults to 32768 so reasoning models keep
    /// room to think and still reply; lower it to bound a model's spend.
    pub max_output_tokens: Option<u32>,
    /// Thinking budget for reasoning models that expose one. Sent to Anthropic
    /// as `thinking.budget_tokens`; clamped below the output budget so a
    /// reply always has room. Other providers ignore it.
    pub thinking_budget_tokens: Option<u32>,
}

/// The operator's endpoint and model for a slot.
#[derive(Debug, Clone)]
pub struct ModelDefault {
    pub provider: String, // "anthropic" or "openai"
    pub name: String,
    pub base_url: Option<String>,
    pub price_input_per_mtok: f64,
    pub price_output_per_mtok: f64,
}

/// A `[models.*]` entry as `serve.toml` writes it. `api_key` is read only
/// so that boot can refuse it: an operator's key left in the file must not
/// look as if it were in use.
#[derive(Deserialize)]
struct ModelEntry {
    #[serde(default)]
    description: String,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    api_key: Option<toml::Value>,
    #[serde(default)]
    price_input_per_mtok: f64,
    #[serde(default)]
    price_output_per_mtok: f64,
    #[serde(default)]
    max_output_tokens: Option<u32>,
    #[serde(default)]
    thinking_budget_tokens: Option<u32>,
}

impl TryFrom<ModelEntry> for ModelSlot {
    type Error = String;

    fn try_from(entry: ModelEntry) -> Result<Self, String> {
        if entry.api_key.is_some() {
            return Err(
                "api_key is no longer used: remove it from this model. Each team \
                 adds its own model key in Setup, Models"
                    .to_string(),
            );
        }
        let default = match (entry.provider, entry.name) {
            (Some(provider), Some(name)) => Some(ModelDefault {
                provider,
                name,
                base_url: entry.base_url,
                price_input_per_mtok: entry.price_input_per_mtok,
                price_output_per_mtok: entry.price_output_per_mtok,
            }),
            (None, None) => None,
            (Some(_), None) => return Err("provider is set without name".to_string()),
            (None, Some(_)) => return Err("name is set without provider".to_string()),
        };
        Ok(ModelSlot {
            description: entry.description,
            default,
            max_output_tokens: entry.max_output_tokens,
            thinking_budget_tokens: entry.thinking_budget_tokens,
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersonaConfig {
    /// The slot this persona runs sessions on.
    pub model: String,
    /// The session's permission mode, enforced by its executor.
    pub permission: Permission,
    /// Which canonical tools the session may use: `"*"` for every tool, or a
    /// comma/space-separated list of canonical tool names.
    #[serde(default = "default_allowed_tools")]
    pub allowed_tools: String,
    /// What the persona is for, shown to the user when the persona is picked.
    #[serde(default)]
    pub description: String,
    /// The persona's role/behaviour prompt, read by `load_persona_prompts` at
    /// boot; not a TOML key. `None` means no role layer.
    #[serde(skip)]
    pub system_prompt: Option<String>,
}

fn default_allowed_tools() -> String {
    ALL_TOOLS.into()
}

/// The node's auto-update settings.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct NodeUpdateConfig {
    /// Whether the node applies the control plane's version on its own.
    pub enabled: bool,
    /// Base URL of the release feed the node fetches update archives from,
    /// overriding the `BOSUN_UPDATE_BASE_URL` mirror and the GitHub Releases
    /// default.
    pub base_url: Option<String>,
}

impl Default for NodeUpdateConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            base_url: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct NodeConfig {
    pub cp_url: String,
    pub node_name: String,
    pub work_dir: PathBuf,
    pub browse_roots: Vec<PathBuf>,
    pub ca_cert: Option<PathBuf>,
    pub update: NodeUpdateConfig,
}

impl Default for NodeConfig {
    fn default() -> Self {
        Self {
            cp_url: "http://127.0.0.1:8090".into(),
            node_name: "node".into(),
            work_dir: "work".into(),
            browse_roots: Vec::new(),
            ca_cert: None,
            update: NodeUpdateConfig::default(),
        }
    }
}

/// A `NodeConfig` the node refuses to start with.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum NodeConfigError {
    #[error("cp_url {cp_url} is not an http or https URL")]
    CpUrlInvalid { cp_url: String },
    #[error(
        "cp_url {cp_url} uses http to a host other than localhost, 127.0.0.1 or ::1; use https"
    )]
    CpUrlNotHttps { cp_url: String },
}

impl NodeConfig {
    /// Secret values cross the node's tunnel, so the node talks to the
    /// control plane over plain http only on its own machine.
    pub fn validate(&self) -> Result<(), NodeConfigError> {
        let invalid = || NodeConfigError::CpUrlInvalid {
            cp_url: self.cp_url.clone(),
        };
        let url = reqwest::Url::parse(&self.cp_url).map_err(|_| invalid())?;
        match url.scheme() {
            "https" => Ok(()),
            "http" => {
                // The parser writes an IP address in its shortest form, so
                // these strings match every way of writing a loopback host.
                if matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")) {
                    Ok(())
                } else {
                    Err(NodeConfigError::CpUrlNotHttps {
                        cp_url: self.cp_url.clone(),
                    })
                }
            }
            _ => Err(invalid()),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct CliConfig {
    pub cp_url: String,
}

impl Default for CliConfig {
    fn default() -> Self {
        Self {
            cp_url: "http://127.0.0.1:8090".into(),
        }
    }
}

#[derive(Debug, Error)]
pub enum SecretValueError {
    #[error("environment variable {var} is not set")]
    MissingEnvVar { var: String },
}

/// Resolves a config value that may name an environment variable: `env:VAR`
/// reads `VAR` (missing or empty is an error), and anything else is used
/// literally. Only operator config goes through it: every team shares the
/// control plane's environment, so a value a team enters is never resolved.
pub fn resolve_secret_value(value: &str) -> Result<String, SecretValueError> {
    match value.strip_prefix("env:") {
        Some(var) => match std::env::var(var) {
            Ok(value) if !value.is_empty() => Ok(value),
            _ => Err(SecretValueError::MissingEnvVar {
                var: var.to_string(),
            }),
        },
        None => Ok(value.to_string()),
    }
}

/// Whether `value` has the `env:VAR` form that `resolve_secret_value` reads
/// from the environment.
pub fn names_env_var(value: &str) -> bool {
    value.starts_with("env:")
}

pub fn load_config<T>(path: &Path) -> Result<T, anyhow::Error>
where
    T: Default + DeserializeOwned,
{
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read config from {}", path.display()))?;
    let config = toml::from_str(&text)
        .with_context(|| format!("failed to parse config from {}", path.display()))?;
    Ok(config)
}

/// Load a config file, returning `T::default()` when the file does not exist.
pub fn load_config_if_exists<T>(path: &Path) -> Result<T, anyhow::Error>
where
    T: Default + DeserializeOwned,
{
    let Ok(text) = std::fs::read_to_string(path) else {
        return Ok(T::default());
    };
    toml::from_str(&text).with_context(|| format!("failed to parse config from {}", path.display()))
}

/// Path to the CLI config file: `$XDG_CONFIG_HOME` or `$HOME/.config`, then
/// `bosun/config.toml`.
pub fn cli_config_path() -> PathBuf {
    cli_config_path_with(
        std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
        std::env::var_os("HOME").map(PathBuf::from),
    )
}

fn cli_config_path_with(xdg_config_home: Option<PathBuf>, home: Option<PathBuf>) -> PathBuf {
    let base = xdg_config_home
        .or_else(|| home.map(|home| home.join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("bosun").join("config.toml")
}

pub fn load_cli_config() -> Result<CliConfig, anyhow::Error> {
    load_config_if_exists(&cli_config_path())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn empty_config_uses_defaults() {
        let config: ControlConfig = toml::from_str("").unwrap();
        assert_eq!(config.listen_addr, "127.0.0.1:8090");
        assert_eq!(config.node_timeout_secs, 30);
    }

    #[test]
    fn empty_config_defaults_data_dir_and_empty_maps() {
        let config: ControlConfig = toml::from_str("").unwrap();
        assert_eq!(config.data_dir, PathBuf::from("data"));
        assert!(config.models.is_empty());
        assert!(config.personas.is_empty());
        assert_eq!(config.default_persona, None);
    }

    #[test]
    fn sparse_config_keeps_the_data_dir_default() {
        let config: ControlConfig = toml::from_str("listen_addr = \"0.0.0.0:9000\"").unwrap();
        assert_eq!(config.data_dir, PathBuf::from("data"));
    }

    #[test]
    fn nudge_defaults_to_true_and_parses_false() {
        let config: ControlConfig = toml::from_str("").unwrap();
        assert!(config.nudge);
        let config: ControlConfig = toml::from_str("nudge = false").unwrap();
        assert!(!config.nudge);
    }

    #[test]
    fn github_token_defaults_to_none_and_parses_a_value() {
        let config: ControlConfig = toml::from_str("").unwrap();
        assert_eq!(config.github_token, None);
        let config: ControlConfig = toml::from_str("github_token = \"env:GITHUB_TOKEN\"").unwrap();
        assert_eq!(config.github_token.as_deref(), Some("env:GITHUB_TOKEN"));
    }

    #[test]
    fn oauth_redirect_uri_defaults_to_none_and_parses_a_value() {
        let config: ControlConfig = toml::from_str("").unwrap();
        assert_eq!(config.oauth_redirect_uri, None);
        let config: ControlConfig =
            toml::from_str("oauth_redirect_uri = \"http://127.0.0.1:8090/mcp/oauth/callback\"")
                .unwrap();
        assert_eq!(
            config.oauth_redirect_uri.as_deref(),
            Some("http://127.0.0.1:8090/mcp/oauth/callback")
        );
    }

    #[test]
    fn database_urls_default_to_empty_and_parse_values() {
        let config: ControlConfig = toml::from_str("").unwrap();
        assert_eq!(config.database_url, "");
        assert_eq!(config.database_owner_url, None);
        let config: ControlConfig = toml::from_str(
            "database_url = \"env:DATABASE_URL\"\ndatabase_owner_url = \"postgres://o@db/bosun\"",
        )
        .unwrap();
        assert_eq!(config.database_url, "env:DATABASE_URL");
        assert_eq!(
            config.database_owner_url.as_deref(),
            Some("postgres://o@db/bosun")
        );
    }

    #[test]
    fn public_url_defaults_to_none_and_parses_a_value() {
        let config: ControlConfig = toml::from_str("").unwrap();
        assert_eq!(config.public_url, None);
        let config: ControlConfig =
            toml::from_str("public_url = \"https://bosun.example.com\"").unwrap();
        assert_eq!(
            config.public_url.as_deref(),
            Some("https://bosun.example.com")
        );
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn master_key_from(toml_text: &str, value: Option<&str>) -> Result<MasterKey, MasterKeyError> {
        let config: ControlConfig = toml::from_str(toml_text).unwrap();
        config.master_key(|var| {
            assert_eq!(var, "BOSUN_MASTER_KEY");
            value.map(str::to_string)
        })
    }

    const MASTER_KEY_ENV: &str = "master_key = \"env:BOSUN_MASTER_KEY\"";

    #[test]
    fn a_master_key_of_32_bytes_in_base64_is_accepted() {
        let key = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
        assert!(master_key_from(MASTER_KEY_ENV, Some(key)).is_ok());
        assert!(master_key_from(MASTER_KEY_ENV, Some(&format!("{key}\n"))).is_ok());
    }

    #[test]
    fn a_bad_master_key_is_refused() {
        assert_eq!(
            master_key_from("", None).unwrap_err(),
            MasterKeyError::Missing
        );
        assert_eq!(
            master_key_from(
                "master_key = \"AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=\"",
                None
            )
            .unwrap_err(),
            MasterKeyError::NotEnv
        );
        assert_eq!(
            master_key_from("master_key = \"env:\"", None).unwrap_err(),
            MasterKeyError::NotEnv
        );
        assert!(matches!(
            master_key_from(MASTER_KEY_ENV, None),
            Err(MasterKeyError::EnvUnset { .. })
        ));
        assert!(matches!(
            master_key_from(MASTER_KEY_ENV, Some("not base64!")),
            Err(MasterKeyError::NotBase64 { .. })
        ));
        // 31 and 33 bytes.
        for key in [
            "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHg==",
            "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8g",
        ] {
            assert!(matches!(
                master_key_from(MASTER_KEY_ENV, Some(key)),
                Err(MasterKeyError::WrongLength { .. })
            ));
        }
    }

    #[test]
    fn the_master_key_setting_prints_redacted() {
        let config: ControlConfig = toml::from_str(MASTER_KEY_ENV).unwrap();
        assert!(!format!("{config:?}").contains("BOSUN_MASTER_KEY"));
    }

    fn providers(toml_text: &str) -> ControlConfig {
        toml::from_str(toml_text).unwrap()
    }

    fn problems(config: &ControlConfig) -> Vec<IdentityProviderProblem> {
        config
            .identity_provider_settings(no_env)
            .unwrap_err()
            .problems
    }

    #[test]
    fn identity_providers_default_to_empty_and_need_no_public_url() {
        let config: ControlConfig = toml::from_str("").unwrap();
        assert!(config.identity_providers.is_empty());
        assert_eq!(config.identity_provider_settings(no_env).unwrap(), []);
    }

    #[test]
    fn identity_providers_parse_and_take_defaults() {
        let config = providers(
            r#"
            public_url = "https://bosun.example.com"

            [[identity_providers]]
            id = "corp"
            kind = "oidc"
            name = "Corp SSO"
            issuer = "https://id.example.com"
            client_id = "bosun"
            client_secret = "literal-secret"

            [[identity_providers]]
            id = "github"
            kind = "github"
            client_id = "gh-client"
            client_secret = "env:GH_SECRET"
            scopes = "read:user"
            "#,
        );
        let settings = config
            .identity_provider_settings(|var| (var == "GH_SECRET").then(|| "from-env".to_string()))
            .unwrap();
        assert_eq!(
            settings,
            [
                IdentityProviderSettings {
                    id: "corp".into(),
                    name: "Corp SSO".into(),
                    protocol: IdentityProtocol::Oidc {
                        issuer: "https://id.example.com".into()
                    },
                    client_id: "bosun".into(),
                    client_secret: SecretString::new("literal-secret".into()),
                    scopes: "openid email profile".into(),
                },
                IdentityProviderSettings {
                    id: "github".into(),
                    name: "github".into(),
                    protocol: IdentityProtocol::Github,
                    client_id: "gh-client".into(),
                    client_secret: SecretString::new("from-env".into()),
                    scopes: "read:user".into(),
                },
            ]
        );
    }

    #[test]
    fn a_github_provider_defaults_its_scopes() {
        let config = providers(
            r#"
            public_url = "https://bosun.example.com"
            [[identity_providers]]
            id = "gh"
            kind = "github"
            client_id = "c"
            client_secret = "s"
            "#,
        );
        let settings = config.identity_provider_settings(no_env).unwrap();
        assert_eq!(settings[0].scopes, "read:user user:email");
    }

    #[test]
    fn an_unknown_identity_provider_field_or_kind_fails_parsing() {
        for text in [
            "[[identity_providers]]\nid = \"a\"\nkind = \"saml\"\nclient_id = \"c\"\nclient_secret = \"s\"",
            "[[identity_providers]]\nid = \"a\"\nkind = \"github\"\nclient_id = \"c\"\nclient_secret = \"s\"\nsecret = \"x\"",
        ] {
            assert!(toml::from_str::<ControlConfig>(text).is_err(), "{text}");
        }
    }

    #[test]
    fn a_provider_without_public_url_is_refused() {
        let config = providers(
            r#"
            [[identity_providers]]
            id = "gh"
            kind = "github"
            client_id = "c"
            client_secret = "s"
            "#,
        );
        assert_eq!(
            problems(&config),
            [IdentityProviderProblem::PublicUrlMissing]
        );
    }

    #[test]
    fn a_shared_id_is_refused_once() {
        let config = providers(
            r#"
            public_url = "https://bosun.example.com"
            [[identity_providers]]
            id = "gh"
            kind = "github"
            client_id = "c"
            client_secret = "s"
            [[identity_providers]]
            id = "gh"
            kind = "github"
            client_id = "c"
            client_secret = "s"
            [[identity_providers]]
            id = "gh"
            kind = "github"
            client_id = "c"
            client_secret = "s"
            "#,
        );
        assert_eq!(
            problems(&config),
            [IdentityProviderProblem::DuplicateId { id: "gh".into() }]
        );
    }

    #[test]
    fn an_id_outside_the_allowed_characters_is_refused() {
        for id in ["", "Corp", "corp_sso", "corp sso", "corp/sso", "cörp"] {
            let config = providers(&format!(
                r#"
                public_url = "https://bosun.example.com"
                [[identity_providers]]
                id = "{id}"
                kind = "github"
                client_id = "c"
                client_secret = "s"
                "#
            ));
            assert_eq!(
                problems(&config),
                [IdentityProviderProblem::InvalidId { id: id.into() }],
                "{id}"
            );
        }
    }

    #[test]
    fn an_oidc_provider_without_issuer_is_refused() {
        for issuer in ["", "issuer = \"\""] {
            let config = providers(&format!(
                r#"
                public_url = "https://bosun.example.com"
                [[identity_providers]]
                id = "corp"
                kind = "oidc"
                client_id = "c"
                client_secret = "s"
                {issuer}
                "#
            ));
            assert_eq!(
                problems(&config),
                [IdentityProviderProblem::IssuerMissing { id: "corp".into() }]
            );
        }
    }

    #[test]
    fn a_github_provider_with_an_issuer_is_refused() {
        let config = providers(
            r#"
            public_url = "https://bosun.example.com"
            [[identity_providers]]
            id = "gh"
            kind = "github"
            issuer = "https://github.com"
            client_id = "c"
            client_secret = "s"
            "#,
        );
        assert_eq!(
            problems(&config),
            [IdentityProviderProblem::IssuerNotAllowed { id: "gh".into() }]
        );
    }

    #[test]
    fn an_unset_or_empty_client_secret_variable_is_refused() {
        let config = providers(
            r#"
            public_url = "https://bosun.example.com"
            [[identity_providers]]
            id = "gh"
            kind = "github"
            client_id = "c"
            client_secret = "env:GH_SECRET"
            "#,
        );
        let expected = [IdentityProviderProblem::ClientSecretEnvUnset {
            id: "gh".into(),
            var: "GH_SECRET".into(),
        }];
        assert_eq!(problems(&config), expected);
        let empty = config
            .identity_provider_settings(|_| Some(String::new()))
            .unwrap_err();
        assert_eq!(empty.problems, expected);
    }

    #[test]
    fn identity_provider_validation_reports_every_problem() {
        let config = providers(
            r#"
            [[identity_providers]]
            id = "Bad"
            kind = "oidc"
            client_id = "c"
            client_secret = "env:MISSING"
            "#,
        );
        assert_eq!(problems(&config).len(), 4);
    }

    #[test]
    fn identity_provider_debug_never_prints_the_client_secret() {
        let config = providers(
            r#"
            public_url = "https://bosun.example.com"
            [[identity_providers]]
            id = "gh"
            kind = "github"
            client_id = "c"
            client_secret = "literal-secret"
            "#,
        );
        assert!(!format!("{config:?}").contains("literal-secret"));
        let settings = config.identity_provider_settings(no_env).unwrap();
        assert!(!format!("{settings:?}").contains("literal-secret"));
    }

    #[test]
    fn a_model_that_sets_api_key_is_refused() {
        let parsed = toml::from_str::<ControlConfig>(
            r#"
            [models.main]
            provider = "anthropic"
            name = "claude-sonnet-4-5"
            api_key = "env:ANTHROPIC_API_KEY"
            "#,
        );
        let error = parsed.unwrap_err().to_string();
        assert!(error.contains("api_key is no longer used"), "{error}");
    }

    #[test]
    fn a_model_with_provider_and_name_has_a_default() {
        let config: ControlConfig = toml::from_str(
            r#"
            [models.flash]
            description = "Fast and cheap"
            provider = "openai"
            name = "gpt-4o-mini"
            price_input_per_mtok = 0.15
            max_output_tokens = 8192
            "#,
        )
        .unwrap();
        let flash = &config.models["flash"];
        assert_eq!(flash.description, "Fast and cheap");
        assert_eq!(flash.max_output_tokens, Some(8192));
        let default = flash.default.as_ref().unwrap();
        assert_eq!(default.provider, "openai");
        assert_eq!(default.name, "gpt-4o-mini");
        assert_eq!(default.price_input_per_mtok, 0.15);
    }

    #[test]
    fn a_model_with_neither_provider_nor_name_has_no_default() {
        let config: ControlConfig = toml::from_str(
            r#"
            [models.flash]
            description = "Fast and cheap"
            thinking_budget_tokens = 4000
            "#,
        )
        .unwrap();
        let flash = &config.models["flash"];
        assert_eq!(flash.description, "Fast and cheap");
        assert_eq!(flash.thinking_budget_tokens, Some(4000));
        assert!(flash.default.is_none());
    }

    #[test]
    fn a_model_with_only_one_of_provider_and_name_is_refused() {
        for (field, problem) in [
            ("provider = \"openai\"", "provider is set without name"),
            ("name = \"gpt-4o-mini\"", "name is set without provider"),
        ] {
            let error = toml::from_str::<ControlConfig>(&format!("[models.flash]\n{field}\n"))
                .unwrap_err()
                .to_string();
            assert!(error.contains(problem), "{error}");
            assert!(error.contains("[models.flash]"), "{error}");
        }
    }

    #[test]
    fn a_persona_on_a_slot_without_a_default_loads() {
        let config: ControlConfig = toml::from_str(
            r#"
            [models.flash]
            description = "Fast and cheap"

            [personas.coder]
            model = "flash"
            permission = "read_write"
            "#,
        )
        .unwrap();
        assert!(config.validate_personas().is_ok());
    }

    #[test]
    fn allow_private_model_urls_defaults_to_false_and_parses_true() {
        assert!(!ControlConfig::default().allow_private_model_urls);
        let config: ControlConfig = toml::from_str("allow_private_model_urls = true").unwrap();
        assert!(config.allow_private_model_urls);
    }

    #[test]
    fn env_value_is_read_from_the_environment() {
        let var = "BOSUN_TEST_SECRET_VALUE";
        unsafe {
            std::env::set_var(var, "from-env");
        }
        assert_eq!(
            resolve_secret_value(&format!("env:{var}")).unwrap(),
            "from-env"
        );
    }

    #[test]
    fn missing_or_empty_env_value_is_an_error() {
        let missing = "BOSUN_TEST_MISSING_SECRET_VALUE";
        let empty = "BOSUN_TEST_EMPTY_SECRET_VALUE";
        unsafe {
            std::env::remove_var(missing);
            std::env::set_var(empty, "");
        }
        assert!(matches!(
            resolve_secret_value(&format!("env:{missing}")),
            Err(SecretValueError::MissingEnvVar { var }) if var == missing
        ));
        assert!(matches!(
            resolve_secret_value(&format!("env:{empty}")),
            Err(SecretValueError::MissingEnvVar { .. })
        ));
    }

    #[test]
    fn literal_value_is_used_as_is() {
        assert_eq!(resolve_secret_value("literal").unwrap(), "literal");
    }

    #[test]
    fn parked_after_days_defaults_to_three() {
        let config: ControlConfig = toml::from_str("").unwrap();
        assert_eq!(config.parked_after_days, 3);
        let config: ControlConfig = toml::from_str("parked_after_days = 7").unwrap();
        assert_eq!(config.parked_after_days, 7);
    }

    #[test]
    fn cors_origins_defaults_to_empty_and_parses_a_list() {
        let config: ControlConfig = toml::from_str("").unwrap();
        assert!(config.cors_origins.is_empty());
        let config: ControlConfig =
            toml::from_str("cors_origins = [\"tauri://localhost\"]").unwrap();
        assert_eq!(config.cors_origins, ["tauri://localhost"]);
    }

    #[test]
    fn config_parses_models_and_personas() {
        let config: ControlConfig = toml::from_str(
            r#"
            default_persona = "coder"
            [models.main]
            provider = "anthropic"
            name = "claude-sonnet-4-5"
            base_url = "https://api.anthropic.com"

            [models.cheap]
            provider = "openai"
            name = "gpt-4o-mini"

            [personas.coder]
            model = "main"
            permission = "read_write"
            allowed_tools = "*"
            description = "Makes changes directly"

            [personas.reviewer]
            model = "cheap"
            permission = "read_only"

            "#,
        )
        .unwrap();
        assert_eq!(config.data_dir, PathBuf::from("data"));
        assert_eq!(config.models.len(), 2);
        assert_eq!(config.personas.len(), 2);
        assert_eq!(config.default_persona.as_deref(), Some("coder"));

        let main = config.models["main"].default.as_ref().unwrap();
        assert_eq!(main.provider, "anthropic");
        assert_eq!(main.name, "claude-sonnet-4-5");
        assert_eq!(main.base_url.as_deref(), Some("https://api.anthropic.com"));

        let cheap = config.models["cheap"].default.as_ref().unwrap();
        assert_eq!(cheap.provider, "openai");
        assert_eq!(cheap.name, "gpt-4o-mini");
        assert_eq!(cheap.base_url, None);

        let coder = &config.personas["coder"];
        assert_eq!(coder.model, "main");
        assert_eq!(coder.permission, Permission::ReadWrite);
        assert_eq!(coder.allowed_tools, "*");
        assert_eq!(coder.description, "Makes changes directly");

        let reviewer = &config.personas["reviewer"];
        assert_eq!(reviewer.model, "cheap");
        assert_eq!(reviewer.permission, Permission::ReadOnly);
        assert_eq!(reviewer.allowed_tools, "*");
        assert_eq!(reviewer.description, "");
        assert_eq!(
            reviewer.system_prompt, None,
            "prompts come from files, not TOML"
        );
    }

    #[test]
    fn persona_allowed_tools_defaults_to_star() {
        let config: ControlConfig = toml::from_str(
            r#"
            [models.main]
            provider = "anthropic"
            name = "claude-sonnet-4-5"

            [personas.coder]
            model = "main"
            permission = "read_write"
            "#,
        )
        .unwrap();
        assert_eq!(config.personas["coder"].allowed_tools, "*");
    }

    #[test]
    fn validate_personas_accepts_a_valid_catalog() {
        let config: ControlConfig = toml::from_str(
            r#"
            default_persona = "coder"
            [models.main]
            provider = "anthropic"
            name = "claude-sonnet-4-5"

            [personas.coder]
            model = "main"
            permission = "read_write"
            allowed_tools = "shell, file_read, history_read"

            [personas.looker]
            model = "main"
            permission = "read_only"

            "#,
        )
        .unwrap();
        assert!(config.validate_personas().is_ok());
    }

    #[test]
    fn validate_personas_rejects_an_unknown_model() {
        let config: ControlConfig = toml::from_str(
            r#"
            [personas.coder]
            model = "ghost"
            permission = "read_write"
            "#,
        )
        .unwrap();
        let err = config.validate_personas().unwrap_err();
        assert_eq!(
            err.problems,
            ["persona coder references model ghost which is not configured"]
        );
    }

    #[test]
    fn validate_personas_rejects_unknown_allowed_tools() {
        let config: ControlConfig = toml::from_str(
            r#"
            [models.main]
            provider = "anthropic"
            name = "claude-sonnet-4-5"

            [personas.coder]
            model = "main"
            permission = "read_write"
            allowed_tools = "shell, websurf"
            "#,
        )
        .unwrap();
        let err = config.validate_personas().unwrap_err();
        assert_eq!(
            err.problems,
            ["persona coder allows unknown tool(s): websurf"]
        );
    }

    #[test]
    fn validate_personas_rejects_an_unknown_default_persona() {
        let config: ControlConfig = toml::from_str(
            r#"
            default_persona = "ghost"
            [models.main]
            provider = "anthropic"
            name = "claude-sonnet-4-5"

            [personas.coder]
            model = "main"
            permission = "read_write"

            "#,
        )
        .unwrap();
        let err = config.validate_personas().unwrap_err();
        assert_eq!(
            err.problems,
            ["default_persona ghost is not a configured persona"]
        );
    }

    #[test]
    fn validate_personas_reports_every_problem() {
        let config: ControlConfig = toml::from_str(
            r#"
            default_persona = "missing"
            [personas.coder]
            model = "ghost"
            permission = "read_write"
            allowed_tools = "websurf"

            "#,
        )
        .unwrap();
        let err = config.validate_personas().unwrap_err();
        assert_eq!(err.problems.len(), 3);
    }

    #[test]
    fn validate_personas_accepts_no_personas() {
        let config: ControlConfig = toml::from_str("").unwrap();
        assert!(config.validate_personas().is_ok());
    }

    #[test]
    fn persona_prompts_are_loaded_from_the_data_dir() {
        let dir = tempfile::tempdir().unwrap();
        let personas_dir = dir.path().join("personas");
        std::fs::create_dir_all(&personas_dir).unwrap();
        std::fs::write(personas_dir.join("coder.md"), "You are the coder.").unwrap();
        std::fs::write(personas_dir.join("reviewer.md"), "You review.").unwrap();

        let mut config: ControlConfig = toml::from_str(&format!(
            r#"
            data_dir = "{}"

            [personas.coder]
            model = "main"
            permission = "read_write"

            [personas.reviewer]
            model = "main"
            permission = "read_only"

            [personas.bare]
            model = "main"
            permission = "read_write"
            "#,
            dir.path().display()
        ))
        .unwrap();
        assert_eq!(config.personas["coder"].system_prompt, None);

        config.load_persona_prompts().unwrap();

        assert_eq!(
            config.personas["coder"].system_prompt.as_deref(),
            Some("You are the coder.")
        );
        assert_eq!(
            config.personas["reviewer"].system_prompt.as_deref(),
            Some("You review.")
        );
        assert_eq!(
            config.personas["bare"].system_prompt, None,
            "a persona without a prompt file keeps no role layer"
        );
    }

    #[test]
    fn persona_prompts_without_a_personas_dir_stay_empty() {
        let dir = tempfile::tempdir().unwrap();
        let mut config: ControlConfig = toml::from_str(&format!(
            r#"
            data_dir = "{}"

            [personas.coder]
            model = "main"
            permission = "read_write"
            "#,
            dir.path().display()
        ))
        .unwrap();
        config.load_persona_prompts().unwrap();
        assert_eq!(config.personas["coder"].system_prompt, None);
    }

    #[test]
    fn model_without_prices_defaults_to_zero() {
        let config: ControlConfig = toml::from_str(
            r#"
            [models.main]
            provider = "anthropic"
            name = "claude-sonnet-4-5"
            "#,
        )
        .unwrap();
        let main = config.models["main"].default.as_ref().unwrap();
        assert_eq!(main.price_input_per_mtok, 0.0);
        assert_eq!(main.price_output_per_mtok, 0.0);
    }

    #[test]
    fn partial_config_overrides_defaults() {
        let config: ControlConfig = toml::from_str("listen_addr = \"0.0.0.0:9000\"").unwrap();
        assert_eq!(config.listen_addr, "0.0.0.0:9000");
        assert_eq!(config.node_timeout_secs, 30);
    }

    #[test]
    fn load_missing_file_is_err() {
        assert!(load_config::<ControlConfig>(Path::new("/nonexistent/bosun.toml")).is_err());
    }

    #[test]
    fn node_config_defaults_to_no_browse_roots() {
        let config: NodeConfig = toml::from_str("").unwrap();
        assert!(config.browse_roots.is_empty());
    }

    fn node_config_with_cp_url(cp_url: &str) -> NodeConfig {
        NodeConfig {
            cp_url: cp_url.into(),
            ..NodeConfig::default()
        }
    }

    #[test]
    fn node_config_accepts_https_and_loopback_http() {
        for cp_url in [
            "https://bosun.example.com",
            "https://10.0.0.5:8090",
            "http://localhost:8090",
            "http://127.0.0.1:8090",
            "http://[::1]:8090",
            "http://[0:0:0:0:0:0:0:1]:8090",
        ] {
            assert_eq!(
                node_config_with_cp_url(cp_url).validate(),
                Ok(()),
                "{cp_url}"
            );
        }
        assert_eq!(NodeConfig::default().validate(), Ok(()));
    }

    #[test]
    fn node_config_refuses_http_to_a_host_that_is_not_loopback() {
        for cp_url in [
            "http://bosun.example.com",
            "http://10.0.0.5:8090",
            "http://control:8090",
            "http://127.0.0.2:8090",
            "http://localhost.example.com",
        ] {
            assert!(
                matches!(
                    node_config_with_cp_url(cp_url).validate(),
                    Err(NodeConfigError::CpUrlNotHttps { .. })
                ),
                "{cp_url}"
            );
        }
    }

    #[test]
    fn node_config_refuses_a_cp_url_that_is_not_http_or_https() {
        for cp_url in ["ftp://bosun.example.com", "bosun.example.com", ""] {
            assert!(
                matches!(
                    node_config_with_cp_url(cp_url).validate(),
                    Err(NodeConfigError::CpUrlInvalid { .. })
                ),
                "{cp_url}"
            );
        }
    }

    #[test]
    fn node_update_defaults_to_enabled() {
        let config: NodeConfig = toml::from_str("").unwrap();
        assert!(config.update.enabled);
    }

    #[test]
    fn node_update_can_be_disabled() {
        let config: NodeConfig = toml::from_str("[update]\nenabled = false").unwrap();
        assert!(!config.update.enabled);
    }

    #[test]
    fn node_update_defaults_base_url_to_none() {
        let config: NodeConfig = toml::from_str("").unwrap();
        assert_eq!(config.update.base_url, None);
    }

    #[test]
    fn node_update_parses_a_base_url_override() {
        let config: NodeConfig = toml::from_str(
            r#"
            [update]
            enabled = true
            base_url = "https://mirror.example/bosun"
            "#,
        )
        .unwrap();
        assert_eq!(
            config.update.base_url.as_deref(),
            Some("https://mirror.example/bosun")
        );
    }

    #[test]
    fn cli_config_path_uses_xdg_config_home_when_set() {
        assert_eq!(
            cli_config_path_with(Some(PathBuf::from("/cfg")), Some(PathBuf::from("/home"))),
            PathBuf::from("/cfg/bosun/config.toml")
        );
    }

    #[test]
    fn cli_config_path_falls_back_to_home_config_dir() {
        assert_eq!(
            cli_config_path_with(None, Some(PathBuf::from("/home"))),
            PathBuf::from("/home/.config/bosun/config.toml")
        );
    }

    #[test]
    fn load_config_if_exists_missing_file_returns_default() {
        let dir = tempfile::tempdir().unwrap();
        let config: CliConfig = load_config_if_exists(&dir.path().join("missing.toml")).unwrap();
        assert_eq!(config.cp_url, "http://127.0.0.1:8090");
    }

    #[test]
    fn load_config_if_exists_malformed_file_is_err() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.toml");
        std::fs::write(&path, "not = = valid").unwrap();
        assert!(load_config_if_exists::<CliConfig>(&path).is_err());
    }
}
