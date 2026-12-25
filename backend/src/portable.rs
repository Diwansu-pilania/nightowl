//! Portable session exports: chat text and task notes only. Never credentials,
//! tools, workspace paths or configuration.

use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::Path;

use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::config::ProviderId;
use crate::types::{MessageStatus, Role, utf16_len};

pub const MAX_EXPORT_BYTES: u64 = 10 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PortableMessage {
    pub id: String,
    pub turn_id: String,
    pub role: Role,
    pub content: String,
    pub status: MessageStatus,
    pub created_at: i64,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub provider: Option<ProviderId>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PortableSession {
    pub format: String,
    pub version: u32,
    pub title: String,
    pub notes: String,
    pub messages: Vec<PortableMessage>,
}

fn has_control(value: &str) -> bool {
    value.chars().any(|c| c.is_control())
}

pub fn validate_title(value: &str) -> Result<String> {
    let title = value.trim();
    if title.is_empty() || utf16_len(title) > 70 || title.chars().any(|c| (c as u32) < 0x20 || c as u32 == 0x7f) {
        bail!("Use a title of 1–70 characters without control characters.");
    }
    Ok(title.to_string())
}

fn object<'a>(value: &'a Value, keys: &[&str]) -> Result<&'a Map<String, Value>> {
    let Some(map) = value.as_object() else { bail!("Invalid session export object.") };
    if map.keys().any(|key| !keys.contains(&key.as_str())) {
        bail!("Unsupported field in session export. Credentials, tools, and configuration cannot be imported.");
    }
    Ok(map)
}

fn text(value: Option<&Value>, maximum: usize, name: &str, empty: bool) -> Result<String> {
    match value.and_then(Value::as_str) {
        Some(s) if (empty || !s.trim().is_empty()) && utf16_len(s) <= maximum => Ok(s.to_string()),
        _ => bail!("Invalid {name} in session export."),
    }
}

pub fn parse_session_export(raw: &str) -> Result<PortableSession> {
    if raw.len() as u64 > MAX_EXPORT_BYTES {
        bail!("Session exports must be at most 10 MiB.");
    }
    let value: Value = serde_json::from_str(raw).map_err(|_| anyhow!("The session export is not valid JSON."))?;
    let root = object(&value, &["format", "version", "title", "notes", "messages"])?;
    if root.get("format").and_then(Value::as_str) != Some("nightowl-session") || root.get("version").and_then(Value::as_f64) != Some(1.0) {
        bail!("Unsupported NightOwl session export version.");
    }
    let title = validate_title(&text(root.get("title"), 70, "title", false)?)?;
    let notes = text(root.get("notes"), 16000, "task notes", true)?;
    let Some(entries) = root.get("messages").and_then(Value::as_array).filter(|m| m.len() <= 20000) else {
        bail!("Invalid message list in session export.");
    };
    let mut ids = HashSet::new();
    let mut turns = HashSet::new();
    let mut last_turn = String::new();
    let mut last_role: Option<Role> = None;
    let mut messages = Vec::with_capacity(entries.len());
    for entry in entries {
        let row = object(entry, &["id", "turnId", "role", "content", "status", "createdAt", "provider", "model", "error"])?;
        let id = text(row.get("id"), 128, "message ID", false)?;
        let turn_id = text(row.get("turnId"), 128, "turn ID", false)?;
        if !ids.insert(id.clone()) {
            bail!("Duplicate message ID in session export.");
        }
        let role = match row.get("role").and_then(Value::as_str).and_then(Role::parse) {
            Some(role) => role,
            None => bail!("Only text chat messages can be imported."),
        };
        if turn_id != last_turn {
            if turns.contains(&turn_id) || role != Role::User {
                bail!("Every imported turn must begin with its user message.");
            }
            turns.insert(turn_id.clone());
            last_turn = turn_id.clone();
        } else if role != Role::Assistant || last_role != Some(Role::User) {
            bail!("Invalid message order in session export.");
        }
        last_role = Some(role);
        let Some(raw_status) = row.get("status").and_then(Value::as_str).and_then(MessageStatus::parse) else {
            bail!("Invalid message status in session export.");
        };
        let created_at = match row.get("createdAt") {
            Some(Value::Number(n)) => match n.as_i64() {
                Some(v) if (0..=9_007_199_254_740_991).contains(&v) => v,
                _ => bail!("Invalid timestamp in session export."),
            },
            _ => bail!("Invalid timestamp in session export."),
        };
        let content = text(row.get("content"), 1_000_000, "message content", role == Role::Assistant)?;
        let mut message = PortableMessage {
            id,
            turn_id,
            role,
            content,
            status: if raw_status == MessageStatus::Streaming { MessageStatus::Interrupted } else { raw_status },
            created_at,
            provider: None,
            model: None,
            error: None,
        };
        if role == Role::Assistant {
            message.provider = match row.get("provider").and_then(Value::as_str).and_then(ProviderId::parse) {
                Some(p) => Some(p),
                None => bail!("Unsupported assistant provider in session export."),
            };
            let model = text(row.get("model"), 256, "model", false)?;
            if model.chars().any(|c| c.is_whitespace() || c.is_control()) || has_control(&model) {
                bail!("Invalid model ID in session export.");
            }
            message.model = Some(model);
        } else if row.contains_key("provider") || row.contains_key("model") || row.contains_key("error") || raw_status != MessageStatus::Completed {
            bail!("User messages must be completed text without provider or error metadata.");
        }
        if row.contains_key("error") {
            message.error = Some(text(row.get("error"), 10000, "error", true)?);
        }
        if message.status == MessageStatus::Failed && message.error.as_deref().is_none_or(str::is_empty) {
            message.error = Some("Imported failed reply".into());
        }
        messages.push(message);
    }
    Ok(PortableSession { format: "nightowl-session".into(), version: 1, title, notes, messages })
}

pub fn read_session_export(path: &Path) -> Result<PortableSession> {
    let mut file = std::fs::File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_EXPORT_BYTES {
        bail!("Choose a session JSON file no larger than 10 MiB.");
    }
    let mut raw = String::new();
    file.read_to_string(&mut raw)?;
    parse_session_export(&raw)
}

/// Never overwrite an existing file, including credentials or another export.
pub fn write_session_export(path: &Path, data: &PortableSession) -> Result<()> {
    let raw = format!("{}\n", serde_json::to_string_pretty(data)?);
    parse_session_export(&raw)?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            anyhow!("{} already exists. Choose a new file name; exports never overwrite files.", path.display())
        } else {
            e.into()
        }
    })?;
    file.write_all(raw.as_bytes())?;
    file.sync_all()?;
    Ok(())
}
