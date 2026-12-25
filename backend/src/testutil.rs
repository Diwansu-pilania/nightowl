//! Test helpers: a tiny HTTP/1.1 server that records requests, and a scripted chat model.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::chat::{ChatModel, ChatRequest, EventStream, ProviderError, StreamEvent};

#[derive(Debug, Clone)]
pub struct Recorded {
    #[allow(dead_code)]
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Recorded {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

pub struct Reply {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
    delay: Duration,
}

impl Reply {
    pub fn json(value: serde_json::Value) -> Reply {
        Reply { status: 200, content_type: "application/json", body: value.to_string().into_bytes(), delay: Duration::ZERO }
    }
    pub fn status(status: u16, body: &str) -> Reply {
        Reply { status, content_type: "text/plain", body: body.as_bytes().to_vec(), delay: Duration::ZERO }
    }
    pub fn sse(body: String) -> Reply {
        Reply { status: 200, content_type: "text/event-stream", body: body.into_bytes(), delay: Duration::ZERO }
    }
    pub fn delayed(mut self, delay: Duration) -> Reply {
        self.delay = delay;
        self
    }
}

pub struct MockServer {
    pub origin: String,
    recorded: Arc<Mutex<Vec<Recorded>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

impl MockServer {
    pub async fn start(handler: impl Fn(&Recorded) -> Reply + Send + Sync + 'static) -> MockServer {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let handler = Arc::new(handler);
        let log = recorded.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { return };
                let handler = handler.clone();
                let log = log.clone();
                tokio::spawn(async move {
                    let mut buffer = Vec::new();
                    let mut chunk = [0u8; 8192];
                    let header_end = loop {
                        if let Some(end) = find(&buffer, b"\r\n\r\n") {
                            break end;
                        }
                        match socket.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
                        }
                    };
                    let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
                    let mut lines = head.split("\r\n");
                    let mut first = lines.next().unwrap_or_default().split(' ');
                    let method = first.next().unwrap_or_default().to_string();
                    let path = first.next().unwrap_or_default().to_string();
                    let headers: Vec<(String, String)> =
                        lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_string(), v.trim().to_string())).collect();
                    let length = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("content-length")).and_then(|(_, v)| v.parse().ok()).unwrap_or(0usize);
                    let mut body = buffer[header_end + 4..].to_vec();
                    while body.len() < length {
                        match socket.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => body.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let request = Recorded { method, path, headers, body };
                    let reply = handler(&request);
                    log.lock().unwrap().push(request);
                    tokio::time::sleep(reply.delay).await;
                    let head = format!(
                        "HTTP/1.1 {} X\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        reply.status,
                        reply.content_type,
                        reply.body.len()
                    );
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(&reply.body).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        MockServer { origin, recorded, task }
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.recorded.lock().unwrap().clone()
    }
}

/// An OpenAI-compatible streamed completion body.
pub fn sse_reply(text: &str) -> String {
    let base = serde_json::json!({ "id": "reply", "object": "chat.completion.chunk", "created": 0, "model": "test" });
    let mut first = base.clone();
    first["choices"] = serde_json::json!([{ "index": 0, "delta": { "role": "assistant", "content": text }, "finish_reason": null }]);
    let mut last = base;
    last["choices"] = serde_json::json!([{ "index": 0, "delta": {}, "finish_reason": "stop" }]);
    format!("data: {first}\n\ndata: {last}\n\ndata: [DONE]\n\n")
}

/// A scripted model: streams the given chunks (optionally slowly) and records every request.
pub struct MockModel {
    chunks: Vec<String>,
    delay: Duration,
    pub calls: Mutex<Vec<ChatRequest>>,
}

impl MockModel {
    pub fn new(chunks: &[&str]) -> Arc<MockModel> {
        Self::slow(chunks, Duration::ZERO)
    }
    pub fn slow(chunks: &[&str], delay: Duration) -> Arc<MockModel> {
        Arc::new(MockModel { chunks: chunks.iter().map(|c| c.to_string()).collect(), delay, calls: Mutex::new(Vec::new()) })
    }
    pub fn calls(&self) -> Vec<ChatRequest> {
        self.calls.lock().unwrap().clone()
    }
    pub fn prompt(&self, index: usize) -> String {
        serde_json::to_string(&self.calls()[index].messages).unwrap()
    }
}

impl ChatModel for MockModel {
    fn stream(&self, request: ChatRequest) -> EventStream {
        self.calls.lock().unwrap().push(request);
        let delay = self.delay;
        let events: Vec<Result<StreamEvent, ProviderError>> =
            self.chunks.iter().cloned().map(|c| Ok(StreamEvent::Text(c))).chain([Ok(StreamEvent::Finish { truncated: false })]).collect();
        Box::pin(futures_util::stream::iter(events).then(move |event| async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            event
        }))
    }
}

/// Polls until `predicate` holds, failing after three seconds.
pub async fn until(mut predicate: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !predicate() {
        assert!(tokio::time::Instant::now() < deadline, "Timed out waiting for the session");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}
