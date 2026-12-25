//! JSON-RPC over stdio, one JSON object per line.
//!
//! Requests:      {"id": 1, "method": "send", "params": {...}}
//! Responses:     {"id": 1, "result": ...} or {"id": 1, "error": {"message": "..."}}
//! Notifications: {"event": "snapshot", "data": {...}} and {"event": "delta", "data": {"messageId", "text"}}
//!
//! Events caused by a request are written before its response, so the client's
//! mirror is current when the response arrives. Closing stdin disposes the
//! session (saving any partial reply) and exits.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use crate::chat::create_model;
use crate::config::{Env, ModelSelection, get_config_problem};
use crate::context::ContextOverride;
use crate::controller::{ControllerOptions, Event, SessionController, ensure_provider};
use crate::paths::{canonical_workspace, default_data_directory};
use crate::portable::{read_session_export, write_session_export};
use crate::registry::ProviderRegistry;
use crate::settings::ProviderSettingsStore;
use crate::store::SessionStore;

type Out = mpsc::UnboundedSender<String>;

pub struct Server {
    out: Out,
    env: Env,
    data_dir: PathBuf,
    registry: Arc<ProviderRegistry>,
    controller: Mutex<Option<SessionController>>,
    tasks: Mutex<HashMap<u64, tokio::task::AbortHandle>>,
}

#[derive(Deserialize)]
struct Request {
    id: u64,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct Params {
    cwd: Option<String>,
    session_id: Option<String>,
    start_new: bool,
    path: Option<String>,
    title: Option<String>,
    text: Option<String>,
    id: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    stop_active: bool,
    notes: Option<String>,
    limits: Option<ContextOverride>,
    refresh: bool,
    key: Option<String>,
    remember: bool,
    url: Option<String>,
    request: Option<u64>,
}

fn required<'a>(value: &'a Option<String>, name: &str) -> Result<&'a str> {
    value.as_deref().ok_or_else(|| anyhow!("Missing parameter: {name}"))
}

impl Params {
    fn selection(&self) -> Result<ModelSelection> {
        Ok(ModelSelection { provider: ensure_provider(required(&self.provider, "provider")?)?, model: required(&self.model, "model")?.to_string() })
    }
}

impl Server {
    fn new(out: Out, env: Env) -> Result<Server> {
        let data_dir = default_data_directory(&env)?;
        let registry = Arc::new(ProviderRegistry::new(env.clone(), ProviderSettingsStore::new(Some(data_dir.clone()))));
        Ok(Server { out, env, data_dir, registry, controller: Mutex::new(None), tasks: Mutex::new(HashMap::new()) })
    }

    fn send(&self, value: Value) {
        let _ = self.out.send(value.to_string());
    }

    fn respond(&self, id: u64, result: Result<Value>) {
        match result {
            Ok(result) => self.send(json!({ "id": id, "result": result })),
            Err(error) => self.send(json!({ "id": id, "error": { "message": error.to_string() } })),
        }
    }

    fn database(&self) -> String {
        self.data_dir.join("sessions.sqlite").to_string_lossy().into_owned()
    }

    fn workspace(params: &Params) -> Result<String> {
        canonical_workspace(Path::new(required(&params.cwd, "cwd")?))
    }

    fn controller(&self) -> Result<SessionController> {
        self.controller.lock().expect("lock").clone().ok_or_else(|| anyhow!("No conversation is open."))
    }

    fn dispose(&self) {
        if let Some(controller) = self.controller.lock().expect("lock").take() {
            controller.dispose();
        }
    }

    fn open(&self, params: &Params) -> Result<Value> {
        if self.controller.lock().expect("lock").is_some() {
            bail!("A conversation is already open.");
        }
        let workspace = Self::workspace(params)?;
        let store = SessionStore::open(&self.database())?;
        let config = self.registry.initial_config()?;
        let out = self.out.clone();
        let registry = self.registry.clone();
        let controller = SessionController::new(ControllerOptions {
            store,
            workspace,
            config_problem: get_config_problem(&config, &self.env),
            config,
            session_id: params.session_id.clone(),
            start_new: params.start_new,
            checkpoint_ms: 150,
            resolve_config: Some(Arc::new(move |selection: &ModelSelection| registry.config_for(selection))),
            model_factory: Arc::new(create_model),
            prefer_config: self.registry.has_environment_selection(),
            sink: Some(Arc::new(move |event| {
                let message = match event {
                    Event::Snapshot(snapshot) => json!({ "event": "snapshot", "data": snapshot.to_json() }),
                    Event::Delta { message_id, text } => json!({ "event": "delta", "data": { "messageId": message_id, "text": text } }),
                };
                let _ = out.send(message.to_string());
            })),
        })?;
        let snapshot = controller.snapshot().to_json();
        let config_problem = get_config_problem(&controller.config(), &self.env);
        *self.controller.lock().expect("lock") = Some(controller);
        Ok(json!({ "snapshot": snapshot, "providers": self.registry.state()?, "configProblem": config_problem }))
    }

    /// One-shot store operations for CLI flags, without opening a conversation.
    fn with_store<T>(&self, f: impl FnOnce(&SessionStore) -> Result<T>) -> Result<T> {
        let mut store = SessionStore::open(&self.database())?;
        let result = f(&store);
        store.close();
        result
    }

    fn handle(&self, method: &str, params: Params) -> Result<Value> {
        match method {
            "hello" => Ok(json!({ "version": env!("CARGO_PKG_VERSION"), "dataDirectory": self.data_dir })),
            "workspace.sessions" => {
                let workspace = Self::workspace(&params)?;
                self.with_store(|store| Ok(json!(store.list(&workspace)?)))
            }
            "workspace.import" => {
                let workspace = Self::workspace(&params)?;
                let data = read_session_export(Path::new(required(&params.path, "path")?))?;
                self.with_store(|store| Ok(json!(store.import_session(&data, &workspace, None)?)))
            }
            "workspace.export" | "workspace.rename" => {
                let workspace = Self::workspace(&params)?;
                self.with_store(|store| {
                    let id = match &params.session_id {
                        Some(id) => id.clone(),
                        None => match store.list(&workspace)?.into_iter().next() {
                            Some(session) => session.id,
                            None => bail!("No saved conversation in this workspace. Start a chat first."),
                        },
                    };
                    if method == "workspace.export" {
                        write_session_export(Path::new(required(&params.path, "path")?), &store.export_session(&id, &workspace)?)?;
                    } else {
                        store.acquire(&id, &workspace)?;
                        store.rename(&id, required(&params.title, "title")?)?;
                    }
                    Ok(json!({ "sessionId": id }))
                })
            }
            "open" => self.open(&params),
            "send" => Ok(json!(self.controller()?.send(required(&params.text, "text")?))),
            "stop" => {
                self.controller()?.stop();
                Ok(Value::Null)
            }
            "reset" => Ok(json!(self.controller()?.reset())),
            "sessions" => Ok(json!(self.controller()?.list_sessions()?)),
            "resume" => self.controller()?.resume(required(&params.id, "id")?).map(|_| Value::Null),
            "rename" => self.controller()?.rename(required(&params.title, "title")?).map(|_| Value::Null),
            "exportSession" => self.controller()?.export_session(Path::new(required(&params.path, "path")?)).map(|_| Value::Null),
            "importSession" => self.controller()?.import_session(Path::new(required(&params.path, "path")?)).map(|_| Value::Null),
            "switchModel" => {
                let config = self.registry.config_for(&params.selection()?)?;
                self.controller()?.switch_model(config, params.stop_active, params.session_id.as_deref()).map(|_| Value::Null)
            }
            "previewContext" => Ok(json!(self.controller()?.preview_context()?.report)),
            "setNotes" => self.controller()?.set_notes(required(&params.notes, "notes")?).map(|_| Value::Null),
            "setContextLimits" => self.controller()?.set_context_limits(params.limits).map(|_| Value::Null),
            "restoreFullContext" => self.controller()?.restore_full_context().map(|_| Value::Null),
            "compact" => Ok(json!(self.controller()?.compact()?)),
            "providers.state" => Ok(json!(self.registry.state()?)),
            "providers.rememberSelection" => self.registry.remember_selection(&params.selection()?).map(|_| Value::Null),
            "shutdown" => {
                self.dispose();
                Ok(Value::Null)
            }
            _ => bail!("Unknown method: {method}"),
        }
    }

    fn spawn_async(self: &Arc<Self>, id: u64, method: String, params: Params) {
        let server = self.clone();
        // Hold the map while spawning so the task cannot finish before it is registered.
        let mut tasks = self.tasks.lock().expect("lock");
        let task = tokio::spawn(async move {
            let registry = server.registry.clone();
            let result: Result<Value> = async {
                match method.as_str() {
                    "providers.models" => {
                        let provider = ensure_provider(required(&params.provider, "provider")?)?;
                        Ok(json!(registry.models(provider, params.refresh).await?))
                    }
                    "providers.validate" => Ok(json!(registry.validate(&params.selection()?).await?.public())),
                    "providers.configureKey" => {
                        registry.configure_key(required(&params.key, "key")?, params.remember).await?;
                        Ok(json!(registry.state()?))
                    }
                    "providers.configureOllama" => {
                        registry.configure_ollama(required(&params.url, "url")?).await?;
                        Ok(json!(registry.state()?))
                    }
                    _ => unreachable!(),
                }
            }
            .await;
            if server.tasks.lock().expect("lock").remove(&id).is_some() {
                server.respond(id, result);
            }
        });
        tasks.insert(id, task.abort_handle());
    }

    fn cancel(&self, target: u64) {
        if let Some(handle) = self.tasks.lock().expect("lock").remove(&target) {
            handle.abort();
            self.respond(target, Err(anyhow!("Provider request cancelled.")));
        }
    }

    fn dispatch(self: &Arc<Self>, line: &str) {
        let request: Request = match serde_json::from_str(line) {
            Ok(request) => request,
            Err(error) => {
                self.send(json!({ "event": "error", "data": { "message": format!("Invalid request: {error}") } }));
                return;
            }
        };
        let params: Params = match serde_json::from_value(if request.params.is_null() { json!({}) } else { request.params }) {
            Ok(params) => params,
            Err(error) => return self.respond(request.id, Err(anyhow!("Invalid parameters: {error}"))),
        };
        match request.method.as_str() {
            "providers.models" | "providers.validate" | "providers.configureKey" | "providers.configureOllama" => {
                self.spawn_async(request.id, request.method, params);
            }
            "cancel" => {
                if let Some(target) = params.request {
                    self.cancel(target);
                }
                self.respond(request.id, Ok(Value::Null));
            }
            method => {
                let result = self.handle(method, params);
                self.respond(request.id, result);
            }
        }
    }
}

pub async fn serve(env: Env) -> Result<()> {
    let (out, mut receiver) = mpsc::unbounded_channel::<String>();
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(line) = receiver.recv().await {
            if stdout.write_all(line.as_bytes()).await.is_err() || stdout.write_all(b"\n").await.is_err() {
                break;
            }
            if receiver.is_empty() {
                let _ = stdout.flush().await;
            }
        }
        let _ = stdout.flush().await;
    });
    let server = Arc::new(Server::new(out, env)?);
    let mut input = BufReader::new(tokio::io::stdin());
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        // A read error ends the loop like EOF, so partial work below is still saved.
        if !matches!(input.read_until(b'\n', &mut bytes).await, Ok(count) if count > 0) {
            break;
        }
        let line = String::from_utf8_lossy(&bytes);
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let is_shutdown =
            line.contains("\"shutdown\"") && serde_json::from_str::<Value>(line).ok().and_then(|v| v.get("method").cloned()) == Some(json!("shutdown"));
        server.dispatch(line);
        if is_shutdown {
            break;
        }
    }
    // stdin closed (the UI exited or crashed) or shutdown: save partial work and release the session.
    server.dispose();
    for (_, task) in server.tasks.lock().expect("lock").drain() {
        task.abort();
    }
    drop(server);
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), writer).await;
    Ok(())
}
