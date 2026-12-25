//! App configuration: which AI provider + model NightOwl talks to.
//!
//! Environment defaults for provider configuration. `ProviderRegistry` layers
//! saved preferences and in-app setup over these values. API keys never belong
//! in source code or conversation records.
//!
//!   NIGHTOWL_PROVIDER   "openrouter" | "ollama"   (optional, auto-detected)
//!   NIGHTOWL_MODEL      model id for that provider (optional, has a default)
//!   OPENROUTER_API_KEY  required for OpenRouter
//!   OLLAMA_BASE_URL     optional, defaults to http://localhost:11434/v1

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderId {
    Openrouter,
    Ollama,
}

impl ProviderId {
    pub fn as_str(self) -> &'static str {
        match self {
            ProviderId::Openrouter => "openrouter",
            ProviderId::Ollama => "ollama",
        }
    }

    pub fn parse(value: &str) -> Option<ProviderId> {
        match value {
            "openrouter" => Some(ProviderId::Openrouter),
            "ollama" => Some(ProviderId::Ollama),
            _ => None,
        }
    }

    fn default_model(self) -> &'static str {
        match self {
            ProviderId::Openrouter => "anthropic/claude-sonnet-5.5",
            ProviderId::Ollama => "llama3.2",
        }
    }

    pub fn default_base_url(self) -> &'static str {
        match self {
            ProviderId::Openrouter => crate::urls::OPENROUTER_BASE_URL,
            ProviderId::Ollama => "http://localhost:11434/v1",
        }
    }
}

impl std::fmt::Display for ProviderId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSelection {
    pub provider: ProviderId,
    pub model: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppConfig {
    pub provider: ProviderId,
    pub model: String,
    /// Root URL of the provider's OpenAI-compatible API.
    #[serde(rename = "baseURL")]
    pub base_url: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub api_key: Option<String>,
    /// Known provider limits, when discovered. Ollama's effective window is user configured.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub context_window: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub max_output_tokens: Option<i64>,
}

impl AppConfig {
    pub fn selection(&self) -> ModelSelection {
        ModelSelection { provider: self.provider, model: self.model.clone() }
    }

    /// The config without credentials, safe to hand to the UI process.
    pub fn public(&self) -> AppConfig {
        AppConfig { api_key: None, ..self.clone() }
    }
}

pub type Env = HashMap<String, String>;

pub fn process_env() -> Env {
    // vars() panics on values that are not Unicode, even unrelated ones.
    normalize_env(std::env::vars_os().map(|(k, v)| (k.to_string_lossy().into_owned(), v.to_string_lossy().into_owned())), cfg!(windows))
}

/// Windows variable names ignore case; ours are all upper case.
fn normalize_env(vars: impl Iterator<Item = (String, String)>, ignore_case: bool) -> Env {
    vars.map(|(k, v)| (if ignore_case { k.to_uppercase() } else { k }, v)).collect()
}

pub(crate) fn env_trimmed<'a>(env: &'a Env, name: &str) -> Option<&'a str> {
    env.get(name).map(|v| v.trim()).filter(|v| !v.is_empty())
}

/// Builds the config from environment variables.
///
/// Provider choice:
///   1. NIGHTOWL_PROVIDER if it's set to a known provider
///   2. otherwise OpenRouter if an OpenRouter key exists
///   3. otherwise local Ollama (works offline, no key needed)
pub fn load_config(env: &Env) -> AppConfig {
    let requested = env_trimmed(env, "NIGHTOWL_PROVIDER").and_then(|v| ProviderId::parse(&v.to_lowercase()));
    let api_key = env_trimmed(env, "OPENROUTER_API_KEY");
    let provider = requested.unwrap_or(if api_key.is_some() { ProviderId::Openrouter } else { ProviderId::Ollama });
    let base_url = match provider {
        ProviderId::Ollama => env_trimmed(env, "OLLAMA_BASE_URL").unwrap_or(provider.default_base_url()).to_string(),
        ProviderId::Openrouter => provider.default_base_url().to_string(),
    };
    AppConfig {
        provider,
        model: env_trimmed(env, "NIGHTOWL_MODEL").unwrap_or(provider.default_model()).to_string(),
        base_url,
        api_key: if provider == ProviderId::Openrouter { api_key.map(str::to_string) } else { None },
        context_window: None,
        max_output_tokens: None,
    }
}

/// Returns a human-readable problem with the config, or None if it looks
/// usable. Problems are reported in the UI instead of crashing at startup.
pub fn get_config_problem(config: &AppConfig, env: &Env) -> Option<String> {
    if let Some(requested) = env_trimmed(env, "NIGHTOWL_PROVIDER")
        && ProviderId::parse(&requested.to_lowercase()).is_none()
    {
        return Some(format!("Unknown NIGHTOWL_PROVIDER \"{requested}\". Use one of: openrouter, ollama."));
    }
    if config.provider == ProviderId::Openrouter && config.api_key.as_deref().is_none_or(str::is_empty) {
        return Some("OPENROUTER_API_KEY is not set. Use /models to enter a key, or set it in your environment.".into());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn windows_variable_names_ignore_case() {
        let vars = || [("nightowl_Model".to_string(), "m".to_string())].into_iter();
        assert_eq!(env_trimmed(&normalize_env(vars(), true), "NIGHTOWL_MODEL"), Some("m"));
        assert_eq!(env_trimmed(&normalize_env(vars(), false), "NIGHTOWL_MODEL"), None);
    }

    #[test]
    fn defaults_to_ollama_without_a_key() {
        let config = load_config(&env(&[]));
        assert_eq!(config.provider, ProviderId::Ollama);
        assert_eq!(config.model, "llama3.2");
        assert_eq!(config.base_url, "http://localhost:11434/v1");
        assert_eq!(config.api_key, None);
    }

    #[test]
    fn auto_selects_openrouter_with_a_key() {
        let config = load_config(&env(&[("OPENROUTER_API_KEY", " sk-test ")]));
        assert_eq!(config.provider, ProviderId::Openrouter);
        assert_eq!(config.api_key.as_deref(), Some("sk-test"));
        assert_eq!(config.base_url, "https://openrouter.ai/api/v1");
    }

    #[test]
    fn explicit_provider_and_model_win() {
        let config = load_config(&env(&[
            ("NIGHTOWL_PROVIDER", "OLLAMA"),
            ("NIGHTOWL_MODEL", "qwen"),
            ("OPENROUTER_API_KEY", "sk"),
            ("OLLAMA_BASE_URL", "http://box:1/v1"),
        ]));
        assert_eq!(config.provider, ProviderId::Ollama);
        assert_eq!(config.model, "qwen");
        assert_eq!(config.base_url, "http://box:1/v1");
        assert_eq!(config.api_key, None, "an Ollama config never carries the cloud key");
    }

    #[test]
    fn reports_problems() {
        let bad = env(&[("NIGHTOWL_PROVIDER", "nope")]);
        assert!(get_config_problem(&load_config(&bad), &bad).unwrap().contains("Unknown NIGHTOWL_PROVIDER"));
        let cloud = env(&[("NIGHTOWL_PROVIDER", "openrouter")]);
        assert!(get_config_problem(&load_config(&cloud), &cloud).unwrap().contains("OPENROUTER_API_KEY"));
        let ok = env(&[]);
        assert_eq!(get_config_problem(&load_config(&ok), &ok), None);
    }
}
