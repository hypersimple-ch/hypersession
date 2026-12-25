use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rusqlite::{Connection, OptionalExtension, params};
use thiserror::Error;

use crate::{
    AppConfig, AttentionItem, AttentionReason, ConfigError, OrchestratorMessage, OrchestratorRole,
    PendingQuestion, TurnSource, VoiceProvider, Agent, AgentCli, AgentStatus,
    config::parse_project_roots,
};

const FOCUS_KEY: &str = "focused_agent_id";
const HISTORY_SUMMARY_KEY: &str = "orchestrator_history_summary";
const HISTORY_SUMMARY_CURSOR_KEY: &str = "orchestrator_history_summary_cursor";

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("a live agent with the same (cli, pid, proc_start_time) already exists")]
    DuplicateLiveAgent,
    #[error("invalid enum value '{value}' in column '{column}'")]
    InvalidEnum { column: &'static str, value: String },
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("json serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("failed to create database directory: {0}")]
    Io(#[from] std::io::Error),
    #[error("config error: {0}")]
    Config(#[from] ConfigError),
}

pub struct Store {
    conn: Mutex<Connection>,
}

impl Store {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory()?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self, StoreError> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS agents (
                id TEXT PRIMARY KEY,
                cli TEXT NOT NULL,
                name TEXT NOT NULL,
                adopted INTEGER NOT NULL DEFAULT 0,
                pid INTEGER NOT NULL,
                proc_start_time INTEGER,
                kitty_socket TEXT,
                kitty_window_id INTEGER,
                session_id TEXT,
                session_name TEXT,
                transcript_path TEXT,
                repo_path TEXT NOT NULL,
                worktree_path TEXT,
                branch_name TEXT,
                model TEXT,
                status TEXT NOT NULL,
                previous_status TEXT,
                last_summary TEXT,
                needs_from_user TEXT,
                pending_question_json TEXT,
                last_turn_source TEXT,
                last_cursor TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE UNIQUE INDEX IF NOT EXISTS idx_agents_live_unique
                ON agents (cli, pid, COALESCE(proc_start_time, -1))
                WHERE status NOT IN ('archived', 'interrupted');

            CREATE TABLE IF NOT EXISTS state (
                key TEXT PRIMARY KEY,
                value TEXT
            );

            CREATE TABLE IF NOT EXISTS attention_queue (
                id TEXT PRIMARY KEY,
                agent_id TEXT NOT NULL UNIQUE,
                agent_name TEXT NOT NULL,
                reason TEXT NOT NULL,
                summary TEXT NOT NULL,
                needs_from_user TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS orchestrator_messages (
                id TEXT PRIMARY KEY,
                role TEXT NOT NULL,
                text TEXT NOT NULL,
                tool_name TEXT,
                tool_ok INTEGER,
                provider TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS settings (
                key TEXT PRIMARY KEY,
                value TEXT
            );
            "#,
        )?;
        // Idempotent migration for existing databases created before `session_name` or
        // `previous_status` existed.
        let (has_session_name, has_previous_status) = {
            let mut stmt = conn.prepare("PRAGMA table_info(agents)")?;
            let cols = stmt.query_map([], |row| row.get::<_, String>(1))?;
            let mut found_session_name = false;
            let mut found_previous_status = false;
            for col in cols {
                match col?.as_str() {
                    "session_name" => found_session_name = true,
                    "previous_status" => found_previous_status = true,
                    _ => {}
                }
            }
            (found_session_name, found_previous_status)
        };
        if !has_session_name {
            conn.execute("ALTER TABLE agents ADD COLUMN session_name TEXT", [])?;
        }
        if !has_previous_status {
            conn.execute("ALTER TABLE agents ADD COLUMN previous_status TEXT", [])?;
        }

        // Idempotent migration to exclude `interrupted` alongside `archived` from the live
        // uniqueness index so dead PIDs never block new or reused PIDs.
        let index_sql: Option<String> = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = 'idx_agents_live_unique'",
                [],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        if !index_sql.as_deref().is_some_and(|s| s.contains("'interrupted'")) {
            conn.execute_batch(
                r#"
                DROP INDEX IF EXISTS idx_agents_live_unique;
                CREATE UNIQUE INDEX idx_agents_live_unique
                    ON agents (cli, pid, COALESCE(proc_start_time, -1))
                    WHERE status NOT IN ('archived', 'interrupted');
                "#,
            )?;
        }
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn journal_mode(&self) -> Result<String, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mode: String = conn.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        Ok(mode)
    }

    pub fn upsert_agent(&self, agent: &Agent) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let pending_json = agent
            .pending_question
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let res = conn.execute(
            r#"
            INSERT INTO agents (
                id, cli, name, adopted, pid, proc_start_time,
                kitty_socket, kitty_window_id, session_id, session_name, transcript_path,
                repo_path, worktree_path, branch_name, model, status, previous_status,
                last_summary, needs_from_user, pending_question_json,
                last_turn_source, last_cursor, created_at, updated_at
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6,
                ?7, ?8, ?9, ?10, ?11,
                ?12, ?13, ?14, ?15, ?16, ?17,
                ?18, ?19, ?20,
                ?21, ?22, ?23, ?24
            )
            ON CONFLICT(id) DO UPDATE SET
                cli = excluded.cli,
                name = excluded.name,
                adopted = excluded.adopted,
                pid = excluded.pid,
                proc_start_time = excluded.proc_start_time,
                kitty_socket = excluded.kitty_socket,
                kitty_window_id = excluded.kitty_window_id,
                session_id = excluded.session_id,
                session_name = excluded.session_name,
                transcript_path = excluded.transcript_path,
                repo_path = excluded.repo_path,
                worktree_path = excluded.worktree_path,
                branch_name = excluded.branch_name,
                model = excluded.model,
                status = excluded.status,
                previous_status = excluded.previous_status,
                last_summary = excluded.last_summary,
                needs_from_user = excluded.needs_from_user,
                pending_question_json = excluded.pending_question_json,
                last_turn_source = excluded.last_turn_source,
                last_cursor = excluded.last_cursor,
                updated_at = excluded.updated_at
            "#,
            params![
                agent.id,
                agent.cli.as_str(),
                agent.name,
                i64::from(agent.adopted),
                i64::from(agent.pid),
                agent.proc_start_time.map(|v| v as i64),
                agent.kitty_socket,
                agent.kitty_window_id.map(|v| v as i64),
                agent.session_id,
                agent.session_name,
                agent
                    .transcript_path
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned()),
                agent.repo_path.to_string_lossy().into_owned(),
                agent
                    .worktree_path
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned()),
                agent.branch_name,
                agent.model,
                agent.status.as_str(),
                agent.previous_status.map(|s| s.as_str()),
                agent.last_summary,
                agent.needs_from_user,
                pending_json,
                agent.last_turn_source.map(|s| s.as_str()),
                agent.last_cursor,
                agent.created_at,
                agent.updated_at,
            ],
        );
        match res {
            Ok(_) => Ok(()),
            Err(rusqlite::Error::SqliteFailure(err, msg))
                if err.extended_code.get() == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
                    && msg
                        .as_deref()
                        .is_some_and(|m| m.contains("agents.cli") || m.contains("idx_agents_live_unique")) =>
            {
                Err(StoreError::DuplicateLiveAgent)
            }
            Err(err) => Err(StoreError::Sqlite(err)),
        }
    }

    pub fn get_agent(&self, id: &str) -> Result<Option<Agent>, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare(
            r#"
            SELECT
                id, cli, name, adopted, pid, proc_start_time,
                kitty_socket, kitty_window_id, session_id, session_name, transcript_path,
                repo_path, worktree_path, branch_name, model, status, previous_status,
                last_summary, needs_from_user, pending_question_json,
                last_turn_source, last_cursor, created_at, updated_at
            FROM agents
            WHERE id = ?1
            "#,
        )?;
        stmt.query_row(params![id], row_to_agent)
            .optional()
            .map_err(Into::into)
            .and_then(|opt| opt.transpose())
    }

    pub fn list_agents(&self, include_archived: bool) -> Result<Vec<Agent>, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let sql = if include_archived {
            r#"
            SELECT
                id, cli, name, adopted, pid, proc_start_time,
                kitty_socket, kitty_window_id, session_id, session_name, transcript_path,
                repo_path, worktree_path, branch_name, model, status, previous_status,
                last_summary, needs_from_user, pending_question_json,
                last_turn_source, last_cursor, created_at, updated_at
            FROM agents
            ORDER BY created_at ASC, rowid ASC
            "#
        } else {
            r#"
            SELECT
                id, cli, name, adopted, pid, proc_start_time,
                kitty_socket, kitty_window_id, session_id, session_name, transcript_path,
                repo_path, worktree_path, branch_name, model, status, previous_status,
                last_summary, needs_from_user, pending_question_json,
                last_turn_source, last_cursor, created_at, updated_at
            FROM agents
            WHERE status != 'archived'
            ORDER BY created_at ASC, rowid ASC
            "#
        };
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map([], row_to_agent)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row??);
        }
        Ok(out)
    }

    /// Returns distinct non-empty `repo_path` values from the `agents` table
    /// (including archived Agents), ordered by most recent `updated_at` descending.
    /// Pass `None` to return all distinct paths, or `Some(n)` to cap the result.
    pub fn list_recent_project_paths(&self, limit: Option<usize>) -> Result<Vec<PathBuf>, StoreError> {
        if limit == Some(0) {
            return Ok(Vec::new());
        }
        let conn = self.conn.lock().expect("store mutex poisoned");
        let sql_limit = limit.map(|n| n as i64).unwrap_or(-1);
        let mut stmt = conn.prepare(
            r#"
            SELECT repo_path
            FROM agents
            WHERE TRIM(repo_path) != ''
            GROUP BY repo_path
            ORDER BY MAX(updated_at) DESC, MAX(created_at) DESC, repo_path ASC
            LIMIT ?1
            "#,
        )?;
        let rows = stmt.query_map(params![sql_limit], |row| row.get::<_, String>(0))?;
        let mut paths = Vec::new();
        for row in rows {
            paths.push(PathBuf::from(row?));
        }
        Ok(paths)
    }

    pub fn get_focus(&self) -> Result<Option<String>, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let val: Option<String> = conn
            .query_row(
                "SELECT value FROM state WHERE key = ?1",
                params![FOCUS_KEY],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        Ok(val)
    }

    pub fn set_focus(&self, agent_id: Option<&str>) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            r#"
            INSERT INTO state (key, value) VALUES (?1, ?2)
            ON CONFLICT(key) DO UPDATE SET value = excluded.value
            "#,
            params![FOCUS_KEY, agent_id],
        )?;
        Ok(())
    }

    pub fn upsert_attention(&self, item: &AttentionItem) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            r#"
            INSERT INTO attention_queue (
                id, agent_id, agent_name, reason, summary, needs_from_user, created_at, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
            ON CONFLICT(agent_id) DO UPDATE SET
                id = excluded.id,
                agent_name = excluded.agent_name,
                reason = excluded.reason,
                summary = excluded.summary,
                needs_from_user = excluded.needs_from_user,
                created_at = CASE
                    WHEN attention_queue.reason = excluded.reason THEN attention_queue.created_at
                    ELSE excluded.created_at
                END,
                updated_at = excluded.updated_at
            "#,
            params![
                item.id,
                item.agent_id,
                item.agent_name,
                item.reason.as_str(),
                item.summary,
                item.needs_from_user,
                item.created_at,
                item.updated_at,
            ],
        )?;
        Ok(())
    }

    pub fn list_attention(&self) -> Result<Vec<AttentionItem>, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare(
            r#"
            SELECT id, agent_id, agent_name, reason, summary, needs_from_user, created_at, updated_at
            FROM attention_queue
            ORDER BY
                CASE reason
                    WHEN 'needs_input' THEN 0
                    WHEN 'failed' THEN 1
                    WHEN 'interrupted' THEN 2
                    WHEN 'completed' THEN 3
                    WHEN 'idle' THEN 4
                    ELSE 5
                END ASC,
                created_at ASC,
                rowid ASC
            "#,
        )?;
        let rows = stmt.query_map([], |row| {
            let reason_raw: String = row.get(3)?;
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                reason_raw,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, agent_id, agent_name, reason_raw, summary, needs_from_user, created_at, updated_at) =
                row?;
            let reason = AttentionReason::parse(&reason_raw).ok_or(StoreError::InvalidEnum {
                column: "reason",
                value: reason_raw,
            })?;
            out.push(AttentionItem {
                id,
                agent_id,
                agent_name,
                reason,
                summary,
                needs_from_user,
                created_at,
                updated_at,
            });
        }
        Ok(out)
    }

    pub fn remove_attention_for_agent(&self, agent_id: &str) -> Result<bool, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let count = conn.execute(
            "DELETE FROM attention_queue WHERE agent_id = ?1",
            params![agent_id],
        )?;
        Ok(count > 0)
    }

    pub fn append_orchestrator_message(
        &self,
        msg: &OrchestratorMessage,
    ) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            r#"
            INSERT INTO orchestrator_messages (
                id, role, text, tool_name, tool_ok, provider, created_at, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
            ON CONFLICT(id) DO UPDATE SET
                role = excluded.role,
                text = excluded.text,
                tool_name = excluded.tool_name,
                tool_ok = excluded.tool_ok,
                provider = excluded.provider,
                updated_at = excluded.updated_at
            "#,
            params![
                msg.id,
                msg.role.as_str(),
                msg.text,
                msg.tool_name,
                msg.tool_ok.map(i64::from),
                msg.provider.map(|p| p.as_str()),
                msg.created_at,
                msg.updated_at,
            ],
        )?;
        Ok(())
    }

    /// Returns up to `limit` most recent messages ordered oldest to newest.
    pub fn list_orchestrator_messages(
        &self,
        limit: usize,
    ) -> Result<Vec<OrchestratorMessage>, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare(
            r#"
            SELECT id, role, text, tool_name, tool_ok, provider, created_at, updated_at
            FROM (
                SELECT id, role, text, tool_name, tool_ok, provider, created_at, updated_at, rowid
                FROM orchestrator_messages
                ORDER BY created_at DESC, rowid DESC
                LIMIT ?1
            )
            ORDER BY created_at ASC, rowid ASC
            "#,
        )?;
        let rows = stmt.query_map(params![limit as i64], read_orchestrator_message_row)?;
        collect_orchestrator_messages(rows)
    }

    pub fn get_orchestrator_history_summary(&self) -> Result<Option<(String, String)>, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let summary: Option<String> = conn
            .query_row(
                "SELECT value FROM state WHERE key = ?1",
                params![HISTORY_SUMMARY_KEY],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        let cursor: Option<String> = conn
            .query_row(
                "SELECT value FROM state WHERE key = ?1",
                params![HISTORY_SUMMARY_CURSOR_KEY],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        match (summary, cursor) {
            (Some(s), Some(c)) if !s.trim().is_empty() && !c.trim().is_empty() => Ok(Some((s, c))),
            _ => Ok(None),
        }
    }

    pub fn set_orchestrator_history_summary(
        &self,
        summary: &str,
        cursor_msg_id: &str,
    ) -> Result<(), StoreError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        tx.execute(
            r#"
            INSERT INTO state (key, value) VALUES (?1, ?2)
            ON CONFLICT(key) DO UPDATE SET value = excluded.value
            "#,
            params![HISTORY_SUMMARY_KEY, summary],
        )?;
        tx.execute(
            r#"
            INSERT INTO state (key, value) VALUES (?1, ?2)
            ON CONFLICT(key) DO UPDATE SET value = excluded.value
            "#,
            params![HISTORY_SUMMARY_CURSOR_KEY, cursor_msg_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Returns up to `limit` most recent messages strictly after `after_id` ordered oldest to newest.
    /// If `after_id` is `None` or not found, falls back to `list_orchestrator_messages(limit)`.
    pub fn list_orchestrator_messages_since(
        &self,
        after_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<OrchestratorMessage>, StoreError> {
        let Some(after_id) = after_id.map(str::trim).filter(|s| !s.is_empty()) else {
            return self.list_orchestrator_messages(limit);
        };
        let conn = self.conn.lock().expect("store mutex poisoned");
        let cursor_rowid: Option<i64> = conn
            .query_row(
                "SELECT rowid FROM orchestrator_messages WHERE id = ?1",
                params![after_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(cursor_rowid) = cursor_rowid else {
            drop(conn);
            return self.list_orchestrator_messages(limit);
        };
        let mut stmt = conn.prepare(
            r#"
            SELECT id, role, text, tool_name, tool_ok, provider, created_at, updated_at
            FROM (
                SELECT id, role, text, tool_name, tool_ok, provider, created_at, updated_at, rowid
                FROM orchestrator_messages
                WHERE rowid > ?1
                ORDER BY created_at DESC, rowid DESC
                LIMIT ?2
            )
            ORDER BY created_at ASC, rowid ASC
            "#,
        )?;
        let rows = stmt.query_map(
            params![cursor_rowid, limit as i64],
            read_orchestrator_message_row,
        )?;
        collect_orchestrator_messages(rows)
    }

    pub fn has_settings(&self) -> Result<bool, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM settings", [], |row| row.get(0))?;
        Ok(count > 0)
    }

    pub fn save_settings(&self, config: &AppConfig) -> Result<(), StoreError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                r#"
                INSERT INTO settings (key, value) VALUES (?1, ?2)
                ON CONFLICT(key) DO UPDATE SET value = excluded.value
                "#,
            )?;
            for (key, value) in config.settings_entries() {
                stmt.execute(params![key, value])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn load_settings_entries(&self) -> Result<HashMap<String, Option<String>>, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare("SELECT key, value FROM settings")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })?;
        let mut entries = HashMap::new();
        for row in rows {
            let (k, v) = row?;
            entries.insert(k, v);
        }
        Ok(entries)
    }

    pub fn load_settings(
        &self,
        db_path: &Path,
        socket_path: &Path,
    ) -> Result<Option<AppConfig>, StoreError> {
        let entries = self.load_settings_entries()?;
        if entries.is_empty() {
            return Ok(None);
        }
        Ok(Some(AppConfig::from_settings_entries(
            db_path.to_path_buf(),
            socket_path.to_path_buf(),
            &entries,
        )?))
    }

    /// Reads `project_roots` live from the SQLite `settings` table.
    /// Returns `Ok(None)` if the `project_roots` row is absent.
    pub fn load_project_roots(&self) -> Result<Option<Vec<PathBuf>>, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let row: Option<Option<String>> = conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'project_roots'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        Ok(row.map(|opt| opt.as_deref().map(parse_project_roots).unwrap_or_default()))
    }

    /// Reads `default_agent_cli` and `default_agent_model` live from the SQLite `settings` table.
    /// Returns `Ok((None, None))` when the rows are absent or empty.
    pub fn load_default_agent_settings(
        &self,
    ) -> Result<(Option<AgentCli>, Option<String>), StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let read_opt = |key: &str| -> Result<Option<String>, StoreError> {
            let row: Option<Option<String>> = conn
                .query_row(
                    "SELECT value FROM settings WHERE key = ?1",
                    [key],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(row
                .flatten()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()))
        };
        let cli = match read_opt("default_agent_cli")? {
            Some(raw) => {
                let normalized = raw.to_ascii_lowercase();
                Some(AgentCli::parse(&normalized).ok_or(ConfigError::InvalidAgentCli(raw))?)
            }
            None => None,
        };
        let model = read_opt("default_agent_model")?;
        Ok((cli, model))
    }
}

fn row_to_agent(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<Agent, StoreError>> {
    let id: String = row.get(0)?;
    let cli_raw: String = row.get(1)?;
    let name: String = row.get(2)?;
    let adopted: i64 = row.get(3)?;
    let pid: i64 = row.get(4)?;
    let proc_start_time: Option<i64> = row.get(5)?;
    let kitty_socket: Option<String> = row.get(6)?;
    let kitty_window_id: Option<i64> = row.get(7)?;
    let session_id: Option<String> = row.get(8)?;
    let session_name: Option<String> = row.get(9)?;
    let transcript_path: Option<String> = row.get(10)?;
    let repo_path: String = row.get(11)?;
    let worktree_path: Option<String> = row.get(12)?;
    let branch_name: Option<String> = row.get(13)?;
    let model: Option<String> = row.get(14)?;
    let status_raw: String = row.get(15)?;
    let previous_status_raw: Option<String> = row.get(16)?;
    let last_summary: Option<String> = row.get(17)?;
    let needs_from_user: Option<String> = row.get(18)?;
    let pending_json: Option<String> = row.get(19)?;
    let last_turn_source_raw: Option<String> = row.get(20)?;
    let last_cursor: Option<String> = row.get(21)?;
    let created_at: String = row.get(22)?;
    let updated_at: String = row.get(23)?;

    let parse = || -> Result<Agent, StoreError> {
        let cli = AgentCli::parse(&cli_raw).ok_or(StoreError::InvalidEnum {
            column: "cli",
            value: cli_raw,
        })?;
        let status = AgentStatus::parse(&status_raw).ok_or(StoreError::InvalidEnum {
            column: "status",
            value: status_raw,
        })?;
        let previous_status = match previous_status_raw {
            Some(raw) => Some(AgentStatus::parse(&raw).ok_or(StoreError::InvalidEnum {
                column: "previous_status",
                value: raw,
            })?),
            None => None,
        };
        let pending_question: Option<PendingQuestion> = pending_json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?;
        let last_turn_source = match last_turn_source_raw {
            Some(raw) => Some(TurnSource::parse(&raw).ok_or(StoreError::InvalidEnum {
                column: "last_turn_source",
                value: raw,
            })?),
            None => None,
        };
        Ok(Agent {
            id,
            cli,
            name,
            adopted: adopted != 0,
            pid: pid as u32,
            proc_start_time: proc_start_time.map(|v| v as u64),
            kitty_socket,
            kitty_window_id: kitty_window_id.map(|v| v as u64),
            session_id,
            session_name,
            transcript_path: transcript_path.map(PathBuf::from),
            repo_path: PathBuf::from(repo_path),
            worktree_path: worktree_path.map(PathBuf::from),
            branch_name,
            model,
            status,
            previous_status,
            last_summary,
            needs_from_user,
            pending_question,
            last_turn_source,
            last_cursor,
            created_at,
            updated_at,
        })
    };

    Ok(parse())
}

type OrchestratorMessageRow = (
    String,
    String,
    String,
    Option<String>,
    Option<i64>,
    Option<String>,
    String,
    String,
);

fn read_orchestrator_message_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<OrchestratorMessageRow> {
    Ok((
        row.get::<_, String>(0)?,
        row.get::<_, String>(1)?,
        row.get::<_, String>(2)?,
        row.get::<_, Option<String>>(3)?,
        row.get::<_, Option<i64>>(4)?,
        row.get::<_, Option<String>>(5)?,
        row.get::<_, String>(6)?,
        row.get::<_, String>(7)?,
    ))
}

fn collect_orchestrator_messages(
    rows: impl Iterator<Item = rusqlite::Result<OrchestratorMessageRow>>,
) -> Result<Vec<OrchestratorMessage>, StoreError> {
    let mut out = Vec::new();
    for row in rows {
        let (id, role_raw, text, tool_name, tool_ok, provider_raw, created_at, updated_at) = row?;
        let role = OrchestratorRole::parse(&role_raw).ok_or(StoreError::InvalidEnum {
            column: "role",
            value: role_raw,
        })?;
        let provider = match provider_raw {
            Some(raw) => Some(VoiceProvider::parse(&raw).ok_or(StoreError::InvalidEnum {
                column: "provider",
                value: raw,
            })?),
            None => None,
        };
        out.push(OrchestratorMessage {
            id,
            role,
            text,
            tool_name,
            tool_ok: tool_ok.map(|v| v != 0),
            provider,
            created_at,
            updated_at,
        });
    }
    Ok(out)
}
