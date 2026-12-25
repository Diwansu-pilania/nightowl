//! Streaming chat over the OpenAI-compatible Chat Completions API, which both
//! OpenRouter and Ollama implement. Only the base URL and API key differ.

use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Result, bail};
use futures_util::StreamExt;
use futures_util::stream::BoxStream;
use regex::Regex;
use serde::Serialize;
use serde_json::{Value, json};

use crate::config::{AppConfig, ProviderId};
use crate::types::ChatMessage;
use crate::urls::{OPENROUTER_BASE_URL, ollama_urls};

pub const SYSTEM_PROMPT: &str = "You are NightOwl, a helpful AI coding assistant running in the user's terminal. Be concise and direct. Markdown headings, lists, and fenced code blocks are supported.";

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WireMessage {
    pub role: &'static str,
    pub content: String,
}

/// Converts history into what is sent to the model. Failed/empty answers are
/// excluded. Partial answers are explicitly marked so a later request doesn't
/// present interrupted work as a completed reply.
pub fn to_model_messages(messages: &[ChatMessage]) -> Vec<WireMessage> {
    messages
        .iter()
        .filter(|m| m.error.is_none() && !m.content.trim().is_empty())
        .map(|m| WireMessage {
            role: m.role.as_str(),
            content: if m.interrupted { format!("{}\n[This response was interrupted before it finished.]", m.content) } else { m.content.clone() },
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChatRequest {
    pub system: String,
    pub messages: Vec<WireMessage>,
    pub max_output_tokens: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    Text(String),
    Finish { truncated: bool },
}

/// A provider failure, with the HTTP status when there was one.
#[derive(Debug, Clone)]
pub struct ProviderError {
    pub status: Option<u16>,
    pub message: String,
    pub connect: bool,
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ProviderError {}

pub type EventStream = BoxStream<'static, std::result::Result<StreamEvent, ProviderError>>;

/// The one seam the controller needs: start a streamed reply.
pub trait ChatModel: Send + Sync {
    fn stream(&self, request: ChatRequest) -> EventStream;
}

/// OpenAI-compatible HTTP model (OpenRouter or Ollama).
pub struct HttpModel {
    client: reqwest::Client,
    url: String,
    model: String,
    api_key: Option<String>,
    provider: ProviderId,
}

pub fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        // Silence, not total time: loading a large local model can take minutes.
        .read_timeout(Duration::from_secs(300))
        .user_agent(concat!("NightOwl/", env!("CARGO_PKG_VERSION")))
        .build()
        .expect("HTTP client")
}

pub fn create_model(config: &AppConfig) -> Result<std::sync::Arc<dyn ChatModel>> {
    create_model_at(config, &crate::urls::openrouter_api_base())
}

/// `openrouter_base` exists so tests can stand in for the official API.
pub fn create_model_at(config: &AppConfig, openrouter_base: &str) -> Result<std::sync::Arc<dyn ChatModel>> {
    let base = match config.provider {
        ProviderId::Openrouter => {
            if config.base_url != OPENROUTER_BASE_URL {
                bail!("OpenRouter credentials can only be used with the official OpenRouter API.");
            }
            openrouter_base.to_string()
        }
        ProviderId::Ollama => ollama_urls(&config.base_url)?.base_url,
    };
    Ok(std::sync::Arc::new(HttpModel {
        client: http_client(),
        url: format!("{base}/chat/completions"),
        model: config.model.clone(),
        api_key: if config.provider == ProviderId::Openrouter { config.api_key.clone() } else { None },
        provider: config.provider,
    }))
}

/// The `error` of a chunk or body, ignoring an explicit null.
fn error_of(value: &Value) -> Option<ProviderError> {
    let error = value.get("error").filter(|e| !e.is_null())?;
    let message = error.get("message").and_then(Value::as_str).or(error.as_str()).map(str::to_string).unwrap_or_else(|| error.to_string());
    let status = error.get("code").and_then(Value::as_u64).and_then(|c| u16::try_from(c).ok());
    Some(ProviderError { status, connect: false, message })
}

/// The message in a JSON error body. Anything else (such as a proxy's HTML page) isn't worth showing.
fn error_message(body: &str) -> Option<String> {
    error_of(&serde_json::from_str(body).ok()?).map(|e| e.message)
}

/// Text in a delta: a string, a list of text parts, or a refusal.
fn delta_text(delta: &Value) -> String {
    let mut text = match delta.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts.iter().filter_map(|p| p.get("text").and_then(Value::as_str)).collect(),
        _ => String::new(),
    };
    text.push_str(delta.get("refusal").and_then(Value::as_str).unwrap_or_default());
    text
}

impl ChatModel for HttpModel {
    fn stream(&self, request: ChatRequest) -> EventStream {
        let mut messages = vec![json!({ "role": "system", "content": request.system })];
        messages.extend(request.messages.iter().map(|m| json!(m)));
        let mut body = json!({
            "model": self.model,
            "messages": messages,
            "stream": true,
            // Ask the server to report token usage at the end of the stream.
            "stream_options": { "include_usage": true },
        });
        if let Some(max) = request.max_output_tokens {
            body["max_tokens"] = json!(max);
        }
        let mut builder = self.client.post(&self.url).json(&body);
        if let Some(key) = &self.api_key {
            builder = builder.bearer_auth(key);
        }
        if self.provider == ProviderId::Openrouter {
            // Optional OpenRouter header that names the app on their dashboard.
            builder = builder.header("X-Title", "NightOwl");
        }
        let stream = async_stream(builder);
        Box::pin(stream)
    }
}

fn transport(error: reqwest::Error) -> ProviderError {
    let message = if error.is_timeout() && !error.is_connect() {
        "The provider stopped responding. Try again, or use /models to choose another model.".into()
    } else if error.is_body() || error.is_decode() {
        "The connection closed before the reply finished.".into()
    } else {
        error.to_string()
    };
    ProviderError { status: error.status().map(|s| s.as_u16()), connect: error.is_connect(), message }
}

fn async_stream(builder: reqwest::RequestBuilder) -> impl futures_util::Stream<Item = std::result::Result<StreamEvent, ProviderError>> + Send {
    futures_util::stream::once(async move {
        let response = builder.send().await.map_err(transport)?;
        let status = response.status();
        if status.is_redirection() {
            return Err(ProviderError { status: None, connect: false, message: "The provider redirected the request; redirects are refused.".into() });
        }
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(ProviderError {
                status: Some(status.as_u16()),
                connect: false,
                message: error_message(&text).unwrap_or_else(|| status.canonical_reason().unwrap_or("unknown error").into()),
            });
        }
        Ok(response.bytes_stream())
    })
    .flat_map(|result| -> BoxStream<'static, std::result::Result<StreamEvent, ProviderError>> {
        match result {
            Err(error) => Box::pin(futures_util::stream::iter([Err(error)])),
            Ok(bytes) => Box::pin(sse_events(bytes)),
        }
    })
}

fn broken(message: &str) -> ProviderError {
    ProviderError { status: None, connect: false, message: message.into() }
}

#[derive(Default)]
struct SseParser {
    buffer: Vec<u8>,
    truncated: bool,
    /// A finish_reason arrived: without one, the reply was cut off.
    finished: bool,
    saw_data: bool,
    /// Start of a body that isn't an event stream, to explain what came back instead.
    other: String,
}

impl SseParser {
    /// Handles one line; Some ends or advances the stream.
    fn line(&mut self, line: &[u8]) -> Option<std::result::Result<StreamEvent, ProviderError>> {
        let line = String::from_utf8_lossy(line);
        let line = line.trim();
        let Some(data) = line.strip_prefix("data:").map(str::trim) else {
            if !self.saw_data && self.other.len() < 16_384 {
                self.other.push_str(line);
            }
            return None;
        };
        if data.is_empty() {
            return None;
        }
        self.saw_data = true;
        if data == "[DONE]" {
            return Some(self.end());
        }
        let Ok(chunk) = serde_json::from_str::<Value>(data) else {
            return Some(Err(broken("The provider sent a damaged reply. Try again.")));
        };
        if let Some(error) = error_of(&chunk) {
            return Some(Err(error));
        }
        let choice = chunk.get("choices").and_then(|c| c.get(0))?;
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            self.finished = true;
            self.truncated |= reason == "length";
        }
        let text = choice.get("delta").map(delta_text).unwrap_or_default();
        (!text.is_empty()).then_some(Ok(StreamEvent::Text(text)))
    }

    fn end(&self) -> std::result::Result<StreamEvent, ProviderError> {
        if self.finished {
            return Ok(StreamEvent::Finish { truncated: self.truncated });
        }
        if !self.saw_data {
            let error = serde_json::from_str(&self.other).ok().as_ref().and_then(error_of);
            return Err(error.unwrap_or_else(|| broken("The provider sent something other than a reply. Check the connection and server URL in /models.")));
        }
        Err(broken("The connection closed before the reply finished."))
    }
}

/// Parses `data:` lines of a server-sent event stream into text deltas.
fn sse_events(
    bytes: impl futures_util::Stream<Item = reqwest::Result<bytes::Bytes>> + Send + 'static,
) -> impl futures_util::Stream<Item = std::result::Result<StreamEvent, ProviderError>> + Send {
    // The state becomes None once the stream has ended or failed.
    futures_util::stream::unfold(Some((Box::pin(bytes), SseParser::default())), |state| async move {
        let (mut bytes, mut parser) = state?;
        loop {
            if let Some(position) = parser.buffer.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = parser.buffer.drain(..=position).collect();
                match parser.line(&line) {
                    None => continue,
                    Some(Ok(event @ StreamEvent::Text(_))) => return Some((Ok(event), Some((bytes, parser)))),
                    Some(last) => return Some((last, None)),
                }
            }
            match bytes.next().await {
                Some(Ok(chunk)) => parser.buffer.extend_from_slice(&chunk),
                // Everything arrived; only the connection's ending was unclean.
                Some(Err(_)) if parser.finished => return Some((parser.end(), None)),
                Some(Err(error)) => return Some((Err(transport(error)), None)),
                // The last line may lack a newline: add it and go round once more.
                None if !parser.buffer.is_empty() => parser.buffer.push(b'\n'),
                None => return Some((parser.end(), None)),
            }
        }
    })
}

static CONTEXT_REJECTION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)context|token.{0,30}(limit|maximum|exceed)|maximum.{0,30}token").expect("valid"));
static UNREACHABLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)ECONNREFUSED|Unable to connect|fetch failed|connection refused|error sending request").expect("valid"));

/// Turns any failure into a short message a user can act on, never echoing the key.
pub fn describe_error(error: &ProviderError, config: &AppConfig) -> String {
    let mut description = describe_provider_error(error, config);
    if let Some(key) = config.api_key.as_deref().filter(|k| !k.is_empty()) {
        description = description.replace(key, "[redacted]");
    }
    // Provider text reaches the terminal and the database: no control characters, bounded length.
    // Cut only after redaction, so a key can't be split and slip through.
    description.chars().map(|c| if c.is_control() { ' ' } else { c }).take(600).collect()
}

fn describe_provider_error(error: &ProviderError, config: &AppConfig) -> String {
    let message = &error.message;
    let provider = config.provider;
    match error.status {
        Some(400 | 413) if CONTEXT_REJECTION.is_match(message) => {
            return "The provider rejected the context size. Use /context to lower the input window or reply limit, /compact to reduce older turns, or /models to choose another model. Your conversation is saved.".into();
        }
        Some(401) => return format!("{provider} rejected the API key (401). Check OPENROUTER_API_KEY."),
        Some(404) => {
            return if provider == ProviderId::Ollama {
                format!("Model \"{}\" isn't installed in Ollama. Run: ollama pull {}", config.model, config.model)
            } else {
                format!("Model \"{}\" wasn't found on {provider} (404). Check NIGHTOWL_MODEL.", config.model)
            };
        }
        Some(402) => return "OpenRouter credits are unavailable. Use /models to switch providers, or add credits and try again.".into(),
        Some(429) => return format!("{provider} is rate limited. Wait and retry, or use /models to choose another provider."),
        Some(status) => return format!("{provider} returned {status}: {message}"),
        None => {}
    }
    if error.connect || UNREACHABLE.is_match(message) {
        // A refused connection to Ollama almost always means it isn't running.
        return if provider == ProviderId::Ollama {
            format!("Couldn't reach Ollama at {}. Is it running? Start it with: ollama serve", config.base_url)
        } else {
            "Could not reach OpenRouter. Check your connection.".into()
        };
    }
    message.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Role;

    fn message(role: Role, content: &str) -> ChatMessage {
        ChatMessage { id: "x".into(), role, content: content.into(), error: None, interrupted: false }
    }

    #[test]
    fn to_model_messages_drops_failed_and_empty_and_marks_partial() {
        let mut failed = message(Role::Assistant, "oops");
        failed.error = Some("boom".into());
        let mut partial = message(Role::Assistant, "half");
        partial.interrupted = true;
        let wire = to_model_messages(&[message(Role::User, "hi"), failed, message(Role::Assistant, "  "), partial]);
        assert_eq!(wire.len(), 2);
        assert_eq!(wire[0], WireMessage { role: "user", content: "hi".into() });
        assert!(wire[1].content.ends_with("[This response was interrupted before it finished.]"));
    }

    fn config(provider: ProviderId) -> AppConfig {
        AppConfig {
            provider,
            model: "m".into(),
            base_url: "http://localhost:11434/v1".into(),
            api_key: Some("sk-secret".into()),
            context_window: None,
            max_output_tokens: None,
        }
    }

    fn err(status: Option<u16>, message: &str) -> ProviderError {
        ProviderError { status, message: message.into(), connect: false }
    }

    #[test]
    fn describes_errors_without_leaking_the_key() {
        let cloud = config(ProviderId::Openrouter);
        assert!(describe_error(&err(Some(401), ""), &cloud).contains("rejected the API key"));
        assert!(describe_error(&err(Some(400), "maximum context length exceeded"), &cloud).contains("/compact"));
        assert!(describe_error(&err(Some(402), ""), &cloud).contains("credits"));
        assert!(describe_error(&err(Some(429), ""), &cloud).contains("rate limited"));
        assert_eq!(describe_error(&err(Some(500), "bad sk-secret"), &cloud), "openrouter returned 500: bad [redacted]");
        assert!(describe_error(&err(Some(404), ""), &config(ProviderId::Ollama)).contains("ollama pull m"));
        let refused = ProviderError { status: None, message: "x".into(), connect: true };
        assert!(describe_error(&refused, &config(ProviderId::Ollama)).contains("ollama serve"));
    }

    async fn collect(body: String) -> (Vec<std::result::Result<StreamEvent, ProviderError>>, crate::testutil::Recorded) {
        use crate::testutil::{MockServer, Reply};
        let server = MockServer::start(move |_| Reply::sse(body.clone())).await;
        let config = AppConfig { base_url: format!("{}/v1", server.origin), api_key: None, ..config(ProviderId::Ollama) };
        let model = create_model(&config).unwrap();
        let request =
            ChatRequest { system: SYSTEM_PROMPT.into(), messages: vec![WireMessage { role: "user", content: "hi".into() }], max_output_tokens: Some(321) };
        let events = model.stream(request).collect::<Vec<_>>().await;
        (events, server.requests().remove(0))
    }

    fn chunk(delta: Value, finish: Value) -> String {
        format!("data: {}\n\n", json!({ "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }] }))
    }

    #[tokio::test]
    async fn streams_chunks_in_order_and_sends_the_reply_limit() {
        let body = [chunk(json!({ "content": "Hello " }), Value::Null), chunk(json!({ "content": "there" }), Value::Null), chunk(json!({}), json!("stop"))]
            .concat()
            + "data: [DONE]\n\n";
        let (events, request) = collect(body).await;
        let texts: Vec<_> = events.iter().filter_map(|e| if let Ok(StreamEvent::Text(t)) = e { Some(t.as_str()) } else { None }).collect();
        assert_eq!(texts, ["Hello ", "there"]);
        assert!(matches!(events.last(), Some(Ok(StreamEvent::Finish { truncated: false }))));
        let sent: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(sent["max_tokens"], 321);
        assert_eq!(sent["messages"][0]["role"], "system");
        assert_eq!(sent["messages"][1]["content"], "hi");
        assert_eq!(request.path, "/v1/chat/completions");
    }

    #[tokio::test]
    async fn reports_length_truncation() {
        let (events, _) = collect(chunk(json!({ "content": "cut" }), json!("length")) + "data: [DONE]\n\n").await;
        assert!(matches!(events.last(), Some(Ok(StreamEvent::Finish { truncated: true }))));
    }

    #[tokio::test]
    async fn surfaces_errors_reported_inside_the_stream() {
        let body = chunk(json!({ "content": "partial" }), Value::Null) + &format!("data: {}\n\n", json!({ "error": { "message": "overloaded", "code": 529 } }));
        let (events, _) = collect(body).await;
        let error = events.iter().find_map(|e| e.as_ref().err()).unwrap();
        assert_eq!((error.status, error.message.as_str()), (Some(529), "overloaded"));
    }

    /// The text received and how the stream ended.
    async fn outcome(body: String) -> (String, std::result::Result<bool, String>) {
        let (events, _) = collect(body).await;
        let mut text = String::new();
        for event in events {
            match event {
                Ok(StreamEvent::Text(t)) => text += &t,
                Ok(StreamEvent::Finish { truncated }) => return (text, Ok(truncated)),
                Err(error) => return (text, Err(error.message)),
            }
        }
        panic!("stream ended without an outcome");
    }

    #[tokio::test]
    async fn cut_off_replies_are_failures_not_completed() {
        let partial = chunk(json!({ "content": "half" }), Value::Null);
        for body in [partial.clone(), partial.clone() + "data: [DONE]\n\n"] {
            let (text, end) = outcome(body).await;
            assert_eq!(text, "half");
            assert!(end.unwrap_err().contains("before the reply finished"));
        }
        let (_, end) = outcome(partial + "data: {\"choices\": [{\n\n" + &chunk(json!({}), json!("stop"))).await;
        assert!(end.unwrap_err().contains("damaged"));
    }

    #[tokio::test]
    async fn bodies_that_are_not_event_streams_are_explained() {
        assert!(outcome("<html>\nSign in to Wi-Fi</html>".into()).await.1.unwrap_err().contains("other than a reply"));
        assert_eq!(outcome("{\n \"error\": {\"message\": \"no model loaded\"}\n}".into()).await.1.unwrap_err(), "no model loaded");
    }

    #[tokio::test]
    async fn accepts_missing_done_null_errors_text_parts_and_refusals() {
        let null_error = format!("data: {}\r\n\r\n", json!({ "error": null, "choices": [{ "delta": { "content": "a" }, "finish_reason": null }] }));
        let parts = chunk(json!({ "content": [{ "type": "text", "text": "b" }] }), Value::Null);
        let last = format!("data: {}", json!({ "choices": [{ "delta": { "refusal": "c" }, "finish_reason": "stop" }] }));
        assert_eq!(outcome(format!(": ping\n\n{null_error}{parts}{last}")).await, ("abc".into(), Ok(false)));
    }

    #[test]
    fn provider_error_text_is_safe_to_show() {
        assert_eq!(error_message("<html>\u{1b}[31mBad gateway</html>"), None);
        let mut cloud = config(ProviderId::Openrouter);
        cloud.api_key = Some("k".repeat(40));
        let shown = describe_error(&err(Some(500), &format!("\u{1b}[31m{}{}", "x".repeat(560), "k".repeat(40))), &cloud);
        assert!(!shown.contains('\u{1b}') && !shown.contains("kk") && shown.chars().count() <= 600);
    }

    #[test]
    fn openrouter_credentials_stay_on_the_official_api() {
        let mut cloud = config(ProviderId::Openrouter);
        cloud.base_url = "https://evil.example/v1".into();
        assert!(create_model(&cloud).is_err());
    }
}
