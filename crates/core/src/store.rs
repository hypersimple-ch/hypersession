use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rusqlite::{Connection, OptionalExtension, params};
use thiserror::Error;

use crate::{
    Agent, AgentCli, AgentStatus, AppConfig, AttentionItem, ConfigError, OrchestratorMessage,
    OrchestratorRole, PendingQuestion, TurnSource, VoiceProvider, attention_reason_for_status,
    config::parse_project_roots, derive_attention_items,
};

const FOCUS_KEY: &str = "focused_agent_id";
const HISTORY_SUMMARY_KEY: &str = "orchestrator_history_summary";
const HISTORY_SUMMARY_CURSOR_KEY: &str = "orchestrator_history_summary_cursor";

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("a live agent with the same (cli, pid, proc_start_time) already exists")]
    DuplicateLiveAgent,
    #[error("empty agent identifier")]
    EmptyAgentIdentifier,
    #[error("agent not found: {0}")]
    AgentNotFound(String),
    #[error("ambiguous agent '{query}': matches {matches}")]
    AmbiguousAgent { query: String, matches: String },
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

/// Process/window handle captured before async liveness discovery so conditional
/// transitions (`mark_interrupted_if_handle_matches`, `archive_agent_if_handle_matches`)
/// never clobber a concurrently promoted or reattached Agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveHandle {
    pub pid: u32,
    pub proc_start_time: Option<u64>,
    pub kitty_window_id: Option<u64>,
}

impl LiveHandle {
    pub fn from_agent(agent: &Agent) -> Self {
        Self {
            pid: agent.pid,
            proc_start_time: agent.proc_start_time,
            kitty_window_id: agent.kitty_window_id,
        }
    }
}

/// New terminal/process handle attached when restoring an `Interrupted` Agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreHandle {
    pub pid: u32,
    pub proc_start_time: Option<u64>,
    pub kitty_socket: Option<String>,
    pub kitty_window_id: Option<u64>,
    pub session_id: Option<String>,
    pub transcript_path: Option<PathBuf>,
}

/// Result of atomically archiving an Agent together with any live siblings sharing
/// the same `(cli, kitty_socket, kitty_window_id)` surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveOutcome {
    pub agent: Agent,
    pub archived_sibling_ids: Vec<String>,
    pub already_archived: bool,
}

/// Resolution precedence mode for [`Store::resolve_agent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveMode {
    /// Exact ID, then non-archived exact name, then unique non-archived substring
    /// (ID or name), then archived exact name fallback.
    Default,
    /// Exact ID, then `Interrupted` exact name, then any exact name fallback.
    PreferInterrupted,
    /// Exact ID, then non-archived exact name, then unique non-archived substring
    /// (ID or name). Archived Agents are excluded from name/substring matching.
    LiveOnly,
}

/// Point-in-time snapshot read under a single store lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreSnapshot {
    pub focused_agent_id: Option<String>,
    pub agents: Vec<Agent>,
    pub attention: Vec<AttentionItem>,
    pub messages: Vec<OrchestratorMessage>,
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
                effort TEXT,
                status TEXT NOT NULL,
                previous_status TEXT,
                attention_since TEXT,
                last_summary TEXT,
                needs_from_user TEXT,
                pending_question_json TEXT,
                last_turn_source TEXT,
                last_cursor TEXT,
                generation INTEGER NOT NULL DEFAULT 0,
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
        // Idempotent migration for existing databases created before `session_name`,
        // `previous_status`, `attention_since`, `generation`, or `effort` existed.
        let (has_session_name, has_previous_status, has_attention_since, has_generation, has_effort) = {
            let mut stmt = conn.prepare("PRAGMA table_info(agents)")?;
            let cols = stmt.query_map([], |row| row.get::<_, String>(1))?;
            let mut found_session_name = false;
            let mut found_previous_status = false;
            let mut found_attention_since = false;
            let mut found_generation = false;
            let mut found_effort = false;
            for col in cols {
                match col?.as_str() {
                    "session_name" => found_session_name = true,
                    "previous_status" => found_previous_status = true,
                    "attention_since" => found_attention_since = true,
                    "generation" => found_generation = true,
                    "effort" => found_effort = true,
                    _ => {}
                }
            }
            (
                found_session_name,
                found_previous_status,
                found_attention_since,
                found_generation,
                found_effort,
            )
        };
        if !has_session_name {
            conn.execute("ALTER TABLE agents ADD COLUMN session_name TEXT", [])?;
        }
        if !has_previous_status {
            conn.execute("ALTER TABLE agents ADD COLUMN previous_status TEXT", [])?;
        }
        if !has_attention_since {
            conn.execute("ALTER TABLE agents ADD COLUMN attention_since TEXT", [])?;
        }
        if !has_generation {
            conn.execute(
                "ALTER TABLE agents ADD COLUMN generation INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        if !has_effort {
            conn.execute("ALTER TABLE agents ADD COLUMN effort TEXT", [])?;
        }

        // Idempotent migration: backfill `attention_since` from legacy `attention_queue`
        // (falling back to `agents.updated_at`) for waiting Agents, then drop the legacy table.
        let has_legacy_attention_queue: bool = conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'attention_queue'",
                [],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if has_legacy_attention_queue {
            conn.execute_batch(
                r#"
                UPDATE agents
                SET attention_since = COALESCE(
                    (
                        SELECT aq.created_at
                        FROM attention_queue aq
                        WHERE aq.agent_id = agents.id
                        LIMIT 1
                    ),
                    agents.attention_since,
                    agents.updated_at
                )
                WHERE status NOT IN ('running', 'archived')
                  AND (attention_since IS NULL OR TRIM(attention_since) = '');

                UPDATE agents
                SET attention_since = NULL
                WHERE status IN ('running', 'archived');

                DROP TABLE attention_queue;
                "#,
            )?;
        } else {
            conn.execute_batch(
                r#"
                UPDATE agents
                SET attention_since = updated_at
                WHERE status NOT IN ('running', 'archived')
                  AND (attention_since IS NULL OR TRIM(attention_since) = '');
                "#,
            )?;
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
        let encoded = EncodedAgent::from_agent(agent)?;
        let attention_since_case =
            attention_since_case_sql("excluded.status", "agents.", "excluded.updated_at");
        let sql = format!(
            r#"
            INSERT INTO agents (
                id, cli, name, adopted, pid, proc_start_time,
                kitty_socket, kitty_window_id, session_id, session_name, transcript_path,
                repo_path, worktree_path, branch_name, model, effort, status, previous_status,
                attention_since, last_summary, needs_from_user, pending_question_json,
                last_turn_source, last_cursor, created_at, updated_at
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6,
                ?7, ?8, ?9, ?10, ?11,
                ?12, ?13, ?14, ?15, ?16, ?17, ?18,
                ?19, ?20, ?21, ?22,
                ?23, ?24, ?25, ?26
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
                effort = excluded.effort,
                status = excluded.status,
                previous_status = excluded.previous_status,
                attention_since = {attention_since_case},
                last_summary = excluded.last_summary,
                needs_from_user = excluded.needs_from_user,
                pending_question_json = excluded.pending_question_json,
                last_turn_source = excluded.last_turn_source,
                last_cursor = excluded.last_cursor,
                updated_at = excluded.updated_at
            "#
        );
        conn.execute(
            &sql,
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
                encoded.transcript_path,
                encoded.repo_path,
                encoded.worktree_path,
                agent.branch_name,
                agent.model,
                agent.effort,
                agent.status.as_str(),
                agent.previous_status.map(|s| s.as_str()),
                encoded.initial_attention_since,
                agent.last_summary,
                agent.needs_from_user,
                encoded.pending_json,
                agent.last_turn_source.map(|s| s.as_str()),
                agent.last_cursor,
                agent.created_at,
                agent.updated_at,
            ],
        )
        .map(|_| ())
        .map_err(map_agent_write_error)
    }

    /// Atomically updates an existing agent only if its current persisted status is neither
    /// `archived` nor `interrupted`. Returns `Ok(true)` if the row was updated, or `Ok(false)`
    /// if the row is missing or already `archived`/`interrupted`.
    pub fn transition_live_agent(&self, agent: &Agent) -> Result<bool, StoreError> {
        self.update_agent_where(agent, "status NOT IN ('archived', 'interrupted')", false)
    }

    /// Atomically reattaches an `interrupted` agent only if its current persisted status is still
    /// `interrupted`, advancing its persisted `generation`. Returns `Ok(true)` if the row was
    /// updated, or `Ok(false)` if the row is missing or no longer `interrupted` (e.g.
    /// concurrently archived or already reattached).
    pub fn reattach_interrupted_agent(&self, agent: &Agent) -> Result<bool, StoreError> {
        self.update_agent_where(agent, "status = 'interrupted'", true)
    }

    fn update_agent_where(
        &self,
        agent: &Agent,
        status_predicate: &str,
        bump_generation: bool,
    ) -> Result<bool, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let encoded = EncodedAgent::from_agent(agent)?;
        let attention_since_case = attention_since_case_sql("?17", "", "?24");
        let generation_expr = if bump_generation {
            "generation = generation + 1,"
        } else {
            ""
        };
        let sql = format!(
            r#"
            UPDATE agents SET
                cli = ?2,
                name = ?3,
                adopted = ?4,
                pid = ?5,
                proc_start_time = ?6,
                kitty_socket = ?7,
                kitty_window_id = ?8,
                session_id = ?9,
                session_name = ?10,
                transcript_path = ?11,
                repo_path = ?12,
                worktree_path = ?13,
                branch_name = ?14,
                model = ?15,
                effort = ?16,
                status = ?17,
                previous_status = ?18,
                attention_since = {attention_since_case},
                last_summary = ?19,
                needs_from_user = ?20,
                pending_question_json = ?21,
                last_turn_source = ?22,
                last_cursor = ?23,
                {generation_expr}
                updated_at = ?24
            WHERE id = ?1
              AND {status_predicate}
            "#
        );
        conn.execute(
            &sql,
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
                encoded.transcript_path,
                encoded.repo_path,
                encoded.worktree_path,
                agent.branch_name,
                agent.model,
                agent.effort,
                agent.status.as_str(),
                agent.previous_status.map(|s| s.as_str()),
                agent.last_summary,
                agent.needs_from_user,
                encoded.pending_json,
                agent.last_turn_source.map(|s| s.as_str()),
                agent.last_cursor,
                agent.updated_at,
            ],
        )
        .map(|changed| changed > 0)
        .map_err(map_agent_write_error)
    }

    /// Returns the persisted monotonic turn `generation` for an Agent, if present.
    pub fn agent_generation(&self, agent_id: &str) -> Result<Option<u64>, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let val: Option<i64> = conn
            .query_row(
                "SELECT generation FROM agents WHERE id = ?1",
                params![agent_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(val.map(|v| v.max(0) as u64))
    }

    /// Records `source` on the live Agent currently matching `(cli, pid)`.
    /// Persisting on the Agent row avoids PID-keyed in-memory maps and survives PID promotion.
    pub fn record_turn_source_for_process(
        &self,
        cli: AgentCli,
        pid: u32,
        source: TurnSource,
        now: &str,
    ) -> Result<bool, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let changed = conn.execute(
            r#"
            UPDATE agents
            SET last_turn_source = ?3,
                updated_at = ?4
            WHERE cli = ?1
              AND pid = ?2
              AND status NOT IN ('archived', 'interrupted')
            "#,
            params![cli.as_str(), i64::from(pid), source.as_str(), now],
        )?;
        Ok(changed > 0)
    }

    /// Atomically marks a live Agent as `Running` for a new turn, clears any pending question
    /// and `attention_since`, optionally updates `last_turn_source`, and increments `generation`.
    /// Returns `Ok(Some(new_generation))` if a live row was updated.
    pub fn record_turn_started(
        &self,
        agent_id: &str,
        source: Option<TurnSource>,
        now: &str,
    ) -> Result<Option<u64>, StoreError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        let changed = tx.execute(
            r#"
            UPDATE agents
            SET status = 'running',
                pending_question_json = NULL,
                attention_since = NULL,
                last_turn_source = COALESCE(?2, last_turn_source),
                generation = generation + 1,
                updated_at = ?3
            WHERE id = ?1
              AND status NOT IN ('archived', 'interrupted')
            "#,
            params![agent_id, source.map(|s| s.as_str()), now],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        let generation: i64 = tx.query_row(
            "SELECT generation FROM agents WHERE id = ?1",
            params![agent_id],
            |row| row.get(0),
        )?;
        tx.commit()?;
        Ok(Some(generation.max(0) as u64))
    }

    /// Atomically records a `NeedsInput` transition and pending question on a live Agent,
    /// preserving `attention_since` when already `needs_input`, and returns the new `generation`.
    pub fn record_needs_input(
        &self,
        agent_id: &str,
        question: &PendingQuestion,
        now: &str,
    ) -> Result<Option<u64>, StoreError> {
        let pending_json = serde_json::to_string(question)?;
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        let attention_since_case = attention_since_case_sql("'needs_input'", "", "?3");
        let sql = format!(
            r#"
            UPDATE agents
            SET status = 'needs_input',
                pending_question_json = ?2,
                attention_since = {attention_since_case},
                generation = generation + 1,
                updated_at = ?3
            WHERE id = ?1
              AND status NOT IN ('archived', 'interrupted')
            "#
        );
        let changed = tx.execute(&sql, params![agent_id, pending_json, now])?;
        if changed == 0 {
            return Ok(None);
        }
        let generation: i64 = tx.query_row(
            "SELECT generation FROM agents WHERE id = ?1",
            params![agent_id],
            |row| row.get(0),
        )?;
        tx.commit()?;
        Ok(Some(generation.max(0) as u64))
    }

    /// Atomically clears a live Agent's pending question after the user answers it,
    /// transitions `NeedsInput` back to `Running`, optionally records a manual-answer
    /// `last_summary` when transitioning out of `NeedsInput`, and increments `generation`.
    pub fn record_question_answered_with_summary(
        &self,
        agent_id: &str,
        last_summary: Option<&str>,
        now: &str,
    ) -> Result<Option<u64>, StoreError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        let changed = tx.execute(
            r#"
            UPDATE agents
            SET pending_question_json = NULL,
                needs_from_user = NULL,
                last_summary = CASE WHEN status = 'needs_input' AND ?3 IS NOT NULL THEN ?3 ELSE last_summary END,
                status = CASE WHEN status = 'needs_input' THEN 'running' ELSE status END,
                attention_since = CASE WHEN status = 'needs_input' THEN NULL ELSE attention_since END,
                generation = generation + 1,
                updated_at = ?2
            WHERE id = ?1
              AND status NOT IN ('archived', 'interrupted')
            "#,
            params![agent_id, now, last_summary],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        let generation: i64 = tx.query_row(
            "SELECT generation FROM agents WHERE id = ?1",
            params![agent_id],
            |row| row.get(0),
        )?;
        tx.commit()?;
        Ok(Some(generation.max(0) as u64))
    }

    /// Atomically clears a live Agent's pending question after the user answers it,
    /// transitions `NeedsInput` back to `Running`, and increments `generation`.
    pub fn record_question_answered(
        &self,
        agent_id: &str,
        now: &str,
    ) -> Result<Option<u64>, StoreError> {
        self.record_question_answered_with_summary(agent_id, None, now)
    }

    /// Atomically records turn completion on a live Agent, defaulting `last_turn_source` to
    /// `Keyboard` if unset, updating `session_id` when supplied, incrementing `generation`,
    /// and returning `(new_generation, effective_turn_source)`.
    pub fn record_turn_completed(
        &self,
        agent_id: &str,
        status: AgentStatus,
        session_id: Option<&str>,
        now: &str,
    ) -> Result<Option<(u64, TurnSource)>, StoreError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        let attention_since_case = attention_since_case_sql("?2", "", "?4");
        let sql = format!(
            r#"
            UPDATE agents
            SET status = ?2,
                pending_question_json = NULL,
                session_id = COALESCE(?3, session_id),
                last_turn_source = COALESCE(last_turn_source, 'keyboard'),
                attention_since = {attention_since_case},
                generation = generation + 1,
                updated_at = ?4
            WHERE id = ?1
              AND status NOT IN ('archived', 'interrupted')
            "#
        );
        let changed = tx.execute(&sql, params![agent_id, status.as_str(), session_id, now])?;
        if changed == 0 {
            return Ok(None);
        }
        let (generation, src_raw): (i64, String) = tx.query_row(
            "SELECT generation, last_turn_source FROM agents WHERE id = ?1",
            params![agent_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let src = TurnSource::parse(&src_raw).ok_or(StoreError::InvalidEnum {
            column: "last_turn_source",
            value: src_raw,
        })?;
        tx.commit()?;
        Ok(Some((generation.max(0) as u64, src)))
    }

    /// Atomically applies an async turn summary ONLY if the Agent's persisted `generation`
    /// still equals `expected_generation` and its status is still eligible (neither `archived`,
    /// `interrupted`, nor `running`). Closes the check-then-act window after `await`.
    pub fn apply_agent_summary(
        &self,
        agent_id: &str,
        expected_generation: u64,
        status: Option<AgentStatus>,
        summary: &str,
        needs_from_user: Option<&str>,
        now: &str,
    ) -> Result<Option<Agent>, StoreError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        let next_status = status.map(|s| s.as_str());
        let attention_since_case =
            attention_since_case_sql("COALESCE(?3, status)", "", "?6");
        let sql = format!(
            r#"
            UPDATE agents
            SET status = COALESCE(?3, status),
                attention_since = {attention_since_case},
                last_summary = ?4,
                needs_from_user = ?5,
                updated_at = ?6
            WHERE id = ?1
              AND generation = ?2
              AND status NOT IN ('archived', 'interrupted', 'running')
            "#
        );
        let changed = tx.execute(
            &sql,
            params![
                agent_id,
                expected_generation as i64,
                next_status,
                summary,
                needs_from_user,
                now
            ],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        let updated = get_agent_with_conn(&tx, agent_id)?;
        tx.commit()?;
        Ok(updated)
    }

    /// Atomically records a voice-dispatched turn start (or skill dispatch) on a live Agent,
    /// optionally clearing `pending_question` and `needs_from_user`, and increments `generation`.
    pub fn record_dispatch_started(
        &self,
        agent_id: &str,
        clear_question: bool,
        now: &str,
    ) -> Result<Option<Agent>, StoreError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        let clear_sql = if clear_question {
            "pending_question_json = NULL, needs_from_user = NULL,"
        } else {
            ""
        };
        let sql = format!(
            r#"
            UPDATE agents
            SET status = 'running',
                last_turn_source = 'voice',
                attention_since = NULL,
                {clear_sql}
                generation = generation + 1,
                updated_at = ?2
            WHERE id = ?1
              AND status NOT IN ('archived', 'interrupted')
            "#
        );
        let changed = tx.execute(&sql, params![agent_id, now])?;
        if changed == 0 {
            return Ok(None);
        }
        let updated = get_agent_with_conn(&tx, agent_id)?;
        tx.commit()?;
        Ok(updated)
    }

    /// Atomically persists question-answer delivery progress on a live Agent, incrementing
    /// `generation` so any in-flight summary for the previous question state is discarded.
    pub fn apply_question_progress(
        &self,
        agent_id: &str,
        status: AgentStatus,
        pending_question: Option<&PendingQuestion>,
        needs_from_user: Option<&str>,
        now: &str,
    ) -> Result<Option<Agent>, StoreError> {
        let pending_json = pending_question.map(serde_json::to_string).transpose()?;
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        let attention_since_case = attention_since_case_sql("?2", "", "?5");
        let sql = format!(
            r#"
            UPDATE agents
            SET status = ?2,
                pending_question_json = ?3,
                needs_from_user = ?4,
                attention_since = {attention_since_case},
                last_turn_source = 'voice',
                generation = generation + 1,
                updated_at = ?5
            WHERE id = ?1
              AND status NOT IN ('archived', 'interrupted')
            "#
        );
        let changed = tx.execute(
            &sql,
            params![agent_id, status.as_str(), pending_json, needs_from_user, now],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        let updated = get_agent_with_conn(&tx, agent_id)?;
        tx.commit()?;
        Ok(updated)
    }

    /// Atomically updates a `NeedsInput` Agent's `pending_question` and `needs_from_user`
    /// after manual terminal navigation, preserving `attention_since` and `last_turn_source`,
    /// and incrementing `generation`.
    pub fn sync_manual_question_progress(
        &self,
        agent_id: &str,
        pending_question: &PendingQuestion,
        needs_from_user: Option<&str>,
        now: &str,
    ) -> Result<Option<Agent>, StoreError> {
        let pending_json = serde_json::to_string(pending_question)?;
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        let changed = tx.execute(
            r#"
            UPDATE agents
            SET pending_question_json = ?2,
                needs_from_user = ?3,
                generation = generation + 1,
                updated_at = ?4
            WHERE id = ?1
              AND status = 'needs_input'
            "#,
            params![agent_id, pending_json, needs_from_user, now],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        let updated = get_agent_with_conn(&tx, agent_id)?;
        tx.commit()?;
        Ok(updated)
    }

    /// Atomically updates an Agent's `branch_name` without overwriting concurrent lifecycle fields.
    pub fn update_agent_branch(
        &self,
        agent_id: &str,
        branch_name: &str,
        now: &str,
    ) -> Result<Option<Agent>, StoreError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        let changed = tx.execute(
            r#"
            UPDATE agents
            SET branch_name = ?2,
                updated_at = ?3
            WHERE id = ?1
            "#,
            params![agent_id, branch_name, now],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        let updated = get_agent_with_conn(&tx, agent_id)?;
        tx.commit()?;
        Ok(updated)
    }

    /// Atomically updates an Agent's `model` without overwriting concurrent lifecycle fields.
    pub fn update_agent_model(
        &self,
        agent_id: &str,
        model: &str,
        now: &str,
    ) -> Result<Option<Agent>, StoreError> {
        self.update_agent_model_and_effort(agent_id, Some(model), None, false, now)
    }

    /// Atomically updates an Agent's `model` and/or `effort` without overwriting concurrent
    /// lifecycle fields. When `clear_effort` is true and `effort` is `None`, clears `effort`
    /// to `NULL`.
    pub fn update_agent_model_and_effort(
        &self,
        agent_id: &str,
        model: Option<&str>,
        effort: Option<&str>,
        clear_effort: bool,
        now: &str,
    ) -> Result<Option<Agent>, StoreError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        let changed = match (model, effort, clear_effort) {
            (Some(m), Some(e), _) => tx.execute(
                "UPDATE agents SET model = ?2, effort = ?3, updated_at = ?4 WHERE id = ?1",
                params![agent_id, m, e, now],
            )?,
            (Some(m), None, true) => tx.execute(
                "UPDATE agents SET model = ?2, effort = NULL, updated_at = ?3 WHERE id = ?1",
                params![agent_id, m, now],
            )?,
            (Some(m), None, false) => tx.execute(
                "UPDATE agents SET model = ?2, updated_at = ?3 WHERE id = ?1",
                params![agent_id, m, now],
            )?,
            (None, Some(e), _) => tx.execute(
                "UPDATE agents SET effort = ?2, updated_at = ?3 WHERE id = ?1",
                params![agent_id, e, now],
            )?,
            (None, None, true) => tx.execute(
                "UPDATE agents SET effort = NULL, updated_at = ?2 WHERE id = ?1",
                params![agent_id, now],
            )?,
            (None, None, false) => tx.execute(
                "UPDATE agents SET updated_at = ?2 WHERE id = ?1",
                params![agent_id, now],
            )?,
        };
        if changed == 0 {
            return Ok(None);
        }
        let updated = get_agent_with_conn(&tx, agent_id)?;
        tx.commit()?;
        Ok(updated)
    }

    /// Atomically archives an Agent together with any live siblings sharing the same
    /// `(cli, kitty_socket, kitty_window_id)` surface, bumps `generation` on every archived
    /// row, and clears Focus if it pointed to the target or any archived sibling.
    pub fn archive_agent_with_siblings(
        &self,
        agent_id: &str,
        now: &str,
    ) -> Result<Option<ArchiveOutcome>, StoreError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        let Some(target) = get_agent_with_conn(&tx, agent_id)? else {
            return Ok(None);
        };
        if target.status == AgentStatus::Archived {
            return Ok(Some(ArchiveOutcome {
                agent: target,
                archived_sibling_ids: Vec::new(),
                already_archived: true,
            }));
        }

        tx.execute(
            r#"
            UPDATE agents
            SET status = 'archived',
                previous_status = NULL,
                attention_since = NULL,
                pending_question_json = NULL,
                generation = generation + 1,
                updated_at = ?2
            WHERE id = ?1
            "#,
            params![agent_id, now],
        )?;

        let mut archived_sibling_ids = Vec::new();
        if let (Some(sock), Some(wid)) = (&target.kitty_socket, target.kitty_window_id) {
            {
                let mut stmt = tx.prepare(
                    r#"
                    SELECT id
                    FROM agents
                    WHERE id != ?1
                      AND cli = ?2
                      AND kitty_socket = ?3
                      AND kitty_window_id = ?4
                      AND status NOT IN ('archived', 'interrupted')
                    "#,
                )?;
                let rows = stmt.query_map(
                    params![agent_id, target.cli.as_str(), sock, wid as i64],
                    |row| row.get::<_, String>(0),
                )?;
                for row in rows {
                    archived_sibling_ids.push(row?);
                }
            }
            for sib_id in &archived_sibling_ids {
                tx.execute(
                    r#"
                    UPDATE agents
                    SET status = 'archived',
                        previous_status = NULL,
                        attention_since = NULL,
                        pending_question_json = NULL,
                        generation = generation + 1,
                        updated_at = ?2
                    WHERE id = ?1
                    "#,
                    params![sib_id, now],
                )?;
            }
        }

        let focused: Option<String> = tx
            .query_row(
                "SELECT value FROM state WHERE key = ?1",
                params![FOCUS_KEY],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        if focused
            .as_deref()
            .is_some_and(|f| f == agent_id || archived_sibling_ids.iter().any(|s| s == f))
        {
            tx.execute(
                r#"
                INSERT INTO state (key, value) VALUES (?1, NULL)
                ON CONFLICT(key) DO UPDATE SET value = NULL
                "#,
                params![FOCUS_KEY],
            )?;
        }

        let archived_agent = get_agent_with_conn(&tx, agent_id)?
            .expect("target agent must exist after archive update");
        tx.commit()?;
        Ok(Some(ArchiveOutcome {
            agent: archived_agent,
            archived_sibling_ids,
            already_archived: false,
        }))
    }

    /// Atomically archives a live Agent only if its persisted handle still matches `expected`,
    /// bumping `generation` and clearing Focus if it pointed to this Agent.
    pub fn archive_agent_if_handle_matches(
        &self,
        agent_id: &str,
        expected: &LiveHandle,
        now: &str,
    ) -> Result<bool, StoreError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        let changed = tx.execute(
            r#"
            UPDATE agents
            SET status = 'archived',
                previous_status = NULL,
                attention_since = NULL,
                pending_question_json = NULL,
                generation = generation + 1,
                updated_at = ?5
            WHERE id = ?1
              AND status NOT IN ('archived', 'interrupted')
              AND pid = ?2
              AND proc_start_time IS ?3
              AND kitty_window_id IS ?4
            "#,
            params![
                agent_id,
                i64::from(expected.pid),
                expected.proc_start_time.map(|v| v as i64),
                expected.kitty_window_id.map(|v| v as i64),
                now,
            ],
        )?;
        if changed == 0 {
            return Ok(false);
        }
        clear_focus_if_matches(&tx, agent_id)?;
        tx.commit()?;
        Ok(true)
    }

    /// Atomically marks a live Agent as `Interrupted`, preserving `previous_status`, clearing
    /// terminal handles and pending question, and bumping `generation`.
    pub fn mark_interrupted(&self, agent_id: &str, now: &str) -> Result<bool, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let changed = conn.execute(
            r#"
            UPDATE agents
            SET previous_status = status,
                status = 'interrupted',
                attention_since = ?2,
                pending_question_json = NULL,
                kitty_socket = NULL,
                kitty_window_id = NULL,
                proc_start_time = NULL,
                generation = generation + 1,
                updated_at = ?2
            WHERE id = ?1
              AND status NOT IN ('archived', 'interrupted')
            "#,
            params![agent_id, now],
        )?;
        Ok(changed > 0)
    }

    /// Atomically marks a live Agent as `Interrupted` only if its persisted handle still
    /// matches `expected`, preventing stale async liveness verdicts from clobbering a
    /// concurrently promoted or reattached Agent.
    pub fn mark_interrupted_if_handle_matches(
        &self,
        agent_id: &str,
        expected: &LiveHandle,
        now: &str,
    ) -> Result<bool, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let changed = conn.execute(
            r#"
            UPDATE agents
            SET previous_status = status,
                status = 'interrupted',
                attention_since = ?5,
                pending_question_json = NULL,
                kitty_socket = NULL,
                kitty_window_id = NULL,
                proc_start_time = NULL,
                generation = generation + 1,
                updated_at = ?5
            WHERE id = ?1
              AND status NOT IN ('archived', 'interrupted')
              AND pid = ?2
              AND proc_start_time IS ?3
              AND kitty_window_id IS ?4
            "#,
            params![
                agent_id,
                i64::from(expected.pid),
                expected.proc_start_time.map(|v| v as i64),
                expected.kitty_window_id.map(|v| v as i64),
                now,
            ],
        )?;
        Ok(changed > 0)
    }

    /// Atomically restores an `Interrupted` Agent with a new live process/window handle,
    /// clears `previous_status`, `pending_question`, `needs_from_user`, and `attention_since`,
    /// bumps `generation`, and returns the updated row (or `Ok(None)` if no longer `Interrupted`).
    pub fn restore_interrupted_agent(
        &self,
        agent_id: &str,
        handle: &RestoreHandle,
        status: AgentStatus,
        now: &str,
    ) -> Result<Option<Agent>, StoreError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        let transcript_path = handle
            .transcript_path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned());
        let attention_since_case = attention_since_case_sql("?8", "", "?9");
        let sql = format!(
            r#"
            UPDATE agents
            SET pid = ?2,
                proc_start_time = ?3,
                kitty_socket = ?4,
                kitty_window_id = ?5,
                session_id = COALESCE(?6, session_id),
                transcript_path = COALESCE(?7, transcript_path),
                status = ?8,
                previous_status = NULL,
                attention_since = {attention_since_case},
                pending_question_json = NULL,
                needs_from_user = NULL,
                generation = generation + 1,
                updated_at = ?9
            WHERE id = ?1
              AND status = 'interrupted'
            "#
        );
        let changed = tx.execute(
            &sql,
            params![
                agent_id,
                i64::from(handle.pid),
                handle.proc_start_time.map(|v| v as i64),
                handle.kitty_socket,
                handle.kitty_window_id.map(|v| v as i64),
                handle.session_id,
                transcript_path,
                status.as_str(),
                now,
            ],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        let updated = get_agent_with_conn(&tx, agent_id)?;
        tx.commit()?;
        Ok(updated)
    }

    /// Canonical Agent resolver across daemon and tool crates.
    ///
    /// - When `query` is `None`, resolves the currently focused Agent.
    /// - When `query` is `Some(s)` and blank, returns [`StoreError::EmptyAgentIdentifier`].
    /// - Otherwise tries exact ID first, then applies `mode` precedence rules.
    pub fn resolve_agent(
        &self,
        query: Option<&str>,
        mode: ResolveMode,
    ) -> Result<Agent, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let Some(raw) = query else {
            let focused_id: Option<String> = conn
                .query_row(
                    "SELECT value FROM state WHERE key = ?1",
                    params![FOCUS_KEY],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            let target_id = focused_id
                .ok_or_else(|| StoreError::AgentNotFound("<focused>".to_string()))?;
            return get_agent_with_conn(&conn, &target_id)?
                .ok_or(StoreError::AgentNotFound(target_id));
        };
        let needle = raw.trim();
        if needle.is_empty() {
            return Err(StoreError::EmptyAgentIdentifier);
        }
        if let Some(exact) = get_agent_with_conn(&conn, needle)? {
            return Ok(exact);
        }

        let lower = needle.to_lowercase();
        let include_archived = mode != ResolveMode::LiveOnly;
        let agents = list_agents_with_conn(&conn, include_archived)?;

        match mode {
            ResolveMode::PreferInterrupted => {
                if let Some(found) = agents.iter().find(|a| {
                    a.status == AgentStatus::Interrupted && a.name.to_lowercase() == lower
                }) {
                    return Ok(found.clone());
                }
                agents
                    .into_iter()
                    .find(|a| a.name.to_lowercase() == lower)
                    .ok_or_else(|| StoreError::AgentNotFound(needle.to_string()))
            }
            ResolveMode::Default | ResolveMode::LiveOnly => {
                if let Some(found) = agents
                    .iter()
                    .find(|a| a.status != AgentStatus::Archived && a.name.to_lowercase() == lower)
                {
                    return Ok(found.clone());
                }
                let live_matches: Vec<&Agent> = agents
                    .iter()
                    .filter(|a| {
                        a.status != AgentStatus::Archived
                            && (a.id.to_lowercase().contains(&lower)
                                || a.name.to_lowercase().contains(&lower))
                    })
                    .collect();
                if live_matches.len() == 1 {
                    return Ok(live_matches[0].clone());
                }
                if live_matches.len() > 1 {
                    let matches = live_matches
                        .iter()
                        .map(|a| a.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    return Err(StoreError::AmbiguousAgent {
                        query: needle.to_string(),
                        matches,
                    });
                }
                if mode == ResolveMode::Default
                    && let Some(found) = agents.into_iter().find(|a| a.name.to_lowercase() == lower)
                {
                    return Ok(found);
                }
                Err(StoreError::AgentNotFound(needle.to_string()))
            }
        }
    }

    pub fn get_agent(&self, id: &str) -> Result<Option<Agent>, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        get_agent_with_conn(&conn, id)
    }

    pub fn list_agents(&self, include_archived: bool) -> Result<Vec<Agent>, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        list_agents_with_conn(&conn, include_archived)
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

    pub fn list_attention(&self) -> Result<Vec<AttentionItem>, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let agents = list_agents_with_conn(&conn, false)?;
        Ok(derive_attention_items(&agents))
    }

    /// Reads Focus, non-archived Agents, derived Attention Queue, and the most recent
    /// `message_limit` Orchestrator messages atomically under a single store lock.
    pub fn snapshot(&self, message_limit: usize) -> Result<StoreSnapshot, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let focused_agent_id: Option<String> = conn
            .query_row(
                "SELECT value FROM state WHERE key = ?1",
                params![FOCUS_KEY],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        let agents = list_agents_with_conn(&conn, false)?;
        let attention = derive_attention_items(&agents);
        let messages = if message_limit == 0 {
            Vec::new()
        } else {
            list_orchestrator_messages_with_conn(&conn, message_limit)?
        };
        Ok(StoreSnapshot {
            focused_agent_id,
            agents,
            attention,
            messages,
        })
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
        list_orchestrator_messages_with_conn(&conn, limit)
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

fn get_agent_with_conn(conn: &Connection, id: &str) -> Result<Option<Agent>, StoreError> {
    let mut stmt = conn.prepare(
        r#"
        SELECT
            id, cli, name, adopted, pid, proc_start_time,
            kitty_socket, kitty_window_id, session_id, session_name, transcript_path,
            repo_path, worktree_path, branch_name, model, effort, status, previous_status,
            attention_since, last_summary, needs_from_user, pending_question_json,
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

fn clear_focus_if_matches(conn: &Connection, agent_id: &str) -> Result<(), StoreError> {
    let focused: Option<String> = conn
        .query_row(
            "SELECT value FROM state WHERE key = ?1",
            params![FOCUS_KEY],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    if focused.as_deref() == Some(agent_id) {
        conn.execute(
            r#"
            INSERT INTO state (key, value) VALUES (?1, NULL)
            ON CONFLICT(key) DO UPDATE SET value = NULL
            "#,
            params![FOCUS_KEY],
        )?;
    }
    Ok(())
}

fn list_agents_with_conn(
    conn: &Connection,
    include_archived: bool,
) -> Result<Vec<Agent>, StoreError> {
    let where_clause = if include_archived {
        ""
    } else {
        "WHERE status != 'archived'"
    };
    let sql = format!(
        r#"
        SELECT
            id, cli, name, adopted, pid, proc_start_time,
            kitty_socket, kitty_window_id, session_id, session_name, transcript_path,
            repo_path, worktree_path, branch_name, model, effort, status, previous_status,
            attention_since, last_summary, needs_from_user, pending_question_json,
            last_turn_source, last_cursor, created_at, updated_at
        FROM agents
        {where_clause}
        ORDER BY created_at ASC, rowid ASC
        "#
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], row_to_agent)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row??);
    }
    Ok(out)
}

fn list_orchestrator_messages_with_conn(
    conn: &Connection,
    limit: usize,
) -> Result<Vec<OrchestratorMessage>, StoreError> {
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
    let effort: Option<String> = row.get(15)?;
    let status_raw: String = row.get(16)?;
    let previous_status_raw: Option<String> = row.get(17)?;
    let attention_since: Option<String> = row.get(18)?;
    let last_summary: Option<String> = row.get(19)?;
    let needs_from_user: Option<String> = row.get(20)?;
    let pending_json: Option<String> = row.get(21)?;
    let last_turn_source_raw: Option<String> = row.get(22)?;
    let last_cursor: Option<String> = row.get(23)?;
    let created_at: String = row.get(24)?;
    let updated_at: String = row.get(25)?;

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
            effort,
            status,
            previous_status,
            attention_since,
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

struct EncodedAgent<'a> {
    transcript_path: Option<String>,
    repo_path: String,
    worktree_path: Option<String>,
    initial_attention_since: Option<&'a str>,
    pending_json: Option<String>,
}

impl<'a> EncodedAgent<'a> {
    fn from_agent(agent: &'a Agent) -> Result<Self, StoreError> {
        let pending_json = agent
            .pending_question
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let initial_attention_since = if attention_reason_for_status(agent.status).is_some() {
            Some(
                agent
                    .attention_since
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&agent.updated_at),
            )
        } else {
            None
        };
        Ok(Self {
            transcript_path: agent
                .transcript_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            repo_path: agent.repo_path.to_string_lossy().into_owned(),
            worktree_path: agent
                .worktree_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            initial_attention_since,
            pending_json,
        })
    }
}

fn attention_since_case_sql(
    new_status: &str,
    existing_prefix: &str,
    new_updated_at: &str,
) -> String {
    format!(
        "CASE
            WHEN {new_status} IN ('running', 'archived') THEN NULL
            WHEN {existing_prefix}status = {new_status}
                 AND {existing_prefix}attention_since IS NOT NULL
                 AND TRIM({existing_prefix}attention_since) != ''
            THEN {existing_prefix}attention_since
            ELSE {new_updated_at}
        END"
    )
}

fn map_agent_write_error(err: rusqlite::Error) -> StoreError {
    match err {
        rusqlite::Error::SqliteFailure(sqlite_err, msg)
            if sqlite_err.extended_code.get() == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
                && msg
                    .as_deref()
                    .is_some_and(|m| m.contains("agents.cli") || m.contains("idx_agents_live_unique")) =>
        {
            StoreError::DuplicateLiveAgent
        }
        other => StoreError::Sqlite(other),
    }
}
