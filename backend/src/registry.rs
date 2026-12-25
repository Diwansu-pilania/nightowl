//! Provider discovery and setup. Discovery uses provider-specific APIs; chat uses
//! the OpenAI-compatible client in `chat`.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::config::{AppConfig, Env, ModelSelection, ProviderId, env_trimmed, load_config};
use crate::context::selection_key;
use crate::settings::{ModelLimits, ProviderSettingsStore, SettingsPatch};
use crate::urls::{OPENROUTER_BASE_URL, check_api_key, check_model_id, ollama_urls};

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelInfo {
    pub provider: ProviderId,
    pub model: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_length: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<bool>,
}

/// What the UI may know about provider setup. Never contains the key itself.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderState {
    pub has_environment_selection: bool,
    pub has_configuration: bool,
    pub has_api_key: bool,
    #[serde(rename = "ollamaBaseURL")]
    pub ollama_base_url: String,
    pub credential_source: String,
}

pub struct ProviderRegistry {
    env: Env,
    pub settings: ProviderSettingsStore,
    client: reqwest::Client,
    timeout: Duration,
    /// The official API, replaceable only in tests.
    openrouter_base: String,
    runtime_key: Mutex<Option<String>>,
    runtime_ollama_url: Mutex<Option<String>>,
    cache: Mutex<HashMap<String, (Instant, Vec<ModelInfo>)>>,
}

fn positive(value: Option<&Value>) -> Option<f64> {
    value.and_then(Value::as_f64).filter(|v| v.is_finite() && *v > 0.0)
}

impl ProviderRegistry {
    pub fn new(env: Env, settings: ProviderSettingsStore) -> Self {
        ProviderRegistry {
            env,
            settings,
            client: crate::chat::http_client(),
            timeout: Duration::from_secs(10),
            openrouter_base: crate::urls::openrouter_api_base(),
            runtime_key: Mutex::new(None),
            runtime_ollama_url: Mutex::new(None),
            cache: Mutex::new(HashMap::new()),
        }
    }

    #[cfg(test)]
    pub fn with_test_endpoints(mut self, openrouter_base: &str, timeout: Duration) -> Self {
        self.openrouter_base = openrouter_base.into();
        self.timeout = timeout;
        self
    }

    pub fn has_environment_selection(&self) -> bool {
        env_trimmed(&self.env, "NIGHTOWL_PROVIDER").is_some() || env_trimmed(&self.env, "NIGHTOWL_MODEL").is_some()
    }

    pub fn has_configuration(&self) -> Result<bool> {
        Ok(self.has_environment_selection()
            || self.api_key()?.is_some()
            || env_trimmed(&self.env, "OLLAMA_BASE_URL").is_some()
            || self.settings.load()?.default_selection.is_some())
    }

    pub fn api_key(&self) -> Result<Option<String>> {
        if let Some(key) = self.runtime_key.lock().expect("lock").clone() {
            return Ok(Some(key));
        }
        match env_trimmed(&self.env, "OPENROUTER_API_KEY") {
            Some(key) => Ok(Some(key.to_string())),
            None => self.settings.read_key(),
        }
    }

    pub fn ollama_base_url(&self) -> Result<String> {
        let runtime = self.runtime_ollama_url.lock().expect("lock").clone();
        let url = match runtime {
            Some(url) => url,
            None => match env_trimmed(&self.env, "OLLAMA_BASE_URL") {
                Some(url) => url.to_string(),
                None => self.settings.load()?.ollama_base_url.unwrap_or_else(|| "http://localhost:11434/v1".into()),
            },
        };
        Ok(ollama_urls(&url)?.base_url)
    }

    pub fn credential_source(&self) -> Result<&'static str> {
        Ok(if self.runtime_key.lock().expect("lock").is_some() {
            "this run"
        } else if env_trimmed(&self.env, "OPENROUTER_API_KEY").is_some() {
            "environment"
        } else if self.settings.read_key()?.is_some() {
            "local credentials file"
        } else {
            "not configured"
        })
    }

    pub fn state(&self) -> Result<ProviderState> {
        Ok(ProviderState {
            has_environment_selection: self.has_environment_selection(),
            has_configuration: self.has_configuration()?,
            has_api_key: self.api_key()?.is_some(),
            ollama_base_url: self.ollama_base_url()?,
            credential_source: self.credential_source()?.into(),
        })
    }

    fn openrouter_models_url(&self) -> String {
        format!("{}/models", self.openrouter_base)
    }

    pub fn config_for(&self, selection: &ModelSelection) -> Result<AppConfig> {
        let model = check_model_id(&selection.model)?;
        let (context_window, max_output_tokens) = match selection.provider {
            ProviderId::Openrouter => {
                let cached = self
                    .cache
                    .lock()
                    .expect("lock")
                    .get(&self.openrouter_models_url())
                    .and_then(|(_, models)| models.iter().find(|m| m.model == selection.model).cloned());
                match cached.filter(|m| m.context_length.is_some()) {
                    Some(m) => (m.context_length, m.max_output_tokens),
                    None => self
                        .settings
                        .load()?
                        .model_limits
                        .and_then(|limits| limits.get(&selection_key(selection)).copied())
                        .map(|l| (Some(l.context_window), l.max_output_tokens))
                        .unwrap_or((None, None)),
                }
            }
            ProviderId::Ollama => (None, None),
        };
        Ok(AppConfig {
            provider: selection.provider,
            model,
            base_url: match selection.provider {
                ProviderId::Openrouter => OPENROUTER_BASE_URL.into(),
                ProviderId::Ollama => self.ollama_base_url()?,
            },
            api_key: match selection.provider {
                ProviderId::Openrouter => self.api_key()?,
                ProviderId::Ollama => None,
            },
            context_window,
            max_output_tokens,
        })
    }

    pub fn initial_config(&self) -> Result<AppConfig> {
        let settings = self.settings.load()?;
        let mut env = self.env.clone();
        match self.api_key()? {
            Some(key) => env.insert("OPENROUTER_API_KEY".into(), key),
            None => env.remove("OPENROUTER_API_KEY"),
        };
        let fallback = load_config(&env);
        let saved = settings.default_selection;
        let provider = if env_trimmed(&self.env, "NIGHTOWL_PROVIDER").is_some() {
            fallback.provider
        } else {
            saved.as_ref().map(|s| s.provider).unwrap_or(fallback.provider)
        };
        let model = match env_trimmed(&self.env, "NIGHTOWL_MODEL") {
            Some(model) => model.to_string(),
            None => match saved.filter(|s| s.provider == provider) {
                Some(saved) => saved.model,
                None => load_config(&HashMap::from([("NIGHTOWL_PROVIDER".to_string(), provider.as_str().to_string())])).model,
            },
        };
        self.config_for(&ModelSelection { provider, model })
    }

    fn provider_name(&self, url: &str) -> &'static str {
        if url.starts_with(&self.openrouter_base) { "OpenRouter" } else { "Ollama" }
    }

    async fn json(&self, url: &str, post: Option<Value>, key: Option<&str>) -> Result<Map<String, Value>> {
        let provider = self.provider_name(url);
        let mut request = match &post {
            Some(body) => self.client.post(url).json(body),
            None => self.client.get(url),
        };
        if let Some(key) = key {
            request = request.bearer_auth(key);
        }
        let response = match tokio::time::timeout(self.timeout, request.send()).await {
            Err(_) => bail!("The provider did not respond in time. Check the connection and retry."),
            // Do not echo URLs, response bodies, or arbitrary fetch errors that can contain credentials.
            Ok(Err(_)) => {
                bail!(if provider == "OpenRouter" {
                    "Could not reach OpenRouter. Check your connection."
                } else {
                    "Could not reach Ollama. Start it with ollama serve, or edit the server URL."
                })
            }
            Ok(Ok(response)) => response,
        };
        let status = response.status().as_u16();
        if response.status().is_redirection() {
            bail!(if provider == "OpenRouter" {
                "Could not reach OpenRouter. Check your connection."
            } else {
                "Could not reach Ollama. Start it with ollama serve, or edit the server URL."
            });
        }
        if !response.status().is_success() {
            match status {
                401 | 403 => bail!("{provider} rejected access. Check your API key or server permissions ({status})."),
                402 => bail!("OpenRouter credits are unavailable. Add credits or select an Ollama model."),
                429 => bail!("{provider} is rate limited. Wait and retry, or choose another provider."),
                404 => bail!("{provider} could not find the model or endpoint (404). Check the model ID and server URL."),
                _ => bail!("{provider} returned HTTP {status}. Try again later."),
            }
        }
        let body = match tokio::time::timeout(self.timeout, response.bytes()).await {
            Err(_) => bail!("The provider did not respond in time. Check the connection and retry."),
            Ok(Err(_)) => bail!("The provider returned an unexpected response."),
            Ok(Ok(body)) => body,
        };
        let value: Value = serde_json::from_slice(&body).map_err(|_| anyhow!("The provider returned invalid JSON. Check the server URL."))?;
        match value {
            Value::Object(map) => Ok(map),
            _ => bail!("The provider returned an unexpected response."),
        }
    }

    pub async fn configure_key(&self, value: &str, remember: bool) -> Result<()> {
        let key = check_api_key(value)?;
        let url = format!("{}/key", self.openrouter_base);
        self.json(&url, None, Some(&key)).await.map_err(|e| anyhow!(e.to_string().replace(&key, "[redacted]")))?;
        if remember {
            self.settings.save_key(&key)?;
        }
        *self.runtime_key.lock().expect("lock") = Some(key);
        Ok(())
    }

    pub async fn configure_ollama(&self, value: &str) -> Result<()> {
        let urls = ollama_urls(value)?;
        let body = self.json(&format!("{}/tags", urls.api_url), None, None).await?;
        if !body.get("models").is_some_and(Value::is_array) {
            bail!("This server did not return an Ollama model list.");
        }
        self.settings.update(SettingsPatch { ollama_base_url: Some(urls.base_url.clone()), ..Default::default() })?;
        *self.runtime_ollama_url.lock().expect("lock") = Some(urls.base_url);
        self.cache.lock().expect("lock").clear();
        Ok(())
    }

    pub async fn models(&self, provider: ProviderId, refresh: bool) -> Result<Vec<ModelInfo>> {
        let url = match provider {
            ProviderId::Openrouter => self.openrouter_models_url(),
            ProviderId::Ollama => format!("{}/tags", ollama_urls(&self.ollama_base_url()?)?.api_url),
        };
        if !refresh
            && let Some((time, models)) = self.cache.lock().expect("lock").get(&url)
            && time.elapsed() < Duration::from_secs(300)
        {
            return Ok(models.clone());
        }
        let body = self.json(&url, None, None).await?;
        let entries = body.get(if provider == ProviderId::Openrouter { "data" } else { "models" });
        let Some(entries) = entries.and_then(Value::as_array) else { bail!("The provider did not return a model list.") };
        let mut models: Vec<ModelInfo> = Vec::new();
        for row in entries.iter().filter_map(Value::as_object) {
            let id = match provider {
                ProviderId::Openrouter => row.get("id"),
                ProviderId::Ollama => row.get("name").filter(|v| !v.is_null()).or_else(|| row.get("model")),
            };
            let Some(id) = id.and_then(Value::as_str) else { continue };
            if check_model_id(id).is_err() {
                continue;
            }
            if provider == ProviderId::Openrouter
                && let Some(modalities) = row.get("architecture").and_then(|a| a.get("output_modalities")).and_then(Value::as_array)
                && !modalities.iter().any(|m| m == "text")
            {
                continue;
            }
            let name = row
                .get("name")
                .and_then(Value::as_str)
                .map(|n| n.chars().map(|c| if (c as u32) < 0x20 || c as u32 == 0x7f { ' ' } else { c }).collect())
                .unwrap_or_else(|| id.to_string());
            let mut info = ModelInfo { provider, model: id.to_string(), name, context_length: None, max_output_tokens: None, tools: None };
            if provider == ProviderId::Openrouter {
                info.context_length = positive(row.get("context_length")).filter(|v| *v >= 1024.0).map(|v| (v.floor() as i64).min(2_000_000));
                info.max_output_tokens = positive(row.get("top_provider").and_then(|t| t.get("max_completion_tokens"))).map(|v| v.floor() as i64);
                info.tools = row.get("supported_parameters").and_then(Value::as_array).map(|p| p.iter().any(|v| v == "tools"));
            }
            models.push(info);
        }
        // Later entries win for duplicate IDs, as with a Map keyed by model.
        let mut unique: HashMap<String, ModelInfo> = HashMap::new();
        for model in models {
            unique.insert(model.model.clone(), model);
        }
        let mut unique: Vec<ModelInfo> = unique.into_values().collect();
        unique.sort_by(|a, b| a.model.cmp(&b.model));
        self.cache.lock().expect("lock").insert(url, (Instant::now(), unique.clone()));
        Ok(unique)
    }

    pub async fn validate(&self, selection: &ModelSelection) -> Result<AppConfig> {
        let config = self.config_for(selection)?;
        match selection.provider {
            ProviderId::Openrouter => {
                let Some(key) = config.api_key.clone() else {
                    bail!("OpenRouter needs an API key. Configure it here or set OPENROUTER_API_KEY.");
                };
                let key = check_api_key(&key)?;
                let url = format!("{}/key", self.openrouter_base);
                self.json(&url, None, Some(&key)).await.map_err(|e| anyhow!(e.to_string().replace(&key, "[redacted]")))?;
            }
            ProviderId::Ollama => {
                let api = ollama_urls(&config.base_url)?.api_url;
                self.json(&format!("{api}/show"), Some(json!({ "model": config.model })), None).await?;
            }
        }
        Ok(config)
    }

    pub fn remember_selection(&self, selection: &ModelSelection) -> Result<()> {
        let config = self.config_for(selection)?;
        let model_limits = match config.context_window {
            Some(context_window) => {
                let mut limits = self.settings.load()?.model_limits.unwrap_or_default();
                limits.insert(selection_key(selection), ModelLimits { context_window, max_output_tokens: config.max_output_tokens });
                Some(limits)
            }
            None => None,
        };
        self.settings.update(SettingsPatch {
            default_selection: Some(ModelSelection { provider: selection.provider, model: selection.model.clone() }),
            model_limits,
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{MockServer, Reply};

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn registry(server: &MockServer, pairs: &[(&str, &str)], settings: ProviderSettingsStore) -> ProviderRegistry {
        ProviderRegistry::new(env(pairs), settings).with_test_endpoints(&format!("{}/cloud", server.origin), Duration::from_secs(5))
    }

    #[tokio::test]
    async fn local_discovery_never_contacts_the_cloud_or_sends_a_key() {
        let server = MockServer::start(|_| Reply::json(json!({ "models": [{ "name": "qwen:test" }] }))).await;
        let base = format!("{}/proxy/v1", server.origin);
        let registry = registry(&server, &[("OPENROUTER_API_KEY", "cloud-secret"), ("OLLAMA_BASE_URL", &base)], ProviderSettingsStore::new(None));
        assert_eq!(registry.models(ProviderId::Ollama, false).await.unwrap()[0].model, "qwen:test");
        registry.models(ProviderId::Ollama, false).await.unwrap();
        let calls = server.requests();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].path, "/proxy/api/tags");
        assert!(calls[0].header("authorization").is_none());
        assert_eq!(registry.config_for(&ModelSelection { provider: ProviderId::Ollama, model: "qwen:test".into() }).unwrap().api_key, None);
        registry.models(ProviderId::Ollama, true).await.unwrap();
        assert_eq!(server.requests().len(), 2);
    }

    #[tokio::test]
    async fn normalizes_cloud_catalog_and_validates_the_key_at_the_api() {
        let server = MockServer::start(|request| {
            Reply::json(if request.path.ends_with("/models") {
                json!({ "data": [
                    { "id": "vendor/model", "name": "Example", "context_length": 32000, "supported_parameters": ["tools"], "architecture": { "output_modalities": ["text"] } },
                    { "id": "image-only", "architecture": { "output_modalities": ["image"] } },
                ] })
            } else {
                json!({ "data": { "label": "test" } })
            })
        })
        .await;
        let registry = registry(&server, &[("OPENROUTER_API_KEY", "test-key")], ProviderSettingsStore::new(None));
        let models = registry.models(ProviderId::Openrouter, false).await.unwrap();
        assert_eq!(
            models,
            vec![ModelInfo {
                provider: ProviderId::Openrouter,
                model: "vendor/model".into(),
                name: "Example".into(),
                context_length: Some(32000),
                max_output_tokens: None,
                tools: Some(true)
            }]
        );
        assert!(server.requests()[0].header("authorization").is_none(), "the catalog is public");
        registry.validate(&ModelSelection { provider: ProviderId::Openrouter, model: "vendor/model".into() }).await.unwrap();
        let calls = server.requests();
        assert_eq!(calls[1].path, "/cloud/key");
        assert_eq!(calls[1].header("authorization"), Some("Bearer test-key"));
    }

    #[tokio::test]
    async fn keys_persist_only_when_requested_separately_from_preferences() {
        let server = MockServer::start(|_| Reply::json(json!({ "data": {} }))).await;
        let dir = tempfile::tempdir().unwrap();
        let registry = registry(&server, &[], ProviderSettingsStore::new(Some(dir.path().into())));
        registry.configure_key("ephemeral-test-key", false).await.unwrap();
        assert_eq!(registry.api_key().unwrap().as_deref(), Some("ephemeral-test-key"));
        assert!(!dir.path().join("credentials.json").exists());
        registry.configure_key("saved-test-key", true).await.unwrap();
        registry.remember_selection(&ModelSelection { provider: ProviderId::Openrouter, model: "vendor/model".into() }).unwrap();
        assert!(!std::fs::read_to_string(dir.path().join("settings.json")).unwrap().contains("saved-test-key"));
        let reopened = ProviderRegistry::new(env(&[]), ProviderSettingsStore::new(Some(dir.path().into())));
        assert_eq!(reopened.api_key().unwrap().as_deref(), Some("saved-test-key"));
        assert_eq!(reopened.initial_config().unwrap().model, "vendor/model");
        let overridden = ProviderRegistry::new(
            env(&[("OPENROUTER_API_KEY", "env-key"), ("NIGHTOWL_PROVIDER", "ollama"), ("NIGHTOWL_MODEL", "local-model")]),
            ProviderSettingsStore::new(Some(dir.path().into())),
        );
        assert_eq!(overridden.api_key().unwrap().as_deref(), Some("env-key"));
        let initial = overridden.initial_config().unwrap();
        assert_eq!((initial.provider, initial.model.as_str(), initial.api_key), (ProviderId::Ollama, "local-model", None));
    }

    #[tokio::test]
    async fn failed_key_verification_never_changes_stored_credentials() {
        let server = MockServer::start(|_| Reply::status(401, "new-key")).await;
        let dir = tempfile::tempdir().unwrap();
        let settings = ProviderSettingsStore::new(Some(dir.path().into()));
        settings.save_key("old-key").unwrap();
        let rejected = registry(&server, &[], settings);
        let err = rejected.configure_key("new-key", true).await.unwrap_err();
        assert!(err.to_string().contains("rejected access"));
        assert_eq!(rejected.settings.read_key().unwrap().as_deref(), Some("old-key"));
    }

    #[tokio::test]
    async fn ollama_url_setup_checks_the_server_and_model_without_inference() {
        let server = MockServer::start(|request| {
            Reply::json(if request.path.ends_with("/tags") { json!({ "models": [] }) } else { json!({ "capabilities": ["completion"] }) })
        })
        .await;
        let registry = registry(&server, &[], ProviderSettingsStore::new(None));
        registry.configure_ollama(&server.origin).await.unwrap();
        assert_eq!(registry.ollama_base_url().unwrap(), format!("{}/v1", server.origin));
        registry.validate(&ModelSelection { provider: ProviderId::Ollama, model: "installed".into() }).await.unwrap();
        let calls = server.requests();
        assert_eq!(calls.iter().map(|c| c.path.as_str()).collect::<Vec<_>>(), ["/api/tags", "/api/show"]);
        assert_eq!(serde_json::from_slice::<Value>(&calls[1].body).unwrap(), json!({ "model": "installed" }));
    }

    #[tokio::test]
    async fn reports_provider_limits_malformed_responses_and_timeouts_without_keys() {
        for (status, text) in [(402, "credits"), (429, "rate limited"), (500, "HTTP 500")] {
            let server = MockServer::start(move |_| Reply::status(status, "secret-key")).await;
            let registry = registry(&server, &[("OPENROUTER_API_KEY", "secret-key")], ProviderSettingsStore::new(None));
            let err = registry.validate(&ModelSelection { provider: ProviderId::Openrouter, model: "x".into() }).await.unwrap_err().to_string();
            assert!(err.contains(text), "{err}");
            assert!(!err.contains("secret-key"));
        }
        let server = MockServer::start(|_| Reply::json(json!({ "error": "bad" }))).await;
        let malformed = registry(&server, &[("OLLAMA_BASE_URL", &server.origin.clone())], ProviderSettingsStore::new(None));
        assert!(malformed.models(ProviderId::Ollama, false).await.unwrap_err().to_string().contains("model list"));
        let slow = MockServer::start(|_| Reply::json(json!({})).delayed(Duration::from_secs(2))).await;
        let timeout = ProviderRegistry::new(env(&[("OLLAMA_BASE_URL", &slow.origin)]), ProviderSettingsStore::new(None))
            .with_test_endpoints("http://127.0.0.1:9", Duration::from_millis(50));
        assert!(timeout.models(ProviderId::Ollama, false).await.unwrap_err().to_string().contains("did not respond in time"));
    }

    #[tokio::test]
    async fn catalog_limits_survive_restart_without_cloud_discovery() {
        let server = MockServer::start(|_| {
            Reply::json(json!({ "data": [{ "id": "known", "context_length": 64000, "top_provider": { "max_completion_tokens": 2000 } }] }))
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let registry = registry(&server, &[], ProviderSettingsStore::new(Some(dir.path().into())));
        registry.models(ProviderId::Openrouter, false).await.unwrap();
        let selection = ModelSelection { provider: ProviderId::Openrouter, model: "known".into() };
        let config = registry.config_for(&selection).unwrap();
        assert_eq!((config.context_window, config.max_output_tokens), (Some(64000), Some(2000)));
        registry.remember_selection(&selection).unwrap();
        let restored = ProviderRegistry::new(env(&[]), ProviderSettingsStore::new(Some(dir.path().into())));
        let config = restored.config_for(&selection).unwrap();
        assert_eq!((config.context_window, config.max_output_tokens), (Some(64000), Some(2000)));
        assert_eq!(restored.config_for(&ModelSelection { provider: ProviderId::Ollama, model: "known".into() }).unwrap().context_window, None);
    }
}
