pub mod lifecycle;

pub use lifecycle::{
    BatchRestoreResult, CreateAgentParams, CreatedAgent, DEFAULT_AGENT_NAMES, RestoreAgentParams,
};

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub mod events;

pub use events::{EventProcessor, RuntimeEvent, build_summary_input, pending_question_text};

use chrono::Utc;
use hypersession_core::{
    Agent, AgentStatus, AppConfig, AttentionItem, BrowserBackend, BrowserCloseResult,
    BrowserError, BrowserFocusResult, BrowserHideResult, BrowserListResult, BrowserOpenRequest,
    BrowserOpenResult, ContextUsage, CtlRequest, CtlResponse, DaemonStatus, NoopBrowserBackend,
    OrchestratorMessage, OrchestratorRole, ProjectResolveError, PromptClarificationMode, Store,
    TurnSummarizer, VoiceState,
};
use hypersession_terminal::{
    AgentBackend, DiscoveredAgent, FocusTuiOutcome, GitError, TransportError, TuiFocusController,
    TuiWindowTarget, resolve_git_metadata,
};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use tracing::warn;
use uuid::Uuid;

pub mod dispatch;
mod identity;
pub mod questions;
mod voice_ui;

use voice_ui::VoiceUiState;

pub use dispatch::{CallSkillResult, DispatchResult, SkillSuggestion};
pub use hypersession_core::AgentContext;
pub use hypersession_terminal::should_refine_skill_prompt;

const LOG_HISTORY_LIMIT: usize = 50;
const EVENT_CHANNEL_CAPACITY: usize = 64;
pub const RECONCILE_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Debug, Error)]
pub enum DaemonError {
    #[error("another hypersession instance is already running on {0}")]
    AlreadyRunning(PathBuf),
    #[error("agent not found: {0}")]
    AgentNotFound(String),
    #[error("agent is not awaiting input: {0}")]
    AgentNotAwaitingInput(String),
    #[error("agent is interrupted and has no live session; restore '{0}' first")]
    AgentInterrupted(String),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("failed to connect to control socket {path}: {source}")]
    Connect {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("control socket I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("empty response from control socket")]
    EmptyResponse,
    #[error("invalid control protocol JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("store error: {0}")]
    Store(#[from] hypersession_core::StoreError),
    #[error("terminal transport error: {0}")]
    Transport(#[from] TransportError),
    #[error("project resolution error: {0}")]
    Project(#[from] ProjectResolveError),
    #[error("git error: {0}")]
    Git(#[from] GitError),
    #[error("browser error: {0}")]
    Browser(#[from] BrowserError),
}

pub use hypersession_core::StreamingMessage;

#[derive(Debug, Clone)]
pub struct RuntimeSnapshot {
    pub status: DaemonStatus,
    pub agents: Vec<Agent>,
    pub attention: Vec<AttentionItem>,
    pub messages: Vec<OrchestratorMessage>,
    pub streaming_messages: Vec<StreamingMessage>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    pub adopted: Vec<String>,
    pub updated: Vec<String>,
    pub archived: Vec<String>,
    pub interrupted: Vec<String>,
    pub reattached: Vec<String>,
}

pub type ShortcutSyncHook = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

pub struct DaemonRuntime {
    socket_path: PathBuf,
    project_roots: Vec<PathBuf>,
    store: Arc<Store>,
    backend: Arc<dyn AgentBackend>,
    browser: Mutex<Arc<dyn BrowserBackend>>,
    events: EventProcessor,
    event_tx: broadcast::Sender<RuntimeEvent>,
    voice_ui: Mutex<VoiceUiState>,
    prompt_clarification_mode: Mutex<PromptClarificationMode>,
    tui_window: Mutex<Option<TuiWindowTarget>>,
    tui_focus: Mutex<Option<Arc<TuiFocusController>>>,
    shortcut_sync: Mutex<Option<ShortcutSyncHook>>,
    revision_tx: watch::Sender<u64>,
    summarizer_forwarder: Option<JoinHandle<()>>,
}

impl Drop for DaemonRuntime {
    fn drop(&mut self) {
        if let Some(handle) = self.summarizer_forwarder.take() {
            handle.abort();
        }
    }
}

impl DaemonRuntime {
    pub fn with_backend(
        config: &AppConfig,
        store: Arc<Store>,
        backend: Arc<dyn AgentBackend>,
    ) -> Self {
        Self::with_backends(config, store, backend, Arc::new(NoopBrowserBackend))
    }

    pub fn with_backends(
        config: &AppConfig,
        store: Arc<Store>,
        backend: Arc<dyn AgentBackend>,
        browser: Arc<dyn BrowserBackend>,
    ) -> Self {
        let (revision_tx, _) = watch::channel(0u64);
        let (event_tx, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let summarizer = TurnSummarizer::from_config(config);
        let summarizer_forwarder = tokio::runtime::Handle::try_current().ok().map(|handle| {
            let mut sum_rx = summarizer.subscribe_state();
            let rev_tx = revision_tx.clone();
            handle.spawn(async move {
                while sum_rx.changed().await.is_ok() {
                    let _ = sum_rx.borrow_and_update();
                    rev_tx.send_modify(|r| *r += 1);
                }
            })
        });
        Self {
            socket_path: config.socket_path.clone(),
            project_roots: config.project_roots.clone(),
            store,
            backend,
            browser: Mutex::new(browser),
            events: EventProcessor::new(summarizer),
            event_tx,
            voice_ui: Mutex::new(VoiceUiState::new(config.voice_provider)),
            prompt_clarification_mode: Mutex::new(config.prompt_clarification_mode),
            tui_window: Mutex::new(None),
            tui_focus: Mutex::new(None),
            shortcut_sync: Mutex::new(None),
            revision_tx,
            summarizer_forwarder,
        }
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.revision_tx.subscribe()
    }

    pub fn store(&self) -> &Arc<Store> {
        &self.store
    }

    pub fn backend(&self) -> &Arc<dyn AgentBackend> {
        &self.backend
    }

    pub fn set_browser_backend(&self, browser: Arc<dyn BrowserBackend>) {
        *self.browser.lock().expect("browser mutex poisoned") = browser;
    }

    pub fn browser_backend(&self) -> Arc<dyn BrowserBackend> {
        self.browser
            .lock()
            .expect("browser mutex poisoned")
            .clone()
    }

    pub async fn browser_open_url(
        &self,
        request: &BrowserOpenRequest,
    ) -> Result<BrowserOpenResult, BrowserError> {
        let browser = self.browser_backend();
        browser.open_url(request).await
    }

    pub async fn browser_list_tabs(&self) -> Result<BrowserListResult, BrowserError> {
        let browser = self.browser_backend();
        browser.list_tabs().await
    }

    pub async fn browser_focus_tab(&self, tab_id: i64) -> Result<BrowserFocusResult, BrowserError> {
        let browser = self.browser_backend();
        browser.focus_tab(tab_id).await
    }

    pub async fn browser_close_tab(&self, tab_id: i64) -> Result<BrowserCloseResult, BrowserError> {
        let browser = self.browser_backend();
        browser.close_tab(tab_id).await
    }

    pub async fn browser_hide(&self) -> Result<BrowserHideResult, BrowserError> {
        let browser = self.browser_backend();
        browser.hide().await
    }

    pub(crate) async fn hide_browser_best_effort(&self) {
        let browser = self.browser_backend();
        if let Err(err) = browser.hide().await {
            warn!(%err, "failed to hide browser on Focus transition");
        }
    }

    /// Registers the Kitty window hosting the TUI (or `None` in `--headless` mode).
    pub fn set_tui_window(&self, target: Option<TuiWindowTarget>) {
        *self.tui_window.lock().expect("tui_window mutex poisoned") = target;
    }

    /// Registers the desktop TUI focus controller (or `None` in `--headless` mode).
    pub fn set_tui_focus_controller(&self, controller: Option<Arc<TuiFocusController>>) {
        *self.tui_focus.lock().expect("tui_focus mutex poisoned") = controller;
    }

    /// Registers a callback invoked when `tui_focus_shortcut` changes in Settings.
    pub fn set_shortcut_sync(&self, hook: ShortcutSyncHook) {
        *self
            .shortcut_sync
            .lock()
            .expect("shortcut_sync mutex poisoned") = Some(hook);
    }

    /// Runs the registered shortcut-sync callback, if any (no-op when unset).
    pub fn sync_tui_focus_shortcut(&self, shortcut: &str) -> Result<(), String> {
        let hook = self
            .shortcut_sync
            .lock()
            .expect("shortcut_sync mutex poisoned")
            .clone();
        match hook {
            Some(cb) => cb(shortcut),
            None => Ok(()),
        }
    }

    /// Refocuses the Kitty tab/window hosting the Hypersession TUI, or toggles back
    /// to the remembered previous window when already focused on the TUI.
    pub async fn focus_tui(&self) -> Result<FocusTuiOutcome, DaemonError> {
        let target = self
            .tui_window
            .lock()
            .expect("tui_window mutex poisoned")
            .clone()
            .ok_or_else(|| {
                DaemonError::InvalidInput(
                    "hypersession is running in headless mode (no TUI window)".to_string(),
                )
            })?;
        let controller = self
            .tui_focus
            .lock()
            .expect("tui_focus mutex poisoned")
            .clone()
            .ok_or_else(|| {
                DaemonError::InvalidInput(
                    "hypersession is running in headless mode (no TUI focus controller)"
                        .to_string(),
                )
            })?;
        let outcome = controller.focus_tui(&target, std::process::id()).await?;
        Ok(outcome)
    }

    /// Clears any remembered previous `focus-tui` target (for example when the TUI loses focus).
    pub fn clear_previous_focus_target(&self) {
        let controller = self
            .tui_focus
            .lock()
            .expect("tui_focus mutex poisoned")
            .clone();
        if let Some(controller) = controller {
            controller.clear_previous_focus_target();
        }
    }

    pub fn summarizer(&self) -> &TurnSummarizer {
        self.events.summarizer()
    }

    pub fn prompt_clarification_mode(&self) -> PromptClarificationMode {
        *self
            .prompt_clarification_mode
            .lock()
            .expect("prompt_clarification_mode mutex poisoned")
    }

    /// Updates the live prompt clarification mode without emitting a revision notification.
    pub fn set_prompt_clarification_mode(&self, mode: PromptClarificationMode) {
        *self
            .prompt_clarification_mode
            .lock()
            .expect("prompt_clarification_mode mutex poisoned") = mode;
    }

    /// Applies updated configuration values to the live `TurnSummarizer` and
    /// prompt clarification mode, then notifies subscribers so attached
    /// orchestrators refresh settings immediately.
    pub fn apply_settings_config(&self, config: &AppConfig) {
        self.set_prompt_clarification_mode(config.prompt_clarification_mode);
        self.events.summarizer().apply_config(config);
        self.notify_changed();
    }

    /// Reads `project_roots` live from SQLite, falling back to the startup config
    /// when the `project_roots` row is not yet present in the `settings` table.
    pub fn project_roots(&self) -> Vec<PathBuf> {
        match self.store.load_project_roots() {
            Ok(Some(roots)) => roots,
            Ok(None) => self.project_roots.clone(),
            Err(err) => {
                warn!(%err, "failed to load project_roots from SQLite; using startup fallback");
                self.project_roots.clone()
            }
        }
    }

    pub fn set_voice_state(&self, voice_state: VoiceState) {
        if self
            .voice_ui
            .lock()
            .expect("voice_ui mutex poisoned")
            .set_voice_state(voice_state)
        {
            self.notify_changed();
        }
    }

    pub fn set_aec_enabled(&self, enabled: bool) {
        if self
            .voice_ui
            .lock()
            .expect("voice_ui mutex poisoned")
            .set_aec_enabled(enabled)
        {
            self.notify_changed();
        }
    }

    pub fn record_orchestrator_message(&self, msg: &OrchestratorMessage) -> Result<(), DaemonError> {
        self.store.append_orchestrator_message(msg)?;
        self.notify_changed();
        Ok(())
    }

    pub fn begin_streaming_message(&self, role: OrchestratorRole, item_id: Option<&str>) {
        if self
            .voice_ui
            .lock()
            .expect("voice_ui mutex poisoned")
            .begin_streaming_message(role, item_id)
        {
            self.notify_changed();
        }
    }

    pub fn append_streaming_delta(
        &self,
        role: OrchestratorRole,
        item_id: Option<&str>,
        delta: &str,
    ) {
        if self
            .voice_ui
            .lock()
            .expect("voice_ui mutex poisoned")
            .append_streaming_delta(role, item_id, delta)
        {
            self.notify_changed();
        }
    }

    pub fn finish_streaming_message(&self, role: OrchestratorRole, item_id: Option<&str>) {
        self.voice_ui
            .lock()
            .expect("voice_ui mutex poisoned")
            .finish_streaming_message(role, item_id);
        self.notify_changed();
    }

    pub fn clear_streaming_message(&self, role: OrchestratorRole) {
        if self
            .voice_ui
            .lock()
            .expect("voice_ui mutex poisoned")
            .clear_streaming_message(role)
        {
            self.notify_changed();
        }
    }

    pub fn clear_empty_streaming_message(&self, role: OrchestratorRole) {
        if self
            .voice_ui
            .lock()
            .expect("voice_ui mutex poisoned")
            .clear_empty_streaming_message(role)
        {
            self.notify_changed();
        }
    }

    pub fn clear_all_streaming_messages(&self) {
        if self
            .voice_ui
            .lock()
            .expect("voice_ui mutex poisoned")
            .clear_all_streaming_messages()
        {
            self.notify_changed();
        }
    }

    fn notify_changed(&self) {
        self.revision_tx.send_modify(|rev| *rev += 1);
    }

    /// Unified async control dispatcher for every `CtlRequest` variant.
    ///
    /// Used identically by both the Unix control socket server and
    /// `OrchestratorController` (`RuntimeFrontend`).
    pub async fn execute_ctl(&self, req: CtlRequest) -> CtlResponse {
        match req {
            CtlRequest::FocusTui => match self.focus_tui().await {
                Ok(outcome) => CtlResponse::Ok {
                    message: Some(outcome.as_str().to_string()),
                    status: Some(self.status()),
                    stopped_agents: None,
                    restored_agents: None,
                    failed_restores: None,
                },
                Err(err) => CtlResponse::Err {
                    error: format!("focus_tui error: {err}"),
                },
            },
            CtlRequest::ListStopped => match self.list_stopped_agents() {
                Ok(stopped) => CtlResponse::Ok {
                    message: Some(format!("{} stopped agent(s)", stopped.len())),
                    status: Some(self.status()),
                    stopped_agents: Some(stopped),
                    restored_agents: None,
                    failed_restores: None,
                },
                Err(err) => CtlResponse::Err {
                    error: format!("list_stopped error: {err}"),
                },
            },
            CtlRequest::Restore {
                agent,
                all,
                resume_turn,
                prompt,
                focus,
            } => {
                if all {
                    if agent.as_deref().is_some_and(|a| !a.trim().is_empty()) {
                        CtlResponse::Err {
                            error: "restore error: cannot combine 'all' with a specific 'agent'"
                                .to_string(),
                        }
                    } else {
                        match self
                            .restore_all_interrupted(resume_turn, prompt.as_deref())
                            .await
                        {
                            Ok(batch) => {
                                let message = if batch.failed.is_empty() {
                                    format!("restored {} agent(s)", batch.restored.len())
                                } else {
                                    format!(
                                        "restored {} agent(s), {} failed",
                                        batch.restored.len(),
                                        batch.failed.len()
                                    )
                                };
                                let failed = if batch.failed.is_empty() {
                                    None
                                } else {
                                    Some(batch.failed)
                                };
                                CtlResponse::Ok {
                                    message: Some(message),
                                    status: Some(self.status()),
                                    stopped_agents: None,
                                    restored_agents: Some(batch.restored),
                                    failed_restores: failed,
                                }
                            }
                            Err(err) => CtlResponse::Err {
                                error: format!("restore error: {err}"),
                            },
                        }
                    }
                } else {
                    match self
                        .restore_agent(RestoreAgentParams {
                            agent,
                            resume_turn,
                            prompt,
                            focus: focus.unwrap_or(true),
                        })
                        .await
                    {
                        Ok(restored) => CtlResponse::Ok {
                            message: Some(format!("restored '{}'", restored.name)),
                            status: Some(self.status()),
                            stopped_agents: None,
                            restored_agents: Some(vec![restored]),
                            failed_restores: None,
                        },
                        Err(err) => CtlResponse::Err {
                            error: format!("restore error: {err}"),
                        },
                    }
                }
            }
            CtlRequest::AgentEvent { event } => match self.process_agent_event(event).await {
                Ok(_) => CtlResponse::Ok {
                    message: Some("agent_event_processed".to_string()),
                    status: Some(self.status()),
                    stopped_agents: None,
                    restored_agents: None,
                    failed_restores: None,
                },
                Err(err) => CtlResponse::Err {
                    error: format!("agent_event error: {err}"),
                },
            },
            other => {
                let (changed, message) = self
                    .voice_ui
                    .lock()
                    .expect("voice_ui mutex poisoned")
                    .apply_ctl(&other)
                    .expect("all non-voice CtlRequest variants handled above");
                if changed {
                    self.notify_changed();
                }
                CtlResponse::Ok {
                    message,
                    status: Some(self.status()),
                    stopped_agents: None,
                    restored_agents: None,
                    failed_restores: None,
                }
            }
        }
    }

    /// Reconciles discovered live Agents and backend liveness against SQLite:
    /// - adopts newly discovered live Agents
    /// - updates handle metadata for existing live Agents
    /// - transitions unexpectedly stopped live Agents to `Interrupted` (preserving `previous_status`)
    /// - archives cleanly exited live Agents directly
    /// - reattaches `Interrupted` Agents in place when relaunched with the same `(cli, session_id)`
    /// - NEVER alters Orchestrator Focus when external window focus changes manually
    pub async fn reconcile_agents(&self) -> Result<ReconcileReport, DaemonError> {
        let existing: Vec<Agent> = self
            .store
            .list_agents(false)?
            .into_iter()
            .filter(|w| w.status.is_live())
            .collect();
        let pre_liveness_handles: std::collections::HashMap<String, hypersession_core::LiveHandle> =
            existing
                .iter()
                .map(|w| (w.id.clone(), hypersession_core::LiveHandle::from_agent(w)))
                .collect();
        let liveness = self.backend.discover_for_reconcile(&existing).await?;
        let now = Utc::now().to_rfc3339();
        let mut report = ReconcileReport::default();

        // Re-read fresh state after the async discovery call so concurrent mutations
        // (e.g. `archive_agent`, `create_agent`, `Registered`, `TurnCompleted`) are preserved.
        let fresh_all = self.store.list_agents(true)?;
        let (mut fresh_existing, mut fresh_interrupted, fresh_archived) =
            identity::partition_agents_by_lifecycle(fresh_all);
        let mut matched_live_ids = std::collections::HashSet::new();

        // Adopt, reattach, or update discovered agents.
        for item in &liveness.discovered {
            let id = identity::AgentIdentity::from_discovered(item);
            if let Some(idx) = identity::find_matching_live_idx(&fresh_existing, &id) {
                matched_live_ids.insert(fresh_existing[idx].id.clone());
                let mut next = fresh_existing[idx].clone();
                let mut dirty =
                    identity::promote_live_identity(&mut next, item.pid, item.proc_start_time);
                if next.kitty_socket != item.kitty_socket {
                    next.kitty_socket = item.kitty_socket.clone();
                    dirty = true;
                }
                if next.kitty_window_id != item.kitty_window_id {
                    next.kitty_window_id = item.kitty_window_id;
                    dirty = true;
                }
                if item.session_id.is_some() && next.session_id != item.session_id {
                    next.session_id = item.session_id.clone();
                    dirty = true;
                }
                if item.session_name.is_some() && next.session_name != item.session_name {
                    next.session_name = item.session_name.clone();
                    dirty = true;
                }
                if item.model.is_some() && next.model != item.model {
                    next.model = item.model.clone();
                    dirty = true;
                }
                if item.effort.is_some() && next.effort != item.effort {
                    next.effort = item.effort.clone();
                    dirty = true;
                }
                if next.name != item.name && next.adopted {
                    next.name = item.name.clone();
                    dirty = true;
                }
                if next.status != item.status && next.status != AgentStatus::Archived {
                    let preserve_waiting = (item.status == AgentStatus::Idle
                        && matches!(
                            next.status,
                            AgentStatus::Completed | AgentStatus::Failed | AgentStatus::NeedsInput
                        ))
                        || (item.status == AgentStatus::Completed
                            && matches!(next.status, AgentStatus::Failed | AgentStatus::NeedsInput));
                    if !preserve_waiting {
                        next.status = item.status;
                        if item.status == AgentStatus::Running {
                            next.pending_question = None;
                            next.needs_from_user = None;
                        }
                        dirty = true;
                    }
                }

                if dirty {
                    next.updated_at = now.clone();
                    if self.store.transition_live_agent(&next)? {
                        fresh_existing[idx] = next.clone();
                        report.updated.push(next.id);
                    }
                }
            } else if let Some(idx) = find_matching_interrupted_agent(&fresh_interrupted, item) {
                let mut next = fresh_interrupted.remove(idx);
                next.pid = item.pid;
                next.proc_start_time = item.proc_start_time;
                next.kitty_socket = item.kitty_socket.clone();
                next.kitty_window_id = item.kitty_window_id;
                if item.session_name.is_some() {
                    next.session_name = item.session_name.clone();
                }
                if item.model.is_some() {
                    next.model = item.model.clone();
                }
                if item.effort.is_some() {
                    next.effort = item.effort.clone();
                }
                if next.adopted {
                    next.name = item.name.clone();
                }
                next.status = item.status;
                next.previous_status = None;
                next.pending_question = None;
                next.updated_at = now.clone();
                if !self.store.reattach_interrupted_agent(&next)? {
                    continue;
                }
                matched_live_ids.insert(next.id.clone());
                fresh_existing.push(next.clone());
                report.reattached.push(next.id);
            } else if identity::matches_archived(&fresh_archived, &id) {
                continue;
            } else {
                let id = format!("{}-{}", item.cli.as_str(), Uuid::new_v4().simple());
                let (repo_path, worktree_path, branch_name) = match resolve_git_metadata(&item.cwd) {
                    Some(meta) => (meta.repo_path, meta.worktree_path, meta.branch_name),
                    None => (item.cwd.clone(), None, None),
                };
                let agent = Agent {
                    id: id.clone(),
                    cli: item.cli,
                    name: item.name.clone(),
                    adopted: true,
                    pid: item.pid,
                    proc_start_time: item.proc_start_time,
                    kitty_socket: item.kitty_socket.clone(),
                    kitty_window_id: item.kitty_window_id,
                    session_id: item.session_id.clone(),
                    session_name: item.session_name.clone(),
                    transcript_path: None,
                    repo_path,
                    worktree_path,
                    branch_name,
                    model: item.model.clone(),
                    effort: item.effort.clone(),
                    status: item.status,
                    previous_status: None,
                    attention_since: None,
                    last_summary: None,
                    needs_from_user: None,
                    pending_question: None,
                    last_turn_source: None,
                    last_cursor: None,
                    created_at: now.clone(),
                    updated_at: now.clone(),
                };
                self.store.upsert_agent(&agent)?;
                matched_live_ids.insert(id.clone());
                fresh_existing.push(agent);
                report.adopted.push(id);
            }
        }

        // Sync manually navigated or dismissed pending questions for live NeedsInput agents.
        for agent in fresh_existing.iter().cloned() {
            if agent.status != AgentStatus::NeedsInput {
                continue;
            }
            let Some(mut pq) = agent.pending_question.clone() else {
                continue;
            };
            match self
                .backend
                .inspect_pending_question_screen(&agent, &pq)
                .await
            {
                Some(hypersession_terminal::ScreenQuestionState::ShowingItem(idx))
                    if idx != pq.current_index =>
                {
                    pq.sync_to_index(idx);
                    let needs = pq.current_item().map(|it| {
                        format!(
                            "Question {}/{}: {}",
                            pq.current_index + 1,
                            pq.total_questions(),
                            it.question
                        )
                    });
                    if self
                        .store
                        .sync_manual_question_progress(&agent.id, &pq, needs.as_deref(), &now)?
                        .is_some()
                    {
                        report.updated.push(agent.id);
                    }
                }
                Some(hypersession_terminal::ScreenQuestionState::ShowingSubmitConfirmation) => {
                    let needs =
                        Some("Review and submit answers (confirm in terminal or reply to submit)");
                    if agent.needs_from_user.as_deref() != needs
                        && self
                            .store
                            .sync_manual_question_progress(&agent.id, &pq, needs, &now)?
                            .is_some()
                    {
                        report.updated.push(agent.id);
                    }
                }
                Some(hypersession_terminal::ScreenQuestionState::Dismissed) => {
                    let past_grace = chrono::DateTime::parse_from_rfc3339(&pq.created_at)
                        .map(|ts| {
                            Utc::now().signed_duration_since(ts.with_timezone(&Utc))
                                >= chrono::Duration::seconds(3)
                        })
                        .unwrap_or(false);
                    if past_grace {
                        let manual_summary =
                            self.format_manual_question_answer_summary(&agent, None).await;
                        if self
                            .store
                            .record_question_answered_with_summary(
                                &agent.id,
                                manual_summary.as_deref(),
                                &now,
                            )?
                            .is_some()
                        {
                            report.updated.push(agent.id);
                        }
                    }
                }
                _ => {}
            }
        }

        // Archive cleanly exited agents and mark unexpected stops as Interrupted.
        let clean_set: std::collections::HashSet<&str> = liveness
            .cleanly_exited_agent_ids
            .iter()
            .map(String::as_str)
            .collect();
        let dead_set: std::collections::HashSet<&str> = liveness
            .dead_agent_ids
            .iter()
            .map(String::as_str)
            .collect();
        for current in &existing {
            if matched_live_ids.contains(&current.id) {
                continue;
            }
            let is_clean = clean_set.contains(current.id.as_str());
            let is_dead = dead_set.contains(current.id.as_str());
            if !is_clean && !is_dead {
                continue;
            }
            let Some(expected_handle) = pre_liveness_handles.get(&current.id) else {
                continue;
            };
            if is_clean {
                if self
                    .store
                    .archive_agent_if_handle_matches(&current.id, expected_handle, &now)?
                {
                    report.archived.push(current.id.clone());
                }
            } else if self
                .store
                .mark_interrupted_if_handle_matches(&current.id, expected_handle, &now)?
            {
                report.interrupted.push(current.id.clone());
            }
        }

        if !report.adopted.is_empty()
            || !report.updated.is_empty()
            || !report.archived.is_empty()
            || !report.interrupted.is_empty()
            || !report.reattached.is_empty()
        {
            self.notify_changed();
        }

        Ok(report)
    }

    /// Logical Focus shift:
    /// updates Focus in SQLite, keeps the Agent in the Attention Queue until it
    /// transitions to `Running` or `Archived`, notifies subscribers, and delegates
    /// optional visual presentation to the backend (skipped for `Interrupted` Agents
    /// that have no live Kitty window).
    pub async fn switch_focus(&self, agent_id: &str) -> Result<Agent, DaemonError> {
        let agent = self
            .store
            .get_agent(agent_id)?
            .ok_or_else(|| DaemonError::AgentNotFound(agent_id.to_string()))?;

        self.store.set_focus(Some(&agent.id))?;
        self.notify_changed();
        self.hide_browser_best_effort().await;

        if agent.status != AgentStatus::Interrupted {
            self.backend.present_agent(&agent).await?;
        }

        Ok(agent)
    }

    /// Visual-only presentation: switches the terminal view to the target Agent
    /// without modifying logical Focus, the Attention Queue, or notifying subscribers.
    pub async fn present_agent_visual(&self, agent_id: &str) -> Result<Agent, DaemonError> {
        let agent = self
            .store
            .get_agent(agent_id)?
            .ok_or_else(|| DaemonError::AgentNotFound(agent_id.to_string()))?;

        self.backend.present_agent(&agent).await?;

        Ok(agent)
    }

    pub fn spawn_reconcile_loop(self: &Arc<Self>, interval: Duration) -> ReconcileHandle {
        let runtime = Arc::clone(self);
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let task = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    _ = ticker.tick() => {
                        if let Err(err) = runtime.reconcile_agents().await {
                            warn!(%err, "agent reconciliation tick failed");
                        }
                    }
                }
            }
        });
        ReconcileHandle {
            shutdown_tx: Some(shutdown_tx),
            task: Some(task),
        }
    }

    pub fn set_context_usage(&self, usage: Option<ContextUsage>) {
        if self
            .voice_ui
            .lock()
            .expect("voice_ui mutex poisoned")
            .set_context_usage(usage)
        {
            self.notify_changed();
        }
    }

    pub fn status(&self) -> DaemonStatus {
        let snap = self.store.snapshot(0).ok();
        let (focused_agent_id, agent_count, attention_count) = match snap {
            Some(s) => (s.focused_agent_id, s.agents.len(), s.attention.len()),
            None => (None, 0, 0),
        };
        self.voice_ui
            .lock()
            .expect("voice_ui mutex poisoned")
            .build_status(
                &self.socket_path,
                self.events.summarizer().state(),
                focused_agent_id,
                agent_count,
                attention_count,
            )
    }

    pub fn snapshot(&self) -> RuntimeSnapshot {
        let store_snap = self.store.snapshot(LOG_HISTORY_LIMIT).ok();
        let (focused_agent_id, agents, attention, messages) = match store_snap {
            Some(s) => (s.focused_agent_id, s.agents, s.attention, s.messages),
            None => (None, Vec::new(), Vec::new(), Vec::new()),
        };
        let (status, streaming_messages) = {
            let ui = self.voice_ui.lock().expect("voice_ui mutex poisoned");
            (
                ui.build_status(
                    &self.socket_path,
                    self.events.summarizer().state(),
                    focused_agent_id,
                    agents.len(),
                    attention.len(),
                ),
                ui.streaming_messages(),
            )
        };
        RuntimeSnapshot {
            status,
            agents,
            attention,
            messages,
            streaming_messages,
        }
    }
}

fn find_matching_interrupted_agent(
    interrupted: &[Agent],
    discovered: &DiscoveredAgent,
) -> Option<usize> {
    let session_id = discovered
        .session_id
        .as_deref()
        .filter(|s| !s.is_empty())?;
    interrupted.iter().position(|w| {
        w.cli == discovered.cli && w.session_id.as_deref() == Some(session_id)
    })
}

pub struct ReconcileHandle {
    shutdown_tx: Option<watch::Sender<bool>>,
    task: Option<JoinHandle<()>>,
}

impl ReconcileHandle {
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for ReconcileHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
    }
}

pub struct CtlServerHandle {
    socket_path: PathBuf,
    shutdown_tx: Option<watch::Sender<bool>>,
    task: Option<JoinHandle<()>>,
    unlinked: bool,
}

impl CtlServerHandle {
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
        self.cleanup_socket();
    }

    fn cleanup_socket(&mut self) {
        if !self.unlinked {
            if let Err(err) = std::fs::remove_file(&self.socket_path)
                && err.kind() != ErrorKind::NotFound
            {
                warn!(path = %self.socket_path.display(), %err, "failed to unlink control socket");
            }
            self.unlinked = true;
        }
    }
}

impl Drop for CtlServerHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        self.cleanup_socket();
    }
}

/// Binds the Unix control socket after checking for a live instance and
/// automatically unlinking any stale socket file on `ConnectionRefused`.
pub async fn start_ctl_server(
    socket_path: PathBuf,
    runtime: Arc<DaemonRuntime>,
) -> Result<CtlServerHandle, DaemonError> {
    if let Some(parent) = socket_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|source| DaemonError::Io {
            path: socket_path.clone(),
            source,
        })?;
    }

    if socket_path.exists() {
        match UnixStream::connect(&socket_path).await {
            Ok(_stream) => return Err(DaemonError::AlreadyRunning(socket_path)),
            Err(err)
                if err.kind() == ErrorKind::ConnectionRefused
                    || err.kind() == ErrorKind::NotFound =>
            {
                if let Err(rm_err) = std::fs::remove_file(&socket_path)
                    && rm_err.kind() != ErrorKind::NotFound
                {
                    return Err(DaemonError::Io {
                        path: socket_path,
                        source: rm_err,
                    });
                }
            }
            Err(source) => {
                return Err(DaemonError::Connect {
                    path: socket_path,
                    source,
                });
            }
        }
    }

    let listener = UnixListener::bind(&socket_path).map_err(|source| DaemonError::Io {
        path: socket_path.clone(),
        source,
    })?;

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                accept_res = listener.accept() => {
                    match accept_res {
                        Ok((stream, _addr)) => {
                            let rt = runtime.clone();
                            tokio::spawn(async move {
                                if let Err(err) = handle_connection(stream, rt).await {
                                    warn!(%err, "control socket client error");
                                }
                            });
                        }
                        Err(err) => {
                            warn!(%err, "control socket accept error");
                        }
                    }
                }
            }
        }
    });

    Ok(CtlServerHandle {
        socket_path,
        shutdown_tx: Some(shutdown_tx),
        task: Some(task),
        unlinked: false,
    })
}

async fn handle_connection(
    stream: UnixStream,
    runtime: Arc<DaemonRuntime>,
) -> Result<(), DaemonError> {
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();

    while let Some(line) = lines.next_line().await.map_err(|source| DaemonError::Io {
        path: runtime.socket_path.clone(),
        source,
    })? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<CtlRequest>(trimmed) {
            Ok(req) => runtime.execute_ctl(req).await,
            Err(err) => CtlResponse::Err {
                error: format!("invalid request: {err}"),
            },
        };
        let mut encoded = serde_json::to_string(&response)?;
        encoded.push('\n');
        writer
            .write_all(encoded.as_bytes())
            .await
            .map_err(|source| DaemonError::Io {
                path: runtime.socket_path.clone(),
                source,
            })?;
        writer.flush().await.map_err(|source| DaemonError::Io {
            path: runtime.socket_path.clone(),
            source,
        })?;
    }

    Ok(())
}

/// Sends a single NDJSON `CtlRequest` over the Unix control socket and reads the response line.
pub async fn send_ctl_request(
    socket_path: &Path,
    request: &CtlRequest,
) -> Result<CtlResponse, DaemonError> {
    let stream = UnixStream::connect(socket_path)
        .await
        .map_err(|source| DaemonError::Connect {
            path: socket_path.to_path_buf(),
            source,
        })?;

    let (reader, mut writer) = stream.into_split();
    let mut encoded = serde_json::to_string(request)?;
    encoded.push('\n');
    writer
        .write_all(encoded.as_bytes())
        .await
        .map_err(|source| DaemonError::Io {
            path: socket_path.to_path_buf(),
            source,
        })?;
    writer.flush().await.map_err(|source| DaemonError::Io {
        path: socket_path.to_path_buf(),
        source,
    })?;
    drop(writer);

    let mut line = String::new();
    let n = BufReader::new(reader)
        .read_line(&mut line)
        .await
        .map_err(|source| DaemonError::Io {
            path: socket_path.to_path_buf(),
            source,
        })?;
    if n == 0 {
        return Err(DaemonError::EmptyResponse);
    }
    Ok(serde_json::from_str(line.trim())?)
}
