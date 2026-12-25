//! User-level preferences and optional credentials, never stored inside a conversation.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{ModelSelection, ProviderId};
use crate::store::{create_private_dir, write_private_new};
use crate::types::new_id;
use crate::urls::{check_api_key, check_model_id, ollama_urls};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelLimits {
    pub context_window: i64,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub max_output_tokens: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSettings {
    #[serde(serialize_with = "version_one")]
    pub version: (),
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_selection: Option<ModelSelection>,
    #[serde(rename = "ollamaBaseURL", skip_serializing_if = "Option::is_none")]
    pub ollama_base_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_limits: Option<BTreeMap<String, ModelLimits>>,
}

fn version_one<S: serde::Serializer>(_: &(), s: S) -> std::result::Result<S::Ok, S::Error> {
    s.serialize_u32(1)
}

#[derive(Default)]
pub struct SettingsPatch {
    pub default_selection: Option<ModelSelection>,
    pub ollama_base_url: Option<String>,
    pub model_limits: Option<BTreeMap<String, ModelLimits>>,
}

/// Settings live in `settings.json` and the optional key in `credentials.json`,
/// both in the data directory. Without a directory, everything stays in memory.
pub struct ProviderSettingsStore {
    directory: Option<PathBuf>,
    memory: Mutex<(ProviderSettings, Option<String>)>,
}

fn safe_integer(value: &Value) -> Option<i64> {
    value.as_i64().filter(|v| v.unsigned_abs() <= 9_007_199_254_740_991)
}

impl ProviderSettingsStore {
    pub fn new(directory: Option<PathBuf>) -> Self {
        ProviderSettingsStore { directory, memory: Mutex::new((ProviderSettings::default(), None)) }
    }

    fn read(&self, name: &str) -> Result<Option<Value>> {
        let Some(directory) = &self.directory else { return Ok(None) };
        let path = directory.join(name);
        if !path.exists() {
            return Ok(None);
        }
        let parsed = std::fs::read_to_string(&path).ok().and_then(|raw| serde_json::from_str(&raw).ok());
        match parsed {
            Some(value) => Ok(Some(value)),
            None => bail!("Could not read {name} in the NightOwl data directory. Fix the file before changing provider settings."),
        }
    }

    fn write(&self, name: &str, value: &impl Serialize) -> Result<()> {
        let Some(directory) = &self.directory else { return Ok(()) };
        create_private_dir(directory)?;
        let temporary = directory.join(format!(".{name}.{}.tmp", new_id()));
        let result = (|| {
            write_private_new(&temporary, format!("{}\n", serde_json::to_string_pretty(value)?).as_bytes())?;
            std::fs::rename(&temporary, directory.join(name))?;
            Ok(())
        })();
        if temporary.exists() {
            let _ = std::fs::remove_file(&temporary);
        }
        result
    }

    pub fn load(&self) -> Result<ProviderSettings> {
        let value = match self.read("settings.json")? {
            Some(value) => value,
            None => return Ok(self.memory.lock().expect("settings lock").0.clone()),
        };
        if value.get("version").and_then(Value::as_f64) != Some(1.0) {
            bail!("Unsupported NightOwl settings format.");
        }
        let mut result = ProviderSettings::default();
        if let Some(selection) = value.get("defaultSelection").filter(|v| !v.is_null()) {
            let provider = selection.get("provider").and_then(Value::as_str).and_then(ProviderId::parse);
            let model = selection.get("model").and_then(Value::as_str);
            let (Some(provider), Some(model)) = (provider, model) else {
                bail!("Invalid default provider/model in NightOwl settings.");
            };
            result.default_selection = Some(ModelSelection { provider, model: check_model_id(model)? });
        }
        if let Some(url) = value.get("ollamaBaseURL").filter(|v| !v.is_null()) {
            let Some(url) = url.as_str() else { bail!("Invalid Ollama URL in NightOwl settings.") };
            result.ollama_base_url = Some(ollama_urls(url)?.base_url);
        }
        if let Some(limits) = value.get("modelLimits").filter(|v| !v.is_null()) {
            let Some(entries) = limits.as_object() else { bail!("Invalid saved model limits.") };
            let mut parsed = BTreeMap::new();
            for (key, limits) in entries {
                let window = limits.get("contextWindow").and_then(safe_integer).filter(|w| (1024..=2_000_000).contains(w));
                let output = match limits.get("maxOutputTokens") {
                    None | Some(Value::Null) => Some(None),
                    Some(v) => safe_integer(v).filter(|v| *v >= 1).map(Some),
                };
                let (Some(context_window), Some(max_output_tokens)) = (window, output) else { bail!("Invalid saved model limits.") };
                parsed.insert(key.clone(), ModelLimits { context_window, max_output_tokens });
            }
            result.model_limits = Some(parsed);
        }
        Ok(result)
    }

    pub fn update(&self, patch: SettingsPatch) -> Result<()> {
        let mut next = self.load()?;
        if patch.default_selection.is_some() {
            next.default_selection = patch.default_selection;
        }
        if patch.ollama_base_url.is_some() {
            next.ollama_base_url = patch.ollama_base_url;
        }
        if patch.model_limits.is_some() {
            next.model_limits = patch.model_limits;
        }
        self.write("settings.json", &next)?;
        self.memory.lock().expect("settings lock").0 = next;
        Ok(())
    }

    pub fn read_key(&self) -> Result<Option<String>> {
        let Some(value) = self.read("credentials.json")? else {
            return Ok(self.memory.lock().expect("settings lock").1.clone());
        };
        let key = value.get("openrouter").and_then(Value::as_str);
        if value.get("version").and_then(Value::as_f64) != Some(1.0) || key.is_none() {
            bail!("Invalid NightOwl credentials file.");
        }
        check_api_key(key.ok_or_else(|| anyhow!("Invalid NightOwl credentials file."))?).map(Some)
    }

    pub fn save_key(&self, value: &str) -> Result<()> {
        let key = check_api_key(value)?;
        self.write("credentials.json", &serde_json::json!({ "version": 1, "openrouter": key }))?;
        self.memory.lock().expect("settings lock").1 = Some(key);
        Ok(())
    }
}
