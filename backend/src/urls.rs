use anyhow::{Result, bail};

pub const OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";

/// Where OpenRouter requests are sent. Debug builds accept a local stand-in so the
/// UI tests never reach the real API; release builds always use the official one.
pub fn openrouter_api_base() -> String {
    #[cfg(debug_assertions)]
    if let Some(url) = std::env::var("NIGHTOWL_TEST_OPENROUTER_BASE_URL").ok().filter(|u| u.starts_with("http://127.0.0.1:")) {
        return url;
    }
    OPENROUTER_BASE_URL.into()
}

#[derive(Debug)]
pub struct OllamaUrls {
    pub base_url: String,
    pub api_url: String,
}

/// Normalizes an Ollama server URL into its OpenAI-compatible (`/v1`) and native (`/api`) roots.
pub fn ollama_urls(value: &str) -> Result<OllamaUrls> {
    let Ok(url) = url::Url::parse(value) else {
        bail!("Ollama needs a complete http:// or https:// server URL.");
    };
    if !matches!(url.scheme(), "http" | "https") || !url.username().is_empty() || url.password().is_some() || url.query().is_some() || url.fragment().is_some()
    {
        bail!("Use an HTTP(S) Ollama URL without embedded credentials, query parameters, or fragments.");
    }
    let text = url.to_string();
    let trimmed = text.trim_end_matches('/');
    let root = trimmed.strip_suffix("/v1").unwrap_or(trimmed);
    Ok(OllamaUrls { base_url: format!("{root}/v1"), api_url: format!("{root}/api") })
}

fn has_space_or_control(value: &str) -> bool {
    value.chars().any(|c| c.is_whitespace() || c.is_control())
}

pub fn check_model_id(value: &str) -> Result<String> {
    let id = value.trim();
    if id.is_empty() || id.encode_utf16().count() > 256 || has_space_or_control(id) {
        bail!("Enter a model ID without spaces (up to 256 characters).");
    }
    Ok(id.to_string())
}

pub fn check_api_key(value: &str) -> Result<String> {
    let key = value.trim();
    if key.is_empty() || key.len() > 512 || key.bytes().any(|b| !(0x21..=0x7e).contains(&b)) {
        bail!("Enter a non-empty API key without spaces or control characters.");
    }
    Ok(key.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_ollama_roots() {
        let urls = ollama_urls("http://gpu-box:11434/proxy/v1/").unwrap();
        assert_eq!(urls.base_url, "http://gpu-box:11434/proxy/v1");
        assert_eq!(urls.api_url, "http://gpu-box:11434/proxy/api");
        assert_eq!(ollama_urls("http://localhost:12434").unwrap().base_url, "http://localhost:12434/v1");
        assert!(ollama_urls("http://secret@localhost:11434").unwrap_err().to_string().contains("without embedded credentials"));
        assert!(ollama_urls("ftp://x").is_err());
        assert!(ollama_urls("not a url").is_err());
    }

    #[test]
    fn validates_ids_and_keys() {
        assert_eq!(check_model_id("  vendor/model ").unwrap(), "vendor/model");
        assert!(check_model_id("has space").is_err());
        assert!(check_model_id("").is_err());
        assert!(check_api_key("sk key").is_err());
        assert_eq!(check_api_key(" sk-1 ").unwrap(), "sk-1");
    }
}
