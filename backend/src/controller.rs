//! Owns the request lifecycle independently of any UI or particular model.
//! State changes are pushed to a sink as full snapshots; streamed text is pushed
//! as small deltas so a long reply is not re-sent on every token.

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use futures_util::StreamExt;
use serde::Serialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::chat::{ChatModel, ChatRequest, EventStream, ProviderError, SYSTEM_PROMPT, StreamEvent, describe_error, to_model_messages};
use crate::config::{AppConfig, Env, ModelSelection, ProviderId, get_config_problem};
use crate::context::{
    BuildOptions, ContextOverride, ContextPlan, ContextRecord, ContextReport, ContextState, build_context, context_budget, empty_context_state, selection_key,
    validate_override,
};
use crate::portable::{read_session_export, write_session_export};
use crate::store::SessionStore;
use crate::types::{MessageStatus, Role, Session, SessionMessage, auto_title, new_id, now_ms};
use crate::urls::check_model_id;

pub type ModelFactory = Arc<dyn Fn(&AppConfig) -> Result<Arc<dyn ChatModel>> + Send + Sync>;
pub type ConfigResolver = Arc<dyn Fn(&ModelSelection) -> Result<AppConfig> + Send + Sync>;
pub type Sink = Arc<dyn Fn(Event) + Send + Sync>;

#[derive(Debug, Clone)]
pub enum Event {
    Snapshot(Box<Snapshot>),
    Delta { message_id: String, text: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Idle,
    Streaming,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    #[serde(serialize_with = "public_config")]
    pub config: AppConfig,
    pub session: Session,
    pub messages: Vec<SessionMessage>,
    pub status: Status,
    /// A persistence failure blocks further sends; never silently continue without saving.
    pub storage_error: Option<String>,
    pub context_state: ContextState,
    pub last_context: Option<ContextRecord>,
    pub context_error: Option<String>,
}

fn public_config<S: serde::Serializer>(config: &AppConfig, s: S) -> std::result::Result<S::Ok, S::Error> {
    config.public().serialize(s)
}

impl Snapshot {
    /// The snapshot as the UI sees it: no credentials, plus the current budget.
    pub fn to_json(&self) -> Value {
        let mut value = serde_json::to_value(self).expect("serializable");
        let budget = context_budget(&self.config, self.context_state.overrides.get(&selection_key(&self.config.selection()))).ok();
        value["budget"] = serde_json::to_value(budget).expect("serializable");
        value
    }
}

pub struct ControllerOptions {
    pub store: SessionStore,
    pub workspace: String,
    pub config: AppConfig,
    pub config_problem: Option<String>,
    pub session_id: Option<String>,
    pub start_new: bool,
    pub checkpoint_ms: u64,
    pub resolve_config: Option<ConfigResolver>,
    pub model_factory: ModelFactory,
    /// Explicit environment model/provider choices override the saved session on launch.
    pub prefer_config: bool,
    pub sink: Option<Sink>,
}

struct Active {
    id: u64,
    config: AppConfig,
    session_id: String,
    message_id: String,
    content: String,
    cancel: CancellationToken,
    timer: bool,
}

struct Inner {
    store: SessionStore,
    workspace: String,
    model: Arc<dyn ChatModel>,
    config_problem: Option<String>,
    model_factory: ModelFactory,
    resolve_config: ConfigResolver,
    checkpoint_ms: u64,
    snapshot: Snapshot,
    active: Option<Active>,
    disposed: bool,
    sink: Option<Sink>,
    next_request: u64,
    this: Weak<Mutex<Inner>>,
}

#[derive(Clone)]
pub struct SessionController {
    inner: Arc<Mutex<Inner>>,
}

fn message_text(error: &anyhow::Error) -> String {
    error.to_string()
}

fn no_env() -> Env {
    Env::new()
}

/// Default resolver: same base config, with limits/credentials reset when the selection changes.
fn default_resolver(base: AppConfig) -> ConfigResolver {
    Arc::new(move |selection: &ModelSelection| {
        let mut config = base.clone();
        config.provider = selection.provider;
        config.model = selection.model.clone();
        if selection.model != base.model || selection.provider != base.provider {
            config.context_window = None;
            config.max_output_tokens = None;
        }
        if selection.provider != base.provider {
            config.api_key = None;
            config.base_url = selection.provider.default_base_url().into();
        }
        Ok(config)
    })
}

impl SessionController {
    pub fn new(options: ControllerOptions) -> Result<SessionController> {
        let ControllerOptions {
            store,
            workspace,
            config: base,
            config_problem,
            session_id,
            start_new,
            checkpoint_ms,
            resolve_config,
            model_factory,
            prefer_config,
            sink,
        } = options;
        let resolve_config = resolve_config.unwrap_or_else(|| default_resolver(base.clone()));
        let id = match session_id {
            Some(id) => Some(id),
            None if start_new => None,
            None => store.list(&workspace)?.into_iter().next().map(|s| s.id),
        };
        let mut session = match &id {
            Some(id) => store.acquire(id, &workspace)?,
            None => store.create(&workspace, Some(&base.selection()))?,
        };
        let setup = (|| -> Result<_> {
            let config = match (&session.selection, prefer_config) {
                (Some(selection), false) => resolve_config(selection)?,
                _ => base.clone(),
            };
            let model = model_factory(&config)?;
            let mut problem = config_problem.clone();
            if problem.is_none() || config.provider != base.provider {
                problem = get_config_problem(&config, &no_env());
            }
            store.set_selection(&session.id, &config.selection())?;
            let messages = store.messages(&session.id)?;
            let context_state = store.context_state(&session.id)?;
            let last_context = store.latest_context_record(&session.id)?;
            Ok((config, model, problem, messages, context_state, last_context))
        })();
        let (config, model, problem, messages, context_state, last_context) = match setup {
            Ok(values) => values,
            Err(error) => {
                let _ = store.release(&session.id);
                return Err(error);
            }
        };
        session.selection = Some(config.selection());
        let inner = Arc::new_cyclic(|this| {
            Mutex::new(Inner {
                store,
                workspace,
                model,
                config_problem: problem,
                model_factory,
                resolve_config,
                checkpoint_ms,
                snapshot: Snapshot { config, session, messages, status: Status::Idle, storage_error: None, context_state, last_context, context_error: None },
                active: None,
                disposed: false,
                sink,
                next_request: 0,
                this: this.clone(),
            })
        });
        Ok(SessionController { inner })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn snapshot(&self) -> Snapshot {
        self.lock().snapshot.clone()
    }

    pub fn config(&self) -> AppConfig {
        self.lock().snapshot.config.clone()
    }

    /// Direct store access, for tests.
    #[cfg(test)]
    pub fn with_store<T>(&self, f: impl FnOnce(&SessionStore) -> T) -> T {
        f(&self.lock().store)
    }

    pub fn send(&self, text: &str) -> bool {
        self.lock().send(text)
    }

    pub fn stop(&self) {
        self.lock().stop();
    }

    pub fn reset(&self) -> bool {
        self.lock().reset()
    }

    pub fn list_sessions(&self) -> Result<Vec<Session>> {
        let inner = self.lock();
        inner.store.list(&inner.workspace)
    }

    pub fn rename(&self, title: &str) -> Result<()> {
        self.lock().rename(title)
    }

    pub fn export_session(&self, path: &Path) -> Result<()> {
        let inner = self.lock();
        inner.assert_context_editable()?;
        write_session_export(path, &inner.store.export_session(&inner.snapshot.session.id, &inner.workspace)?)
    }

    pub fn import_session(&self, path: &Path) -> Result<()> {
        let mut inner = self.lock();
        inner.assert_context_editable()?;
        let data = read_session_export(path)?;
        let selection = inner.snapshot.config.selection();
        let session = inner.store.import_session(&data, &inner.workspace, Some(&selection))?;
        if let Err(error) = inner.resume(&session.id) {
            let _ = inner.store.release(&session.id);
            return Err(error);
        }
        Ok(())
    }

    pub fn switch_model(&self, config: AppConfig, stop_active: bool, session_id: Option<&str>) -> Result<()> {
        self.lock().switch_model(config, stop_active, session_id)
    }

    pub fn resume(&self, id: &str) -> Result<()> {
        self.lock().resume(id)
    }

    pub fn preview_context(&self) -> Result<ContextPlan> {
        let inner = self.lock();
        inner.preview_context(&inner.snapshot.context_state)
    }

    pub fn set_notes(&self, notes: &str) -> Result<()> {
        self.lock().set_notes(notes)
    }

    pub fn set_context_limits(&self, limits: Option<ContextOverride>) -> Result<()> {
        self.lock().set_context_limits(limits)
    }

    pub fn restore_full_context(&self) -> Result<()> {
        let mut inner = self.lock();
        let state = ContextState { force_compact: false, ..inner.snapshot.context_state.clone() };
        inner.update_context(state)
    }

    pub fn compact(&self) -> Result<ContextReport> {
        self.lock().compact()
    }

    /// Stops any reply (saving its visible text), releases the session and closes storage.
    pub fn dispose(&self) {
        let mut inner = self.lock();
        if inner.disposed {
            return;
        }
        inner.stop();
        inner.disposed = true;
        inner.sink = None;
        inner.store.close();
    }
}

impl Inner {
    fn publish(&mut self) {
        if let Some(sink) = &self.sink {
            sink(Event::Snapshot(Box::new(self.snapshot.clone())));
        }
    }

    fn storage_failed(&mut self, error: &anyhow::Error) {
        self.snapshot.storage_error = Some(format!(
            "Could not save this session: {}. Keep this window open to copy any unsaved text; resolve the storage problem before reopening.",
            message_text(error)
        ));
        self.publish();
    }

    fn update_reply(&mut self, message_id: &str, content: &str, status: MessageStatus, error: Option<String>) {
        if let Some(message) = self.snapshot.messages.iter_mut().rev().find(|m| m.id == message_id) {
            message.content = content.to_string();
            message.status = status;
            message.interrupted = status == MessageStatus::Interrupted;
            message.error = error;
        }
    }

    fn is_active(&self, id: u64) -> bool {
        self.active.as_ref().is_some_and(|a| a.id == id)
    }

    fn send(&mut self, raw: &str) -> bool {
        let text = raw.trim();
        if self.disposed || self.active.is_some() || self.snapshot.storage_error.is_some() || text.is_empty() {
            return false;
        }
        let history = self.snapshot.messages.clone();
        let session_id = self.snapshot.session.id.clone();
        if self.config_problem.is_none() {
            // Keep oversized input in the editor; do not start a request or discard notes.
            let mut pending = history.clone();
            pending.push(SessionMessage {
                id: "pending".into(),
                session_id: session_id.clone(),
                turn_id: "pending".into(),
                role: Role::User,
                content: text.into(),
                status: MessageStatus::Completed,
                created_at: now_ms(),
                provider: None,
                model: None,
                error: None,
                interrupted: false,
            });
            if let Err(error) = self.prepare_context(&pending, &self.snapshot.context_state) {
                self.snapshot.context_error = Some(message_text(&error));
                self.publish();
                return false;
            }
        }
        // Only a provider/model pair crosses the storage boundary, never the API key/config.
        let selection = self.snapshot.config.selection();
        let turn = match self.store.start_turn(&session_id, text, &selection, self.config_problem.as_deref()) {
            Ok(turn) => turn,
            Err(error) => {
                self.storage_failed(&error);
                return false;
            }
        };
        let streaming = self.config_problem.is_none();
        self.next_request += 1;
        let request_id = self.next_request;
        if streaming {
            self.active = Some(Active {
                id: request_id,
                config: self.snapshot.config.clone(),
                session_id: session_id.clone(),
                message_id: turn.assistant.id.clone(),
                content: String::new(),
                cancel: CancellationToken::new(),
                timer: false,
            });
        }
        self.snapshot.session.updated_at = now_ms();
        if history.is_empty() && self.snapshot.session.title == "New conversation" {
            self.snapshot.session.title = auto_title(text);
        }
        let mut messages = history;
        messages.push(turn.user.clone());
        messages.push(turn.assistant);
        self.snapshot.messages = messages.clone();
        self.snapshot.status = if streaming { Status::Streaming } else { Status::Idle };
        self.snapshot.context_error = None;
        self.publish();
        if streaming {
            messages.pop();
            self.run(request_id, messages);
        }
        true
    }

    /// Saves the context record before any network request, then streams in a task.
    fn run(&mut self, request_id: u64, history: Vec<SessionMessage>) {
        let last_id = history.last().map(|m| m.id.clone());
        let prepared = self.prepare_context(&history, &self.snapshot.context_state.clone()).and_then(|plan| {
            self.record_context(&plan, last_id, None)?;
            Ok(plan)
        });
        let plan = match prepared {
            Ok(plan) => plan,
            Err(error) => {
                self.storage_failed(&error);
                self.finish(request_id, MessageStatus::Failed, Some("Could not save the context record. Nothing was sent.".into()));
                return;
            }
        };
        let request = ChatRequest {
            system: SYSTEM_PROMPT.into(),
            messages: to_model_messages(&plan.history),
            max_output_tokens: Some(plan.report.budget.max_output_tokens),
        };
        let stream = self.model.stream(request);
        let cancel = self.active.as_ref().map(|a| a.cancel.clone()).expect("active request");
        let this = self.this.clone();
        tokio::spawn(stream_reply(this, request_id, stream, cancel));
    }

    fn on_text(&mut self, request_id: u64, delta: &str) {
        if self.disposed || !self.is_active(request_id) {
            return;
        }
        let checkpoint_ms = self.checkpoint_ms;
        let active = self.active.as_mut().expect("checked");
        active.content.push_str(delta);
        let message_id = active.message_id.clone();
        let content = active.content.clone();
        let start_timer = !active.timer;
        active.timer = true;
        self.update_reply(&message_id, &content, MessageStatus::Streaming, None);
        if let Some(sink) = &self.sink {
            sink(Event::Delta { message_id, text: delta.to_string() });
        }
        if start_timer {
            let this = self.this.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(checkpoint_ms)).await;
                let Some(inner) = this.upgrade() else { return };
                let mut inner = inner.lock().unwrap_or_else(|p| p.into_inner());
                inner.checkpoint(request_id);
            });
        }
    }

    fn checkpoint(&mut self, request_id: u64) {
        if !self.is_active(request_id) {
            return;
        }
        let active = self.active.as_mut().expect("checked");
        active.timer = false;
        let (session_id, message_id, content) = (active.session_id.clone(), active.message_id.clone(), active.content.clone());
        if let Err(error) = self.store.save_reply(&session_id, &message_id, &content, MessageStatus::Streaming, None) {
            self.storage_failed(&error);
            self.stop();
        }
    }

    fn finish(&mut self, request_id: u64, status: MessageStatus, error: Option<String>) {
        if !self.is_active(request_id) {
            return;
        }
        let active = self.active.take().expect("checked");
        active.cancel.cancel();
        let saved = match self.store.save_reply(&active.session_id, &active.message_id, &active.content, status, error.as_deref()) {
            Ok(()) => true,
            Err(failure) => {
                self.storage_failed(&failure);
                false
            }
        };
        // On write failure, keep the latest text visible, but never label it a saved/completed reply.
        self.update_reply(&active.message_id, &active.content, if saved { status } else { MessageStatus::Interrupted }, error);
        self.snapshot.status = Status::Idle;
        self.publish();
    }

    fn stop(&mut self) {
        if let Some(id) = self.active.as_ref().map(|a| a.id) {
            self.finish(id, MessageStatus::Interrupted, None);
        }
    }

    fn reset(&mut self) -> bool {
        if self.disposed || self.snapshot.storage_error.is_some() {
            return false;
        }
        self.stop();
        if self.snapshot.storage_error.is_some() {
            return false;
        }
        let selection = self.snapshot.config.selection();
        let created = self.store.create(&self.workspace, Some(&selection)).and_then(|session| {
            self.store.release(&self.snapshot.session.id)?;
            Ok(session)
        });
        match created {
            Ok(session) => {
                self.snapshot.session = session;
                self.snapshot.messages = vec![];
                self.snapshot.status = Status::Idle;
                self.snapshot.context_state = empty_context_state();
                self.snapshot.last_context = None;
                self.snapshot.context_error = None;
                self.publish();
                true
            }
            Err(error) => {
                self.storage_failed(&error);
                false
            }
        }
    }

    fn rename(&mut self, title: &str) -> Result<()> {
        self.assert_context_editable()?;
        let saved = self.store.rename(&self.snapshot.session.id, title)?;
        self.snapshot.session.title = saved;
        self.publish();
        Ok(())
    }

    fn switch_model(&mut self, config: AppConfig, stop_active: bool, session_id: Option<&str>) -> Result<()> {
        if self.disposed || self.snapshot.storage_error.is_some() {
            bail!("Resolve the session storage problem before changing models.");
        }
        if session_id.is_some_and(|id| id != self.snapshot.session.id) {
            bail!("The conversation changed while checking the provider. Open the model picker again.");
        }
        check_model_id(&config.model)?;
        if let Some(problem) = get_config_problem(&config, &no_env()) {
            bail!(problem);
        }
        let next_model = (self.model_factory)(&config)?;
        if self.active.is_some() && !stop_active {
            bail!("A reply is running. Stop it before switching models.");
        }
        self.stop();
        if self.snapshot.storage_error.is_some() {
            bail!("The partial reply could not be saved; the model was not changed.");
        }
        let session_id = self.snapshot.session.id.clone();
        if let Err(error) = self.store.set_selection(&session_id, &config.selection()) {
            self.storage_failed(&error);
            return Err(error);
        }
        self.model = next_model;
        self.config_problem = None;
        self.snapshot.session.selection = Some(config.selection());
        self.snapshot.config = config;
        self.snapshot.context_error = None;
        self.publish();
        Ok(())
    }

    fn resume(&mut self, id: &str) -> Result<()> {
        if self.disposed || self.snapshot.storage_error.is_some() || id == self.snapshot.session.id {
            return Ok(());
        }
        // Check availability before interrupting the current request.
        let session = self.store.acquire(id, &self.workspace)?;
        let loaded = (|| -> Result<_> {
            let config = match &session.selection {
                Some(selection) => (self.resolve_config)(selection)?,
                None => self.snapshot.config.clone(),
            };
            let model = (self.model_factory)(&config)?;
            Ok((config, model, self.store.messages(id)?, self.store.context_state(id)?, self.store.latest_context_record(id)?))
        })();
        let (config, model, messages, context_state, last_context) = match loaded {
            Ok(values) => values,
            Err(error) => {
                let _ = self.store.release(id);
                return Err(error);
            }
        };
        self.stop();
        if self.snapshot.storage_error.is_some() {
            let _ = self.store.release(id);
            return Ok(());
        }
        let previous = self.snapshot.session.id.clone();
        self.store.release(&previous)?;
        self.model = model;
        self.config_problem = get_config_problem(&config, &no_env());
        self.snapshot.config = config;
        self.snapshot.session = session;
        self.snapshot.messages = messages;
        self.snapshot.status = Status::Idle;
        self.snapshot.context_state = context_state;
        self.snapshot.last_context = last_context;
        self.snapshot.context_error = None;
        self.publish();
        Ok(())
    }

    fn prepare_context(&self, messages: &[SessionMessage], state: &ContextState) -> Result<ContextPlan> {
        build_context(BuildOptions { config: &self.snapshot.config, messages, state, system: SYSTEM_PROMPT, protect_latest_turn: true })
    }

    fn preview_context(&self, state: &ContextState) -> Result<ContextPlan> {
        build_context(BuildOptions {
            config: &self.snapshot.config,
            messages: &self.snapshot.messages,
            state,
            system: SYSTEM_PROMPT,
            protect_latest_turn: false,
        })
    }

    fn record_context(&mut self, plan: &ContextPlan, message_id: Option<String>, state: Option<ContextState>) -> Result<()> {
        let record = ContextRecord {
            report: plan.report.clone(),
            provider: self.snapshot.config.provider,
            model: self.snapshot.config.model.clone(),
            id: new_id(),
            created_at: now_ms(),
            message_id,
        };
        self.store.save_context_record(&self.snapshot.session.id, &record, state.as_ref())?;
        self.snapshot.last_context = Some(record);
        if let Some(state) = state {
            self.snapshot.context_state = state;
            self.snapshot.context_error = None;
        }
        self.publish();
        Ok(())
    }

    fn assert_context_editable(&self) -> Result<()> {
        if self.disposed || self.snapshot.storage_error.is_some() {
            bail!("Resolve the storage problem before changing context.");
        }
        if self.active.is_some() {
            bail!("Stop the current reply before changing context or task notes.");
        }
        Ok(())
    }

    fn update_context(&mut self, state: ContextState) -> Result<()> {
        self.assert_context_editable()?;
        let session_id = self.snapshot.session.id.clone();
        if let Err(error) = self.store.save_context_state(&session_id, &state) {
            self.storage_failed(&error);
            return Err(error);
        }
        self.snapshot.context_state = state;
        self.snapshot.context_error = None;
        self.publish();
        Ok(())
    }

    fn set_notes(&mut self, notes: &str) -> Result<()> {
        if notes.encode_utf16().count() > 16_000 {
            bail!("Keep task notes under 16,000 characters; smaller models may require shorter notes.");
        }
        let state = ContextState { notes: notes.trim().to_string(), ..self.snapshot.context_state.clone() };
        self.update_context(state)
    }

    fn set_context_limits(&mut self, limits: Option<ContextOverride>) -> Result<()> {
        let mut state = self.snapshot.context_state.clone();
        let key = selection_key(&self.snapshot.config.selection());
        match limits {
            Some(limits) => {
                state.overrides.insert(key, validate_override(limits)?);
            }
            None => {
                state.overrides.remove(&key);
            }
        }
        self.update_context(state)
    }

    fn compact(&mut self) -> Result<ContextReport> {
        self.assert_context_editable()?;
        let state = ContextState { force_compact: true, ..self.snapshot.context_state.clone() };
        let plan = self.preview_context(&state)?;
        if let Err(error) = self.record_context(&plan, None, Some(state)) {
            self.storage_failed(&error);
            return Err(error);
        }
        Ok(plan.report)
    }
}

async fn stream_reply(this: Weak<Mutex<Inner>>, request_id: u64, mut stream: EventStream, cancel: CancellationToken) {
    let mut truncated = false;
    let outcome: std::result::Result<(), ProviderError> = loop {
        let item = tokio::select! {
            biased;
            // stop() already finished and saved the reply; nothing more to do.
            _ = cancel.cancelled() => return,
            item = stream.next() => item,
        };
        let Some(inner) = this.upgrade() else { return };
        match item {
            Some(Ok(StreamEvent::Text(delta))) => {
                let mut inner = inner.lock().unwrap_or_else(|p| p.into_inner());
                if !inner.is_active(request_id) || inner.disposed {
                    return;
                }
                inner.on_text(request_id, &delta);
            }
            Some(Ok(StreamEvent::Finish { truncated: t })) => truncated |= t,
            Some(Err(error)) => break Err(error),
            None => break Ok(()),
        }
    };
    let Some(inner) = this.upgrade() else { return };
    let mut inner = inner.lock().unwrap_or_else(|p| p.into_inner());
    match outcome {
        Ok(()) if truncated && inner.is_active(request_id) => {
            inner.snapshot.context_error =
                Some("The reply reached its token limit and was cut short. Use /context to raise the limit, or ask it to continue.".into());
            inner.finish(request_id, MessageStatus::Interrupted, None);
        }
        Ok(()) => inner.finish(request_id, MessageStatus::Completed, None),
        Err(error) => {
            let Some(config) = inner.active.as_ref().filter(|a| a.id == request_id).map(|a| a.config.clone()) else { return };
            let message = describe_error(&error, &config);
            inner.finish(request_id, MessageStatus::Failed, Some(message));
        }
    }
}

/// Provider check used by switch requests coming from the UI.
pub fn ensure_provider(provider: &str) -> Result<ProviderId> {
    ProviderId::parse(provider).ok_or_else(|| anyhow!("Choose OpenRouter or Ollama."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::create_model_at;
    use crate::registry::ProviderRegistry;
    use crate::settings::ProviderSettingsStore;
    use crate::testutil::{MockModel, MockServer, Reply, sse_reply, until};
    use rusqlite::Connection;
    use std::collections::HashMap;

    fn local() -> AppConfig {
        AppConfig {
            provider: ProviderId::Ollama,
            model: "test-model".into(),
            base_url: "http://localhost:0/v1".into(),
            api_key: None,
            context_window: None,
            max_output_tokens: None,
        }
    }

    fn cloud() -> AppConfig {
        AppConfig {
            provider: ProviderId::Openrouter,
            model: "cloud-model".into(),
            base_url: "https://openrouter.ai/api/v1".into(),
            api_key: Some("test-secret".into()),
            context_window: None,
            max_output_tokens: None,
        }
    }

    fn factory(model: Arc<MockModel>) -> ModelFactory {
        Arc::new(move |_| Ok(model.clone() as Arc<dyn ChatModel>))
    }

    fn open(path: &str, config: AppConfig, factory: ModelFactory) -> SessionController {
        SessionController::new(ControllerOptions {
            store: SessionStore::open(path).unwrap(),
            workspace: "workspace".into(),
            config,
            config_problem: None,
            session_id: None,
            start_new: false,
            checkpoint_ms: 10,
            resolve_config: None,
            model_factory: factory,
            prefer_config: false,
            sink: None,
        })
        .unwrap()
    }

    fn db() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.sqlite").to_string_lossy().into_owned();
        (dir, path)
    }

    fn raw(path: &str, sql: &str) {
        Connection::open(path).unwrap().execute_batch(sql).unwrap();
    }

    async fn idle(controller: &SessionController) {
        until(|| controller.snapshot().status == Status::Idle).await;
    }

    #[tokio::test]
    async fn commits_the_user_turn_immediately_and_replays_history_after_restart() {
        let (_dir, path) = db();
        let first = open(&path, local(), factory(MockModel::new(&["saved reply"])));
        assert!(first.send("The project is named Sparrow"));
        let id = first.snapshot().session.id;
        assert_eq!(first.with_store(|s| s.messages(&id).unwrap()[0].content.clone()), "The project is named Sparrow");
        idle(&first).await;
        first.dispose();
        let model = MockModel::new(&["saved reply"]);
        let second = open(&path, local(), factory(model.clone()));
        assert_eq!(second.snapshot().session.id, id);
        assert_eq!(second.snapshot().messages.len(), 2);
        second.send("What is the project's name?");
        idle(&second).await;
        let prompt = model.prompt(0);
        for text in ["The project is named Sparrow", "saved reply", "What is the project's name?"] {
            assert!(prompt.contains(text), "{prompt}");
        }
        second.dispose();
    }

    #[tokio::test]
    async fn checkpoints_during_streaming_and_flushes_visible_text_on_dispose() {
        let (_dir, path) = db();
        let chunks = vec!["chunk "; 40];
        let first = open(&path, local(), factory(MockModel::slow(&chunks, Duration::from_millis(10))));
        first.send("long response");
        let id = first.snapshot().session.id;
        until(|| first.with_store(|s| s.messages(&id).unwrap()[1].content.len()) > 0).await;
        assert_eq!(first.with_store(|s| s.messages(&id).unwrap()[1].status), MessageStatus::Streaming);
        let visible = first.snapshot().messages[1].content.clone();
        first.dispose();
        let model = MockModel::new(&["x"]);
        let second = open(&path, local(), factory(model.clone()));
        let reply = &second.snapshot().messages[1];
        assert!(reply.content.starts_with(&visible) && reply.interrupted, "{reply:?}");
        assert!(model.calls().is_empty());
        let history: Vec<_> = second.snapshot().messages.iter().map(|m| m.chat()).collect();
        assert!(serde_json::to_string(&to_model_messages(&history)).unwrap().contains("interrupted before it finished"));
        second.dispose();
    }

    #[tokio::test]
    async fn new_preserves_the_old_session_and_late_chunks_cannot_enter_the_new_one() {
        let (_dir, path) = db();
        let controller = open(&path, local(), factory(MockModel::slow(&vec!["old "; 20], Duration::from_millis(10))));
        controller.send("old task");
        until(|| controller.snapshot().messages.get(1).is_some_and(|m| !m.content.is_empty())).await;
        let original = controller.snapshot().session.id;
        assert!(controller.reset());
        assert_ne!(controller.snapshot().session.id, original);
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(controller.snapshot().messages.is_empty());
        assert_eq!(controller.with_store(|s| s.messages(&original).unwrap()[1].status), MessageStatus::Interrupted);
        controller.resume(&original).unwrap();
        assert_eq!(controller.snapshot().messages[0].content, "old task");
        controller.dispose();
    }

    #[tokio::test]
    async fn stopping_and_immediately_sending_again_leaves_the_new_request_active() {
        let (_dir, path) = db();
        let controller = open(&path, local(), factory(MockModel::slow(&["one ", "two ", "three"], Duration::from_millis(20))));
        controller.send("first");
        assert!(!controller.send("blocked"));
        controller.stop();
        assert!(controller.send("second"));
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(controller.snapshot().status, Status::Streaming);
        idle(&controller).await;
        let messages = controller.snapshot().messages;
        assert_eq!(messages.len(), 4);
        assert!(messages[1].interrupted);
        assert_eq!(messages[3].status, MessageStatus::Completed);
        controller.dispose();
    }

    #[tokio::test]
    async fn storage_failure_before_send_preserves_input_and_never_calls_the_model() {
        let (_dir, path) = db();
        let model = MockModel::new(&["x"]);
        let controller = open(&path, local(), factory(model.clone()));
        raw(&path, "CREATE TRIGGER full BEFORE INSERT ON messages BEGIN SELECT RAISE(ABORT,'disk full'); END;");
        assert!(!controller.send("do not lose this"));
        assert!(controller.snapshot().storage_error.unwrap().contains("disk full"));
        assert!(controller.snapshot().messages.is_empty());
        assert!(model.calls().is_empty());
        controller.dispose();
    }

    #[tokio::test]
    async fn failed_checkpoints_stop_the_request_and_keep_unsaved_text_visible() {
        let (_dir, path) = db();
        let controller = open(&path, local(), factory(MockModel::slow(&vec!["keep me "; 20], Duration::from_millis(10))));
        raw(&path, "CREATE TRIGGER full BEFORE UPDATE OF content ON messages BEGIN SELECT RAISE(ABORT,'disk full'); END;");
        controller.send("hello");
        until(|| controller.snapshot().storage_error.is_some()).await;
        let reply = controller.snapshot().messages[1].clone();
        assert!(reply.content.contains("keep me"));
        assert_eq!(reply.status, MessageStatus::Interrupted);
        assert!(!controller.send("blocked until storage fixed"));
        assert!(!controller.reset());
        controller.dispose();
    }

    // --- model switching ---

    fn per_provider(local: Arc<MockModel>, cloud: Arc<MockModel>) -> ModelFactory {
        Arc::new(move |config: &AppConfig| Ok(if config.provider == ProviderId::Ollama { local.clone() } else { cloud.clone() } as Arc<dyn ChatModel>))
    }

    #[tokio::test]
    async fn switching_preserves_history_and_attribution_then_restores_selection() {
        let (_dir, path) = db();
        let (ollama, openrouter) = (MockModel::new(&["local reply"]), MockModel::new(&["cloud reply"]));
        let controller = open(&path, local(), per_provider(ollama.clone(), openrouter.clone()));
        let id = controller.snapshot().session.id;
        controller.send("Remember Sparrow");
        idle(&controller).await;
        controller.switch_model(cloud(), false, None).unwrap();
        assert!(openrouter.calls().is_empty());
        controller.send("What did I say?");
        idle(&controller).await;
        assert!(openrouter.prompt(0).contains("Remember Sparrow"));
        let providers: Vec<_> =
            controller.with_store(|s| s.messages(&id).unwrap()).into_iter().filter(|m| m.role == Role::Assistant).map(|m| m.provider).collect();
        assert_eq!(providers, [Some(ProviderId::Ollama), Some(ProviderId::Openrouter)]);
        controller.switch_model(local(), false, None).unwrap();
        controller.send("Continue");
        idle(&controller).await;
        assert!(ollama.prompt(1).contains("cloud reply"));
        controller.switch_model(cloud(), false, None).unwrap();
        assert_eq!(controller.snapshot().session.id, id);
        let switches = controller.with_store(|s| s.switches(&id).unwrap());
        assert_eq!(switches.len(), 3);
        assert!(!serde_json::to_string(&switches).unwrap().contains("test-secret"));
        controller.dispose();
        let reopened = SessionController::new(ControllerOptions {
            store: SessionStore::open(&path).unwrap(),
            workspace: "workspace".into(),
            config: local(),
            config_problem: None,
            session_id: None,
            start_new: false,
            checkpoint_ms: 10,
            resolve_config: Some(Arc::new(|s: &ModelSelection| Ok(if s.provider == ProviderId::Openrouter { cloud() } else { local() }))),
            model_factory: per_provider(ollama, openrouter),
            prefer_config: false,
            sink: None,
        })
        .unwrap();
        assert_eq!(reopened.config().provider, ProviderId::Openrouter);
        assert_eq!(reopened.snapshot().messages.len(), 6);
        assert!(!reopened.snapshot().to_json().to_string().contains("test-secret"), "the UI snapshot never carries the key");
        reopened.dispose();
    }

    #[tokio::test]
    async fn requires_stop_consent_for_an_active_reply_and_prevents_late_chunks() {
        let (_dir, path) = db();
        let openrouter = MockModel::new(&["cloud reply"]);
        let controller = open(&path, local(), per_provider(MockModel::slow(&vec!["partial "; 30], Duration::from_millis(10)), openrouter.clone()));
        controller.send("long answer");
        until(|| controller.snapshot().messages.get(1).is_some_and(|m| !m.content.is_empty())).await;
        assert!(controller.switch_model(cloud(), false, None).unwrap_err().to_string().contains("Stop it"));
        assert_eq!(controller.config().provider, ProviderId::Ollama);
        controller.switch_model(cloud(), true, None).unwrap();
        let text = controller.snapshot().messages[1].content.clone();
        controller.send("continue here");
        idle(&controller).await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        let reply = &controller.snapshot().messages[1];
        assert_eq!((reply.content.as_str(), reply.status, reply.provider), (text.as_str(), MessageStatus::Interrupted, Some(ProviderId::Ollama)));
        let id = controller.snapshot().session.id;
        assert_eq!(controller.with_store(|s| s.attempts(&id).unwrap()[0].status), MessageStatus::Interrupted);
        assert!(openrouter.prompt(0).contains("interrupted before it finished"));
        controller.dispose();
    }

    #[tokio::test]
    async fn rejects_stale_session_changes_and_keeps_selection_if_persistence_fails() {
        let (_dir, path) = db();
        let controller = open(&path, local(), per_provider(MockModel::new(&["x"]), MockModel::new(&["y"])));
        assert!(controller.switch_model(cloud(), false, Some("wrong-id")).unwrap_err().to_string().contains("conversation changed"));
        raw(&path, "CREATE TRIGGER refuse BEFORE INSERT ON model_switches BEGIN SELECT RAISE(ABORT,'disk full'); END;");
        assert!(controller.switch_model(cloud(), false, None).unwrap_err().to_string().contains("disk full"));
        assert_eq!(controller.config().provider, ProviderId::Ollama);
        assert!(controller.snapshot().storage_error.unwrap().contains("disk full"));
        controller.dispose();
    }

    #[tokio::test]
    async fn exercises_both_providers_over_http_without_leaking_cloud_credentials_to_ollama() {
        let server = MockServer::start(|request| {
            if request.path.ends_with("/key") {
                Reply::json(serde_json::json!({ "data": {} }))
            } else if request.path.ends_with("/show") {
                Reply::json(serde_json::json!({ "capabilities": ["completion"] }))
            } else {
                Reply::sse(sse_reply("HTTP reply"))
            }
        })
        .await;
        let cloud_base = format!("{}/cloud", server.origin);
        let env: HashMap<String, String> = [("OPENROUTER_API_KEY", "synthetic-key"), ("OLLAMA_BASE_URL", server.origin.as_str())]
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let registry = Arc::new(ProviderRegistry::new(env, ProviderSettingsStore::new(None)).with_test_endpoints(&cloud_base, Duration::from_secs(5)));
        let (_dir, path) = db();
        let resolver = registry.clone();
        let base = cloud_base.clone();
        let controller = SessionController::new(ControllerOptions {
            store: SessionStore::open(&path).unwrap(),
            workspace: "test".into(),
            config: registry.config_for(&ModelSelection { provider: ProviderId::Openrouter, model: "cloud".into() }).unwrap(),
            config_problem: None,
            session_id: None,
            start_new: false,
            checkpoint_ms: 10,
            resolve_config: Some(Arc::new(move |s: &ModelSelection| resolver.config_for(s))),
            model_factory: Arc::new(move |config: &AppConfig| create_model_at(config, &base)),
            prefer_config: false,
            sink: None,
        })
        .unwrap();
        controller.send("Remember the constraint: use Rust");
        idle(&controller).await;
        let config = registry.validate(&ModelSelection { provider: ProviderId::Ollama, model: "local".into() }).await.unwrap();
        controller.switch_model(config, false, None).unwrap();
        controller.send("Continue my task");
        idle(&controller).await;
        let chats: Vec<_> = server.requests().into_iter().filter(|r| r.path.ends_with("/chat/completions")).collect();
        assert_eq!(chats.len(), 2);
        assert_eq!(chats[0].header("authorization"), Some("Bearer synthetic-key"));
        assert_eq!(chats[1].header("authorization"), None);
        let body: Value = serde_json::from_slice(&chats[1].body).unwrap();
        assert!(body["messages"].to_string().contains("Remember the constraint: use Rust"));
        assert_eq!(body["stream"], true);
        let snapshot = controller.snapshot();
        assert_eq!(snapshot.messages[1].content, "HTTP reply");
        assert_eq!(snapshot.messages[3].status, MessageStatus::Completed);
        controller.dispose();
    }

    #[tokio::test]
    async fn provider_errors_become_actionable_failed_replies() {
        let server = MockServer::start(|_| Reply::status(404, "{\"error\":{\"message\":\"model not found\"}}")).await;
        let (_dir, path) = db();
        let config = AppConfig { base_url: format!("{}/v1", server.origin), ..local() };
        let controller = SessionController::new(ControllerOptions {
            store: SessionStore::open(&path).unwrap(),
            workspace: "test".into(),
            config,
            config_problem: None,
            session_id: None,
            start_new: false,
            checkpoint_ms: 10,
            resolve_config: None,
            model_factory: Arc::new(|config: &AppConfig| create_model_at(config, "unused")),
            prefer_config: false,
            sink: None,
        })
        .unwrap();
        controller.send("hello");
        idle(&controller).await;
        let reply = &controller.snapshot().messages[1];
        assert_eq!(reply.status, MessageStatus::Failed);
        assert!(reply.error.as_deref().unwrap().contains("ollama pull test-model"));
        controller.dispose();
    }

    // --- context and notes ---

    fn context_setup(path: &str) -> (SessionController, Arc<MockModel>) {
        let model = MockModel::new(&[&"A saved answer. ".repeat(25)]);
        let config = AppConfig { model: "local".into(), ..local() };
        (open(path, config, factory(model.clone())), model)
    }

    #[tokio::test]
    async fn smaller_model_handoff_preserves_facts_enforces_limits_and_survives_restart() {
        let (_dir, path) = db();
        let (controller, model) = context_setup(&path);
        controller.set_notes("Project Sparrow. TypeScript only. SQLite persistence. Never use cloud sync.").unwrap();
        controller.set_context_limits(Some(ContextOverride { context_window: 16000, max_output_tokens: 1000 })).unwrap();
        let session_id = controller.snapshot().session.id;
        for i in 0..8 {
            assert!(controller.send(&format!("Discuss part {i}. {}", "detail ".repeat(90))));
            idle(&controller).await;
        }
        let original = controller.with_store(|s| s.messages(&session_id).unwrap());
        let smaller = AppConfig { model: "smaller".into(), context_window: Some(2048), ..local() };
        controller.switch_model(smaller.clone(), false, None).unwrap();
        assert!(controller.send("Continue the task"));
        idle(&controller).await;
        let calls = model.calls();
        let request = calls.last().unwrap();
        let prompt = serde_json::to_string(&request.messages).unwrap();
        for fact in ["Sparrow", "TypeScript only", "SQLite persistence", "Never use cloud sync", "Continue the task"] {
            assert!(prompt.contains(fact), "missing {fact}");
        }
        assert_eq!(request.max_output_tokens, Some(512));
        assert_eq!(calls.len(), 9, "compaction never generates extra model requests");
        assert_eq!(controller.with_store(|s| s.messages(&session_id).unwrap())[..original.len()], original[..]);
        let last = controller.snapshot().last_context.unwrap();
        assert!(last.report.compacted);
        assert_eq!(last.model, "smaller");
        controller.set_context_limits(Some(ContextOverride { context_window: 2048, max_output_tokens: 256 })).unwrap();
        controller.compact().unwrap();
        controller.dispose();
        let reopened = open(&path, AppConfig { model: "local".into(), ..local() }, factory(model));
        let snapshot = reopened.snapshot();
        assert!(snapshot.context_state.notes.contains("Sparrow"));
        assert!(snapshot.context_state.force_compact);
        assert_eq!(snapshot.context_state.overrides[&selection_key(&smaller.selection())].max_output_tokens, 256);
        assert!(!snapshot.last_context.unwrap().report.source_ids.is_empty());
        reopened.reset();
        assert_eq!(reopened.snapshot().context_state.notes, "");
        reopened.resume(&session_id).unwrap();
        assert!(reopened.snapshot().context_state.notes.contains("Sparrow"));
        reopened.set_notes("").unwrap();
        assert_eq!(reopened.snapshot().context_state.notes, "");
        reopened.dispose();
    }

    #[tokio::test]
    async fn oversized_input_stays_unaccepted() {
        let (_dir, path) = db();
        let (controller, model) = context_setup(&path);
        assert!(!controller.send(&"x".repeat(5000)));
        assert!(controller.snapshot().context_error.unwrap().contains("Nothing was sent"));
        let id = controller.snapshot().session.id;
        assert!(controller.with_store(|s| s.messages(&id).unwrap()).is_empty());
        assert!(model.calls().is_empty());
        controller.set_context_limits(Some(ContextOverride { context_window: 32000, max_output_tokens: 2048 })).unwrap();
        assert_eq!(controller.snapshot().context_error, None);
        controller.dispose();
    }

    #[tokio::test]
    async fn failed_context_persistence_prevents_requests_and_blocks_sends() {
        let (_dir, path) = db();
        let (controller, model) = context_setup(&path);
        raw(&path, "CREATE TRIGGER fail_context BEFORE INSERT ON context_runs BEGIN SELECT RAISE(ABORT,'disk full'); END;");
        assert!(controller.send("Save before sending"));
        idle(&controller).await;
        assert!(model.calls().is_empty());
        assert!(controller.snapshot().storage_error.unwrap().contains("disk full"));
        assert!(controller.snapshot().messages[1].error.as_deref().unwrap().contains("Nothing was sent"));
        assert!(!controller.send("blocked"));
        controller.dispose();
    }

    #[tokio::test]
    async fn notes_and_compaction_cannot_change_an_active_request() {
        let (_dir, path) = db();
        let controller = open(&path, local(), factory(MockModel::slow(&vec!["slow "; 20], Duration::from_millis(20))));
        controller.send("hello");
        assert!(controller.set_notes("new notes").unwrap_err().to_string().contains("Stop the current reply"));
        assert!(controller.compact().unwrap_err().to_string().contains("Stop the current reply"));
        controller.stop();
        controller.set_notes("safe after stopping").unwrap();
        assert_eq!(controller.snapshot().context_state.notes, "safe after stopping");
        controller.dispose();
    }

    #[tokio::test]
    async fn compaction_policy_and_record_roll_back_together() {
        let (_dir, path) = db();
        let (controller, _) = context_setup(&path);
        controller.set_notes("Keep this note").unwrap();
        raw(&path, "CREATE TRIGGER fail_context BEFORE INSERT ON context_runs BEGIN SELECT RAISE(ABORT,'disk full'); END;");
        assert!(controller.compact().unwrap_err().to_string().contains("disk full"));
        let id = controller.snapshot().session.id;
        let state = controller.with_store(|s| s.context_state(&id).unwrap());
        assert_eq!((state.notes.as_str(), state.force_compact), ("Keep this note", false));
        assert!(controller.with_store(|s| s.latest_context_record(&id).unwrap()).is_none());
        controller.dispose();
    }

    #[tokio::test]
    async fn deltas_and_snapshots_reach_the_sink() {
        let (_dir, path) = db();
        let events = Arc::new(Mutex::new(Vec::new()));
        let log = events.clone();
        let controller = SessionController::new(ControllerOptions {
            store: SessionStore::open(&path).unwrap(),
            workspace: "w".into(),
            config: local(),
            config_problem: None,
            session_id: None,
            start_new: false,
            checkpoint_ms: 10,
            resolve_config: None,
            model_factory: factory(MockModel::new(&["a", "b"])),
            prefer_config: false,
            sink: Some(Arc::new(move |event| log.lock().unwrap().push(event))),
        })
        .unwrap();
        controller.send("hi");
        idle(&controller).await;
        let events = events.lock().unwrap();
        let deltas: Vec<_> = events.iter().filter_map(|e| if let Event::Delta { text, .. } = e { Some(text.as_str()) } else { None }).collect();
        assert_eq!(deltas, ["a", "b"]);
        let Event::Snapshot(last) = events.last().unwrap() else { panic!("last event is a snapshot") };
        assert_eq!(last.messages[1].content, "ab");
        assert_eq!(last.status, Status::Idle);
        drop(events);
        controller.dispose();
    }
}
