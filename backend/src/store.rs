//! Durable session store. Synchronous transactions keep accepted user input
//! durable before any HTTP call. The schema is unchanged from the TypeScript
//! core (user_version 3), so existing databases open as they are.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;

use anyhow::{Result, anyhow, bail};
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::config::{ModelSelection, ProviderId};
use crate::context::{ContextRecord, ContextState, empty_context_state};
use crate::portable::{PortableMessage, PortableSession, parse_session_export, validate_title};
#[cfg(test)]
use crate::types::{Attempt, ModelSwitch};
use crate::types::{MessageStatus, Role, Session, SessionMessage, StartedTurn, auto_title, new_id, now_ms};

const CONTEXT_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS context_state (
        session_id TEXT PRIMARY KEY REFERENCES sessions(id), notes TEXT NOT NULL,
        force_compact INTEGER NOT NULL, overrides_json TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS context_runs (
        id TEXT PRIMARY KEY, session_id TEXT NOT NULL REFERENCES sessions(id),
        message_id TEXT REFERENCES messages(id), record_json TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS context_runs_session ON context_runs(session_id);
";

const NEW_CONVERSATION: &str = "New conversation";

fn session_from(row: &Row) -> rusqlite::Result<Session> {
    let provider: Option<String> = row.get("selected_provider")?;
    let model: Option<String> = row.get("selected_model")?;
    Ok(Session {
        id: row.get("id")?,
        workspace: row.get("workspace")?,
        title: row.get("title")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
        selection: match (provider.as_deref().and_then(ProviderId::parse), model) {
            (Some(provider), Some(model)) => Some(ModelSelection { provider, model }),
            _ => None,
        },
    })
}

fn bad_value(column: usize, what: &str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(column, rusqlite::types::Type::Text, format!("invalid {what}").into())
}

fn message_from(row: &Row) -> rusqlite::Result<SessionMessage> {
    let role: String = row.get("role")?;
    let status: String = row.get("status")?;
    let status = MessageStatus::parse(&status).ok_or_else(|| bad_value(5, "status"))?;
    let provider: Option<String> = row.get("provider")?;
    let provider = provider.as_deref().and_then(ProviderId::parse);
    Ok(SessionMessage {
        id: row.get("id")?,
        session_id: row.get("session_id")?,
        turn_id: row.get("turn_id")?,
        role: Role::parse(&role).ok_or_else(|| bad_value(3, "role"))?,
        content: row.get("content")?,
        status,
        created_at: row.get("created_at")?,
        model: if provider.is_some() { row.get("model")? } else { None },
        provider,
        error: row.get::<_, Option<String>>("error")?.filter(|e| !e.is_empty()),
        interrupted: status == MessageStatus::Interrupted,
    })
}

/// Whether a process with this ID is still running. Permission errors are not
/// proof that the other process has died.
pub fn process_is_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // SAFETY: kill with signal 0 only checks for existence/permission.
        let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
        result == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, GetLastError, STILL_ACTIVE};
        use windows_sys::Win32::System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
        // SAFETY: plain Win32 calls; the handle is closed before returning.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return GetLastError() != ERROR_INVALID_PARAMETER;
            }
            let mut code = 0u32;
            let ok = GetExitCodeProcess(handle, &mut code);
            CloseHandle(handle);
            ok == 0 || code == STILL_ACTIVE as u32
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        true
    }
}

#[derive(Clone, Copy)]
enum TxMode {
    Immediate,
    Deferred,
}

pub struct SessionStore {
    conn: Option<Connection>,
    owner: String,
    pid: u32,
}

impl SessionStore {
    pub fn open(path: &str) -> Result<SessionStore> {
        if path != ":memory:"
            && let Some(parent) = Path::new(path).parent().filter(|p| !p.as_os_str().is_empty())
        {
            create_private_dir(parent)?;
        }
        let conn = Connection::open(path)?;
        let mut store = SessionStore { conn: Some(conn), owner: new_id(), pid: std::process::id() };
        if let Err(error) = store.initialize(path) {
            if let Some(conn) = store.conn.take() {
                let _ = conn.close();
            }
            return Err(error);
        }
        Ok(store)
    }

    fn initialize(&self, path: &str) -> Result<()> {
        let db = self.db()?;
        db.execute_batch("PRAGMA busy_timeout = 5000; PRAGMA foreign_keys = ON;")?;
        let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version > 3 {
            bail!("This session database was created by a newer NightOwl. Upgrade NightOwl to open it.");
        }
        db.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))?;
        db.execute_batch("PRAGMA synchronous = FULL;")?;
        if version == 0 {
            self.migrate()?;
        }
        if version == 1 || version == 2 {
            self.upgrade(path)?;
        }
        Ok(())
    }

    fn db(&self) -> Result<&Connection> {
        self.conn.as_ref().ok_or_else(|| anyhow!("The session store is closed."))
    }

    /// Runs `f` in a transaction. Nested calls become savepoints, so an outer
    /// failure rolls the whole operation back together.
    fn transaction<T>(&self, mode: TxMode, f: impl FnOnce() -> Result<T>) -> Result<T> {
        let db = self.db()?;
        if !db.is_autocommit() {
            db.execute_batch("SAVEPOINT nested")?;
            return match f() {
                Ok(value) => {
                    db.execute_batch("RELEASE nested")?;
                    Ok(value)
                }
                Err(error) => {
                    let _ = db.execute_batch("ROLLBACK TO nested; RELEASE nested");
                    Err(error)
                }
            };
        }
        db.execute_batch(match mode {
            TxMode::Immediate => "BEGIN IMMEDIATE",
            TxMode::Deferred => "BEGIN DEFERRED",
        })?;
        match f().and_then(|value| db.execute_batch("COMMIT").map(|_| value).map_err(Into::into)) {
            Ok(value) => Ok(value),
            Err(error) => {
                if !db.is_autocommit() {
                    let _ = db.execute_batch("ROLLBACK");
                }
                Err(error)
            }
        }
    }

    fn migrate(&self) -> Result<()> {
        self.transaction(TxMode::Immediate, || {
            self.db()?.execute_batch(&format!(
                "
                CREATE TABLE IF NOT EXISTS sessions (
                    id TEXT PRIMARY KEY, workspace TEXT NOT NULL, title TEXT NOT NULL,
                    created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, opened_at INTEGER NOT NULL,
                    owner TEXT, owner_pid INTEGER, selected_provider TEXT, selected_model TEXT
                );
                CREATE INDEX IF NOT EXISTS sessions_workspace ON sessions(workspace, opened_at DESC);
                CREATE TABLE IF NOT EXISTS messages (
                    id TEXT PRIMARY KEY, session_id TEXT NOT NULL REFERENCES sessions(id), turn_id TEXT NOT NULL,
                    role TEXT NOT NULL CHECK(role IN ('user','assistant')), content TEXT NOT NULL,
                    status TEXT NOT NULL CHECK(status IN ('streaming','completed','interrupted','failed')),
                    created_at INTEGER NOT NULL, provider TEXT, model TEXT, error TEXT
                );
                CREATE INDEX IF NOT EXISTS messages_session ON messages(session_id);
                CREATE TABLE IF NOT EXISTS attempts (
                    id TEXT PRIMARY KEY, session_id TEXT NOT NULL REFERENCES sessions(id),
                    message_id TEXT NOT NULL UNIQUE REFERENCES messages(id), provider TEXT NOT NULL, model TEXT NOT NULL,
                    status TEXT NOT NULL CHECK(status IN ('streaming','completed','interrupted','failed')),
                    started_at INTEGER NOT NULL, finished_at INTEGER, error TEXT
                );
                CREATE TABLE IF NOT EXISTS model_switches (
                    id TEXT PRIMARY KEY, session_id TEXT NOT NULL REFERENCES sessions(id),
                    from_provider TEXT, from_model TEXT, to_provider TEXT NOT NULL, to_model TEXT NOT NULL, created_at INTEGER NOT NULL
                );
                {CONTEXT_SCHEMA}
                PRAGMA user_version = 3;
                "
            ))?;
            Ok(())
        })
    }

    fn upgrade(&self, path: &str) -> Result<()> {
        self.transaction(TxMode::Immediate, || {
            let db = self.db()?;
            let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            if version >= 3 {
                return Ok(()); // Another process may have completed the migration while we waited.
            }
            let mut statement = db.prepare("SELECT owner_pid FROM sessions WHERE owner IS NOT NULL AND owner_pid IS NOT NULL")?;
            let owners = statement.query_map([], |r| r.get::<_, i64>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
            if owners.into_iter().any(|pid| u32::try_from(pid).is_ok_and(process_is_alive)) {
                bail!("Close other NightOwl processes before upgrading saved sessions.");
            }
            // serialize() includes committed WAL content. Normalize the snapshot to
            // rollback-journal format so read-only readers need no WAL/SHM sidecars.
            // Finish before any schema change.
            if path != ":memory:" {
                let backup_path = format!("{path}.v{version}-{}-{}.sqlite", now_ms(), new_id());
                let data = db.serialize(rusqlite::MAIN_DB)?;
                write_private_new(Path::new(&backup_path), &data)?;
                let backup = Connection::open(&backup_path)?;
                backup.query_row("PRAGMA journal_mode = DELETE", [], |_| Ok(()))?;
                backup.close().map_err(|(_, e)| e)?;
            }
            if version == 1 {
                db.execute_batch(
                    "
                    ALTER TABLE sessions ADD COLUMN selected_provider TEXT;
                    ALTER TABLE sessions ADD COLUMN selected_model TEXT;
                    UPDATE sessions SET
                        selected_provider = (SELECT provider FROM attempts WHERE session_id = sessions.id ORDER BY rowid DESC LIMIT 1),
                        selected_model = (SELECT model FROM attempts WHERE session_id = sessions.id ORDER BY rowid DESC LIMIT 1);
                    CREATE TABLE model_switches (
                        id TEXT PRIMARY KEY, session_id TEXT NOT NULL REFERENCES sessions(id),
                        from_provider TEXT, from_model TEXT, to_provider TEXT NOT NULL, to_model TEXT NOT NULL, created_at INTEGER NOT NULL
                    );
                    ",
                )?;
            }
            db.execute_batch(&format!("{CONTEXT_SCHEMA} PRAGMA user_version = 3;"))?;
            Ok(())
        })
    }

    pub fn list(&self, workspace: &str) -> Result<Vec<Session>> {
        let db = self.db()?;
        let mut statement = db.prepare("SELECT * FROM sessions WHERE workspace = ? ORDER BY opened_at DESC, rowid DESC")?;
        Ok(statement.query_map([workspace], session_from)?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn create(&self, workspace: &str, selection: Option<&ModelSelection>) -> Result<Session> {
        let now = now_ms();
        let id = new_id();
        self.db()?.execute(
            "INSERT INTO sessions (id,workspace,title,created_at,updated_at,opened_at,owner,owner_pid,selected_provider,selected_model)
             VALUES (?,?,?,?,?,?,?,?,?,?)",
            params![
                id,
                workspace,
                NEW_CONVERSATION,
                now,
                now,
                now,
                self.owner,
                self.pid,
                selection.map(|s| s.provider.as_str()),
                selection.map(|s| s.model.as_str())
            ],
        )?;
        Ok(Session { id, workspace: workspace.into(), title: NEW_CONVERSATION.into(), created_at: now, updated_at: now, selection: selection.cloned() })
    }

    /// Acquires the session and recovers orphaned requests, never another live writer's requests.
    pub fn acquire(&self, id: &str, workspace: &str) -> Result<Session> {
        self.transaction(TxMode::Immediate, || {
            let db = self.db()?;
            let row = db
                .query_row("SELECT * FROM sessions WHERE id = ? AND workspace = ?", [id, workspace], |r| {
                    Ok((session_from(r)?, r.get::<_, Option<String>>("owner")?, r.get::<_, Option<i64>>("owner_pid")?))
                })
                .optional()?;
            let Some((session, owner, owner_pid)) = row else {
                bail!("Session not found in this workspace. Use --sessions to list its saved chats.");
            };
            let mine = owner.as_deref() == Some(self.owner.as_str());
            if owner.is_some() && !mine && owner_pid.and_then(|p| u32::try_from(p).ok()).is_some_and(process_is_alive) {
                bail!("This session is open in another NightOwl process. Close it there or launch with --new.");
            }
            if !mine {
                db.execute("UPDATE messages SET status = 'interrupted' WHERE session_id = ? AND status = 'streaming'", [id])?;
                db.execute("UPDATE attempts SET status = 'interrupted', finished_at = ? WHERE session_id = ? AND status = 'streaming'", params![now_ms(), id])?;
            }
            db.execute("UPDATE sessions SET owner = ?, owner_pid = ?, opened_at = ? WHERE id = ?", params![self.owner, self.pid, now_ms(), id])?;
            Ok(session)
        })
    }

    pub fn release(&self, id: &str) -> Result<()> {
        self.db()?.execute("UPDATE sessions SET owner = NULL, owner_pid = NULL WHERE id = ? AND owner = ?", [id, &self.owner])?;
        Ok(())
    }

    fn assert_owned(&self, id: &str) -> Result<()> {
        let owned = self.db()?.query_row("SELECT id FROM sessions WHERE id = ? AND owner = ?", [id, &self.owner], |_| Ok(())).optional()?;
        if owned.is_none() {
            bail!("NightOwl no longer owns this session; reopen it before sending another message.");
        }
        Ok(())
    }

    pub fn messages(&self, id: &str) -> Result<Vec<SessionMessage>> {
        let db = self.db()?;
        let mut statement = db.prepare("SELECT * FROM messages WHERE session_id = ? ORDER BY rowid")?;
        Ok(statement.query_map([id], message_from)?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn rename(&self, id: &str, title: &str) -> Result<String> {
        let clean = validate_title(title)?;
        self.transaction(TxMode::Immediate, || {
            self.assert_owned(id)?;
            self.db()?.execute("UPDATE sessions SET title = ?, updated_at = ? WHERE id = ?", params![clean, now_ms(), id])?;
            Ok(())
        })?;
        Ok(clean)
    }

    pub fn export_session(&self, id: &str, workspace: &str) -> Result<PortableSession> {
        self.transaction(TxMode::Deferred, || {
            let title: Option<String> =
                self.db()?.query_row("SELECT title FROM sessions WHERE id = ? AND workspace = ?", [id, workspace], |r| r.get(0)).optional()?;
            let Some(title) = title else { bail!("Session not found in this workspace.") };
            Ok(PortableSession {
                format: "nightowl-session".into(),
                version: 1,
                title,
                notes: self.context_state(id)?.notes,
                messages: self
                    .messages(id)?
                    .into_iter()
                    .map(|m| PortableMessage {
                        id: m.id,
                        turn_id: m.turn_id,
                        role: m.role,
                        content: m.content,
                        status: if m.status == MessageStatus::Streaming { MessageStatus::Interrupted } else { m.status },
                        created_at: m.created_at,
                        provider: m.provider,
                        model: m.model,
                        error: m.error,
                    })
                    .collect(),
            })
        })
    }

    pub fn import_session(&self, input: &PortableSession, workspace: &str, selection: Option<&ModelSelection>) -> Result<Session> {
        let data = parse_session_export(&serde_json::to_string(input)?)?;
        self.transaction(TxMode::Immediate, || {
            // Workspace, selected provider, limits, and permissions come from this machine.
            let mut session = self.create(workspace, selection)?;
            session.title = self.rename(&session.id, &data.title)?;
            let mut turn_ids: HashMap<&str, String> = HashMap::new();
            let db = self.db()?;
            for message in &data.messages {
                let turn = turn_ids.entry(message.turn_id.as_str()).or_insert_with(new_id).clone();
                // An imported reply is transcript evidence, not a newly executed request.
                // Its original request timing/attempt ID is deliberately not fabricated.
                db.execute(
                    "INSERT INTO messages (id,session_id,turn_id,role,content,status,created_at,provider,model,error) VALUES (?,?,?,?,?,?,?,?,?,?)",
                    params![
                        new_id(),
                        session.id,
                        turn,
                        message.role.as_str(),
                        message.content,
                        message.status.as_str(),
                        message.created_at,
                        message.provider.map(ProviderId::as_str),
                        message.model,
                        message.error
                    ],
                )?;
            }
            self.save_context_state(&session.id, &ContextState { notes: data.notes.clone(), ..empty_context_state() })?;
            Ok(session)
        })
    }

    pub fn start_turn(&self, id: &str, text: &str, selection: &ModelSelection, config_error: Option<&str>) -> Result<StartedTurn> {
        self.transaction(TxMode::Immediate, || {
            self.assert_owned(id)?;
            let db = self.db()?;
            let now = now_ms();
            let turn_id = new_id();
            let user_id = new_id();
            let assistant_id = new_id();
            let attempt_id = new_id();
            let status = if config_error.is_some() { MessageStatus::Failed } else { MessageStatus::Streaming };
            let first = db.query_row("SELECT id FROM messages WHERE session_id = ? LIMIT 1", [id], |_| Ok(())).optional()?.is_none();
            let insert = "INSERT INTO messages (id,session_id,turn_id,role,content,status,created_at,provider,model,error) VALUES (?,?,?,?,?,?,?,?,?,?)";
            db.execute(insert, params![user_id, id, turn_id, "user", text, "completed", now, None::<String>, None::<String>, None::<String>])?;
            db.execute(
                insert,
                params![assistant_id, id, turn_id, "assistant", "", status.as_str(), now, selection.provider.as_str(), selection.model, config_error],
            )?;
            db.execute(
                "INSERT INTO attempts (id,session_id,message_id,provider,model,status,started_at,finished_at,error) VALUES (?,?,?,?,?,?,?,?,?)",
                params![
                    attempt_id,
                    id,
                    assistant_id,
                    selection.provider.as_str(),
                    selection.model,
                    status.as_str(),
                    now,
                    config_error.map(|_| now),
                    config_error
                ],
            )?;
            let title: Option<String> = db.query_row("SELECT title FROM sessions WHERE id = ?", [id], |r| r.get(0)).optional()?;
            if first && title.as_deref() == Some(NEW_CONVERSATION) {
                db.execute("UPDATE sessions SET title = ?, updated_at = ? WHERE id = ?", params![auto_title(text), now, id])?;
            } else {
                db.execute("UPDATE sessions SET updated_at = ? WHERE id = ?", params![now, id])?;
            }
            let base = |message_id: String, role: Role, content: &str, status: MessageStatus| SessionMessage {
                id: message_id,
                session_id: id.into(),
                turn_id: turn_id.clone(),
                role,
                content: content.into(),
                status,
                created_at: now,
                provider: None,
                model: None,
                error: None,
                interrupted: false,
            };
            let mut assistant = base(assistant_id.clone(), Role::Assistant, "", status);
            assistant.provider = Some(selection.provider);
            assistant.model = Some(selection.model.clone());
            assistant.error = config_error.map(str::to_string);
            Ok(StartedTurn { user: base(user_id.clone(), Role::User, text, MessageStatus::Completed), assistant, attempt_id: attempt_id.clone() })
        })
    }

    pub fn save_reply(&self, session_id: &str, message_id: &str, content: &str, status: MessageStatus, error: Option<&str>) -> Result<()> {
        self.transaction(TxMode::Immediate, || {
            self.assert_owned(session_id)?;
            let db = self.db()?;
            let changed = db.execute(
                "UPDATE messages SET content = ?, status = ?, error = ? WHERE id = ? AND session_id = ? AND status = 'streaming'",
                params![content, status.as_str(), error, message_id, session_id],
            )?;
            if changed != 1 {
                bail!("Cannot save a reply that is no longer running.");
            }
            let now = now_ms();
            db.execute(
                "UPDATE attempts SET status = ?, finished_at = ?, error = ? WHERE message_id = ?",
                params![status.as_str(), if status == MessageStatus::Streaming { None } else { Some(now) }, error, message_id],
            )?;
            db.execute("UPDATE sessions SET updated_at = ? WHERE id = ?", params![now, session_id])?;
            Ok(())
        })
    }

    #[cfg(test)]
    pub fn attempts(&self, session_id: &str) -> Result<Vec<Attempt>> {
        let db = self.db()?;
        let mut statement = db.prepare(
            "SELECT id, session_id, message_id, provider, model, status, started_at, finished_at, error FROM attempts WHERE session_id = ? ORDER BY rowid",
        )?;
        let rows = statement.query_map([session_id], |r| {
            let status: String = r.get(5)?;
            Ok(Attempt {
                id: r.get(0)?,
                session_id: r.get(1)?,
                message_id: r.get(2)?,
                provider: r.get(3)?,
                model: r.get(4)?,
                status: MessageStatus::parse(&status).ok_or_else(|| bad_value(5, "status"))?,
                started_at: r.get(6)?,
                finished_at: r.get(7)?,
                error: r.get(8)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_selection(&self, session_id: &str, selection: &ModelSelection) -> Result<()> {
        self.transaction(TxMode::Immediate, || {
            self.assert_owned(session_id)?;
            let db = self.db()?;
            let (provider, model): (Option<String>, Option<String>) =
                db.query_row("SELECT selected_provider, selected_model FROM sessions WHERE id = ?", [session_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
            if provider.as_deref() == Some(selection.provider.as_str()) && model.as_deref() == Some(selection.model.as_str()) {
                return Ok(());
            }
            let now = now_ms();
            db.execute(
                "INSERT INTO model_switches (id,session_id,from_provider,from_model,to_provider,to_model,created_at) VALUES (?,?,?,?,?,?,?)",
                params![new_id(), session_id, provider, model, selection.provider.as_str(), selection.model, now],
            )?;
            db.execute(
                "UPDATE sessions SET selected_provider = ?, selected_model = ?, updated_at = ? WHERE id = ?",
                params![selection.provider.as_str(), selection.model, now, session_id],
            )?;
            Ok(())
        })
    }

    #[cfg(test)]
    pub fn switches(&self, session_id: &str) -> Result<Vec<ModelSwitch>> {
        let db = self.db()?;
        let mut statement = db.prepare(
            "SELECT id, session_id, from_provider, from_model, to_provider, to_model, created_at FROM model_switches WHERE session_id = ? ORDER BY rowid",
        )?;
        let rows = statement.query_map([session_id], |r| {
            Ok(ModelSwitch {
                id: r.get(0)?,
                session_id: r.get(1)?,
                from_provider: r.get(2)?,
                from_model: r.get(3)?,
                to_provider: r.get(4)?,
                to_model: r.get(5)?,
                created_at: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Releases ownership of every session this store holds, then closes the database.
    pub fn close(&mut self) {
        if let Some(conn) = self.conn.take() {
            let _ = conn.execute("UPDATE sessions SET owner = NULL, owner_pid = NULL WHERE owner = ?", [&self.owner]);
            let _ = conn.close();
        }
    }

    pub fn context_state(&self, session_id: &str) -> Result<ContextState> {
        let row = self
            .db()?
            .query_row("SELECT notes, force_compact, overrides_json FROM context_state WHERE session_id = ?", [session_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?))
            })
            .optional()?;
        Ok(match row {
            Some((notes, force, overrides)) => ContextState { notes, force_compact: force != 0, overrides: serde_json::from_str(&overrides)? },
            None => empty_context_state(),
        })
    }

    pub fn save_context_state(&self, session_id: &str, state: &ContextState) -> Result<()> {
        self.transaction(TxMode::Immediate, || {
            self.assert_owned(session_id)?;
            self.db()?.execute(
                "INSERT INTO context_state (session_id,notes,force_compact,overrides_json) VALUES (?,?,?,?)
                 ON CONFLICT(session_id) DO UPDATE SET notes=excluded.notes, force_compact=excluded.force_compact, overrides_json=excluded.overrides_json",
                params![session_id, state.notes, state.force_compact as i64, serde_json::to_string(&state.overrides)?],
            )?;
            Ok(())
        })
    }

    pub fn save_context_record(&self, session_id: &str, record: &ContextRecord, state: Option<&ContextState>) -> Result<()> {
        self.transaction(TxMode::Immediate, || {
            self.assert_owned(session_id)?;
            if let Some(state) = state {
                self.save_context_state(session_id, state)?;
            }
            let db = self.db()?;
            if let Some(message_id) = &record.message_id {
                let found = db.query_row("SELECT id FROM messages WHERE id = ? AND session_id = ?", [message_id, session_id], |_| Ok(())).optional()?;
                if found.is_none() {
                    bail!("Context must belong to a message in the current session.");
                }
            }
            db.execute(
                "INSERT INTO context_runs (id,session_id,message_id,record_json) VALUES (?,?,?,?)",
                params![record.id, session_id, record.message_id, serde_json::to_string(record)?],
            )?;
            Ok(())
        })
    }

    pub fn latest_context_record(&self, session_id: &str) -> Result<Option<ContextRecord>> {
        let row: Option<String> = self
            .db()?
            .query_row("SELECT record_json FROM context_runs WHERE session_id = ? ORDER BY rowid DESC LIMIT 1", [session_id], |r| r.get(0))
            .optional()?;
        Ok(match row {
            Some(json) => Some(serde_json::from_str(&json)?),
            None => None,
        })
    }
}

impl Drop for SessionStore {
    fn drop(&mut self) {
        self.close();
    }
}

pub(crate) fn create_private_dir(path: &Path) -> Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)?;
    Ok(())
}

pub(crate) fn write_private_new(path: &Path, data: &[u8]) -> Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(data)?;
    file.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::portable::{read_session_export, write_session_export};
    use std::path::PathBuf;

    fn selection() -> ModelSelection {
        ModelSelection { provider: ProviderId::Ollama, model: "test-model".into() }
    }

    pub(crate) fn temp_db() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.sqlite").to_string_lossy().into_owned();
        (dir, path)
    }

    fn raw(path: &str, sql: &str) {
        let db = Connection::open(path).unwrap();
        db.execute_batch(sql).unwrap();
    }

    #[test]
    fn persists_ordered_messages_attribution_and_attempts_across_reopen() {
        let (_dir, path) = temp_db();
        let mut store = SessionStore::open(&path).unwrap();
        let session = store.create("workspace", None).unwrap();
        let turn = store.start_turn(&session.id, "Use TypeScript", &selection(), None).unwrap();
        store.save_reply(&session.id, &turn.assistant.id, "I will use TypeScript", MessageStatus::Completed, None).unwrap();
        store.close();
        let reopened = SessionStore::open(&path).unwrap();
        reopened.acquire(&session.id, "workspace").unwrap();
        assert_eq!(reopened.list("workspace").unwrap()[0].title, "Use TypeScript");
        let messages = reopened.messages(&session.id).unwrap();
        assert_eq!(messages.iter().map(|m| m.content.as_str()).collect::<Vec<_>>(), ["Use TypeScript", "I will use TypeScript"]);
        assert_eq!(messages[1].provider, Some(ProviderId::Ollama));
        let attempt = &reopened.attempts(&session.id).unwrap()[0];
        assert_eq!((attempt.status, attempt.model.as_str(), attempt.message_id.as_str()), (MessageStatus::Completed, "test-model", turn.assistant.id.as_str()));
    }

    #[test]
    fn recovers_checkpointed_unfinished_replies_without_erasing_partial_text() {
        let (_dir, path) = temp_db();
        let mut store = SessionStore::open(&path).unwrap();
        let session = store.create("workspace", None).unwrap();
        let turn = store.start_turn(&session.id, "continue", &selection(), None).unwrap();
        store.save_reply(&session.id, &turn.assistant.id, "partial output", MessageStatus::Streaming, None).unwrap();
        store.close();
        let reopened = SessionStore::open(&path).unwrap();
        reopened.acquire(&session.id, "workspace").unwrap();
        let reply = &reopened.messages(&session.id).unwrap()[1];
        assert_eq!((reply.content.as_str(), reply.status, reply.interrupted), ("partial output", MessageStatus::Interrupted, true));
        assert_eq!(reopened.attempts(&session.id).unwrap()[0].status, MessageStatus::Interrupted);
    }

    #[test]
    fn another_live_writer_cannot_acquire_or_recover_an_active_session() {
        let (_dir, path) = temp_db();
        let mut first = SessionStore::open(&path).unwrap();
        let session = first.create("workspace", None).unwrap();
        first.start_turn(&session.id, "hello", &selection(), None).unwrap();
        let second = SessionStore::open(&path).unwrap();
        // Both stores live in this process; ownership tokens still separate them.
        let err = second.acquire(&session.id, "workspace").unwrap_err();
        assert!(err.to_string().contains("another NightOwl process"), "{err}");
        assert_eq!(first.messages(&session.id).unwrap()[1].status, MessageStatus::Streaming);
        assert!(second.start_turn(&session.id, "intruder", &selection(), None).unwrap_err().to_string().contains("no longer owns"));
        first.close();
        assert_eq!(second.acquire(&session.id, "workspace").unwrap().id, session.id);
    }

    #[test]
    fn sessions_are_workspace_scoped_and_finalized_replies_reject_stale_writes() {
        let (_dir, path) = temp_db();
        let store = SessionStore::open(&path).unwrap();
        let session = store.create("first-workspace", None).unwrap();
        let turn = store.start_turn(&session.id, "hello", &selection(), None).unwrap();
        store.save_reply(&session.id, &turn.assistant.id, "done", MessageStatus::Completed, None).unwrap();
        let err = store.save_reply(&session.id, &turn.assistant.id, "late chunk", MessageStatus::Streaming, None).unwrap_err();
        assert!(err.to_string().contains("no longer running"));
        assert_eq!(store.messages(&session.id).unwrap()[1].content, "done");
        assert!(store.list("second-workspace").unwrap().is_empty());
        assert!(store.acquire(&session.id, "second-workspace").unwrap_err().to_string().contains("not found"));
    }

    #[test]
    fn failed_turn_creation_is_atomic() {
        let (_dir, path) = temp_db();
        let store = SessionStore::open(&path).unwrap();
        let session = store.create("workspace", None).unwrap();
        raw(&path, "CREATE TRIGGER fail_attempt BEFORE INSERT ON attempts BEGIN SELECT RAISE(ABORT, 'simulated storage failure'); END;");
        let err = store.start_turn(&session.id, "must not be half saved", &selection(), None).unwrap_err();
        assert!(err.to_string().contains("simulated storage failure"), "{err}");
        assert!(store.messages(&session.id).unwrap().is_empty());
        assert!(store.attempts(&session.id).unwrap().is_empty());
    }

    #[test]
    fn refuses_newer_schema_versions_without_modifying_them() {
        let (_dir, path) = temp_db();
        raw(&path, "PRAGMA user_version = 99;");
        let err = SessionStore::open(&path).err().unwrap();
        assert!(err.to_string().contains("newer NightOwl"));
        let check = Connection::open(&path).unwrap();
        assert_eq!(check.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).unwrap(), 99);
    }

    #[test]
    fn recovers_the_lock_after_the_owner_process_exits() {
        let (_dir, path) = temp_db();
        let store = SessionStore::open(&path).unwrap();
        let session = store.create("workspace", None).unwrap();
        let turn = store.start_turn(&session.id, "crash recovery task", &selection(), None).unwrap();
        store.save_reply(&session.id, &turn.assistant.id, "checkpoint before exit", MessageStatus::Streaming, None).unwrap();
        // Simulate a process that died without cleanup: a foreign owner with a dead PID.
        let dead = std::process::Command::new(if cfg!(windows) { "cmd" } else { "true" })
            .args(if cfg!(windows) { &["/C", "exit"][..] } else { &[][..] })
            .spawn()
            .unwrap();
        let pid = dead.id();
        let mut child = dead;
        child.wait().unwrap();
        raw(&path, &format!("UPDATE sessions SET owner = 'crashed', owner_pid = {pid}"));
        std::mem::forget(store); // no close(): ownership stays as the crash left it
        let reopened = SessionStore::open(&path).unwrap();
        let session = reopened.list("workspace").unwrap().remove(0);
        reopened.acquire(&session.id, "workspace").unwrap();
        let reply = &reopened.messages(&session.id).unwrap()[1];
        assert_eq!((reply.content.as_str(), reply.status), ("checkpoint before exit", MessageStatus::Interrupted));
        assert_eq!(reopened.attempts(&session.id).unwrap()[0].status, MessageStatus::Interrupted);
    }

    fn legacy_database(live_owner: bool) -> (tempfile::TempDir, String, Connection) {
        let (dir, path) = temp_db();
        let db = Connection::open(&path).unwrap();
        db.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(())).unwrap();
        db.execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, workspace TEXT NOT NULL, title TEXT NOT NULL,
                created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, opened_at INTEGER NOT NULL, owner TEXT, owner_pid INTEGER);
            CREATE TABLE messages (id TEXT PRIMARY KEY, session_id TEXT NOT NULL REFERENCES sessions(id), turn_id TEXT NOT NULL,
                role TEXT NOT NULL, content TEXT NOT NULL, status TEXT NOT NULL, created_at INTEGER NOT NULL, provider TEXT, model TEXT, error TEXT);
            CREATE TABLE attempts (id TEXT PRIMARY KEY, session_id TEXT NOT NULL REFERENCES sessions(id), message_id TEXT NOT NULL UNIQUE REFERENCES messages(id),
                provider TEXT NOT NULL, model TEXT NOT NULL, status TEXT NOT NULL, started_at INTEGER NOT NULL, finished_at INTEGER, error TEXT);
            PRAGMA user_version = 1;",
        )
        .unwrap();
        db.execute(
            "INSERT INTO sessions VALUES ('old-session','workspace','Existing task',1,1,1,?,?)",
            params![live_owner.then_some("old-process"), live_owner.then_some(std::process::id())],
        )
        .unwrap();
        db.execute_batch(
            "INSERT INTO messages VALUES ('old-message','old-session','old-turn','assistant','Keep this history','completed',1,'ollama','legacy-model',NULL);
             INSERT INTO attempts VALUES ('old-attempt','old-session','old-message','ollama','legacy-model','completed',1,2,NULL);",
        )
        .unwrap();
        (dir, path, db)
    }

    fn backups(path: &str, marker: &str) -> Vec<PathBuf> {
        let dir = Path::new(path).parent().unwrap();
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                let name = p.file_name().unwrap().to_string_lossy();
                name.contains(marker) && name.ends_with(".sqlite")
            })
            .collect()
    }

    fn check_backup(file: &Path, version: i64) {
        let copy = file.with_file_name("portable-backup.sqlite");
        std::fs::copy(file, &copy).unwrap();
        let backup = Connection::open_with_flags(&copy, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        assert_eq!(backup.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).unwrap(), version);
        assert_eq!(backup.query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0)).unwrap(), "delete");
        assert_eq!(backup.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0)).unwrap(), "ok");
        assert_eq!(backup.query_row("SELECT content FROM messages", [], |r| r.get::<_, String>(0)).unwrap(), "Keep this history");
    }

    #[test]
    fn upgrades_v1_with_a_consistent_backup_including_wal_data() {
        // Keep the old connection open so the backup must include committed WAL pages.
        let (_dir, path, _legacy) = legacy_database(false);
        let store = SessionStore::open(&path).unwrap();
        let session = store.acquire("old-session", "workspace").unwrap();
        assert_eq!(session.selection, Some(ModelSelection { provider: ProviderId::Ollama, model: "legacy-model".into() }));
        assert_eq!(store.messages(&session.id).unwrap()[0].content, "Keep this history");
        store.set_selection(&session.id, &ModelSelection { provider: ProviderId::Openrouter, model: "new-model".into() }).unwrap();
        let switch = &store.switches(&session.id).unwrap()[0];
        assert_eq!((switch.from_model.as_deref(), switch.to_model.as_str()), (Some("legacy-model"), "new-model"));
        let found = backups(&path, ".v1-");
        assert_eq!(found.len(), 1);
        check_backup(&found[0], 1);
    }

    #[test]
    fn refuses_to_migrate_while_an_older_process_owns_a_session() {
        let (_dir, path, legacy) = legacy_database(true);
        let err = SessionStore::open(&path).err().unwrap();
        assert!(err.to_string().contains("Close other NightOwl processes"), "{err}");
        assert_eq!(legacy.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
        assert!(backups(&path, ".v1-").is_empty());
    }

    #[test]
    fn upgrades_v2_preserving_model_selection_and_switches() {
        let (_dir, path, legacy) = legacy_database(false);
        legacy
            .execute_batch(
                "ALTER TABLE sessions ADD COLUMN selected_provider TEXT;
                 ALTER TABLE sessions ADD COLUMN selected_model TEXT;
                 UPDATE sessions SET selected_provider='ollama', selected_model='legacy-model';
                 CREATE TABLE model_switches (id TEXT PRIMARY KEY, session_id TEXT, from_provider TEXT, from_model TEXT,
                    to_provider TEXT, to_model TEXT, created_at INTEGER);
                 INSERT INTO model_switches VALUES ('switch','old-session','openrouter','previous','ollama','legacy-model',1);
                 PRAGMA user_version = 2;",
            )
            .unwrap();
        let store = SessionStore::open(&path).unwrap();
        assert_eq!(store.acquire("old-session", "workspace").unwrap().selection.unwrap().model, "legacy-model");
        assert_eq!(store.switches("old-session").unwrap().len(), 1);
        assert_eq!(store.messages("old-session").unwrap()[0].content, "Keep this history");
        assert_eq!(store.context_state("old-session").unwrap(), empty_context_state());
        let found = backups(&path, ".v2-");
        check_backup(&found[0], 2);
        assert_eq!(legacy.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).unwrap(), 3);
    }

    #[test]
    fn selection_and_switch_event_roll_back_together() {
        let (_dir, path) = temp_db();
        let store = SessionStore::open(&path).unwrap();
        let session = store.create("workspace", Some(&ModelSelection { provider: ProviderId::Ollama, model: "old-model".into() })).unwrap();
        raw(&path, "CREATE TRIGGER refuse_switch BEFORE UPDATE OF selected_model ON sessions BEGIN SELECT RAISE(ABORT,'switch failed'); END;");
        let err = store.set_selection(&session.id, &ModelSelection { provider: ProviderId::Openrouter, model: "new-model".into() }).unwrap_err();
        assert!(err.to_string().contains("switch failed"));
        assert_eq!(store.list("workspace").unwrap()[0].selection.as_ref().unwrap().model, "old-model");
        assert!(store.switches(&session.id).unwrap().is_empty());
    }

    fn portable_setup() -> (tempfile::TempDir, String, SessionStore, Session) {
        let (dir, path) = temp_db();
        let store = SessionStore::open(&path).unwrap();
        let local = ModelSelection { provider: ProviderId::Ollama, model: "local".into() };
        let session = store.create("original-workspace", Some(&local)).unwrap();
        let turn = store.start_turn(&session.id, "Remember Sparrow", &local, None).unwrap();
        store.save_reply(&session.id, &turn.assistant.id, "Partial work", MessageStatus::Interrupted, None).unwrap();
        store.save_context_state(&session.id, &ContextState { notes: "Keep SQLite".into(), force_compact: true, ..Default::default() }).unwrap();
        (dir, path, store, session)
    }

    #[test]
    fn portable_sessions_round_trip_into_fresh_ids_and_workspace() {
        let (_dir, path, store, session) = portable_setup();
        store.rename(&session.id, "Portable Sparrow").unwrap();
        let data = store.export_session(&session.id, "original-workspace").unwrap();
        let file = Path::new(&path).with_file_name("chat.nightowl.json");
        write_session_export(&file, &data).unwrap();
        let parsed = read_session_export(&file).unwrap();
        let chosen = ModelSelection { provider: ProviderId::Openrouter, model: "chosen".into() };
        let copy = store.import_session(&parsed, "new-workspace", Some(&chosen)).unwrap();
        assert_ne!(copy.id, session.id);
        assert_eq!(copy.title, "Portable Sparrow");
        assert_eq!(copy.selection, Some(chosen));
        let messages = store.messages(&copy.id).unwrap();
        assert_ne!(messages[0].id, data.messages[0].id);
        assert_eq!(messages.iter().map(|m| m.content.as_str()).collect::<Vec<_>>(), ["Remember Sparrow", "Partial work"]);
        assert_eq!((messages[1].provider, messages[1].model.as_deref(), messages[1].interrupted), (Some(ProviderId::Ollama), Some("local"), true));
        assert_eq!(store.context_state(&copy.id).unwrap(), ContextState { notes: "Keep SQLite".into(), ..Default::default() });
        assert!(store.attempts(&copy.id).unwrap().is_empty());
        assert!(!serde_json::to_string(&data).unwrap().contains("original-workspace"));
        assert!(write_session_export(&file, &data).is_err());
        assert!(std::fs::read_to_string(&file).unwrap().contains("Sparrow"));
    }

    #[test]
    fn rejects_settings_tool_payloads_bad_references_versions_and_oversized_files() {
        let (_dir, path, store, session) = portable_setup();
        let valid = serde_json::to_value(store.export_session(&session.id, "original-workspace").unwrap()).unwrap();
        let m0 = valid["messages"][0].clone();
        let m1 = valid["messages"][1].clone();
        let with = |f: &dyn Fn(&mut serde_json::Value)| {
            let mut v = valid.clone();
            f(&mut v);
            v
        };
        let cases = [
            with(&|v| v["apiKey"] = "must-never-import".into()),
            with(&|v| v["version"] = 9.into()),
            with(&|v| {
                let mut m = m0.clone();
                m["role"] = "tool".into();
                v["messages"] = serde_json::json!([m]);
            }),
            with(&|v| v["messages"] = serde_json::json!([m1, m0])),
            with(&|v| v["messages"] = serde_json::json!([m0, m0])),
            with(&|v| {
                let mut m = m1.clone();
                m["status"] = serde_json::json!(["completed"]);
                v["messages"] = serde_json::json!([m0, m]);
            }),
            with(&|v| {
                let mut m = m0.clone();
                m["content"] = "x".repeat(1_000_001).into();
                v["messages"] = serde_json::json!([m]);
            }),
        ];
        for case in cases {
            assert!(parse_session_export(&case.to_string()).is_err(), "{case}");
        }
        let file = Path::new(&path).with_file_name("huge.json");
        std::fs::write(&file, " ".repeat(10 * 1024 * 1024 + 1)).unwrap();
        assert!(read_session_export(&file).unwrap_err().to_string().contains("10 MiB"));
        assert_eq!(store.list("original-workspace").unwrap().len(), 1);
    }

    #[test]
    fn imports_are_atomic_and_streaming_exports_stay_incomplete() {
        let (_dir, path, store, session) = portable_setup();
        let turn = store.start_turn(&session.id, "Pending", &ModelSelection { provider: ProviderId::Ollama, model: "local".into() }, None).unwrap();
        let data = store.export_session(&session.id, "original-workspace").unwrap();
        assert_eq!(data.messages.last().unwrap().status, MessageStatus::Interrupted);
        raw(&path, "CREATE TRIGGER refuse_import BEFORE INSERT ON context_state BEGIN SELECT RAISE(ABORT,'disk full'); END;");
        assert!(store.import_session(&data, "target", None).unwrap_err().to_string().contains("disk full"));
        assert!(store.list("target").unwrap().is_empty());
        assert_eq!(store.messages(&session.id).unwrap().last().unwrap().id, turn.assistant.id);
    }
}
