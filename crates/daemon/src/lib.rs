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
    AppConfig, AttentionItem, ContextUsage, CtlRequest, CtlResponse, DaemonStatus,
    OrchestratorMessage, OrchestratorRole, ProjectResolveError, Store, TurnSummarizer,
    VoiceProvider, VoiceState, Agent, AgentStatus,
};
use hypersession_terminal::{
    DiscoveredAgent, DiscoveryPaths, FocusTuiOutcome, GitError, KittyOmpTransport,
    KittyAgentBackend, TerminalTransport, TransportError, TuiFocusController, TuiWindowTarget,
    AgentBackend, resolve_git_metadata,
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

pub use dispatch::{CallSkillResult, DispatchResult, SkillSuggestion};
pub use hypersession_terminal::AgentContext;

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

struct RuntimeState {
    voice_enabled: bool,
    provider: VoiceProvider,
    muted: bool,
    ptt_active: bool,
    aec_enabled: bool,
    voice_state: VoiceState,
    context_usage: Option<ContextUsage>,
    streaming_messages: Vec<StreamingMessage>,
}

pub type ShortcutSyncHook = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

pub struct DaemonRuntime {
    socket_path: PathBuf,
    project_roots: Vec<PathBuf>,
    store: Arc<Store>,
    backend: Arc<dyn AgentBackend>,
    events: EventProcessor,
    event_tx: broadcast::Sender<RuntimeEvent>,
    state: Mutex<RuntimeState>,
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
    pub fn new(config: &AppConfig, store: Arc<Store>) -> Self {
        Self::with_backend(
            config,
            store,
            Arc::new(KittyAgentBackend::new(
                Arc::new(KittyOmpTransport::new()),
                DiscoveryPaths::default_paths(),
            )),
        )
    }

    pub fn with_backend(
        config: &AppConfig,
        store: Arc<Store>,
        backend: Arc<dyn AgentBackend>,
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
            events: EventProcessor::new(summarizer),
            event_tx,
            state: Mutex::new(RuntimeState {
                voice_enabled: true,
                provider: config.voice_provider,
                muted: false,
                ptt_active: false,
                aec_enabled: true,
                voice_state: VoiceState::Standby,
                context_usage: None,
                streaming_messages: Vec::new(),
            }),
            tui_window: Mutex::new(None),
            tui_focus: Mutex::new(None),
            shortcut_sync: Mutex::new(None),
            revision_tx,
            summarizer_forwarder,
        }
    }

    pub fn with_transport(
        config: &AppConfig,
        store: Arc<Store>,
        transport: Arc<dyn TerminalTransport>,
        discovery_paths: DiscoveryPaths,
    ) -> Self {
        Self::with_backend(
            config,
            store,
            Arc::new(KittyAgentBackend::new(transport, discovery_paths)),
        )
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

    /// Applies updated configuration values to the live `TurnSummarizer` and
    /// notifies subscribers so attached orchestrators refresh settings immediately.
    pub fn apply_settings_config(&self, config: &AppConfig) {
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
        let changed = {
            let mut st = self.state.lock().expect("runtime state mutex poisoned");
            if st.voice_state == voice_state {
                false
            } else {
                st.voice_state = voice_state;
                true
            }
        };
        if changed {
            self.notify_changed();
        }
    }

    pub fn set_aec_enabled(&self, enabled: bool) {
        let changed = {
            let mut st = self.state.lock().expect("runtime state mutex poisoned");
            if st.aec_enabled == enabled {
                false
            } else {
                st.aec_enabled = enabled;
                true
            }
        };
        if changed {
            self.notify_changed();
        }
    }

    pub fn record_orchestrator_message(&self, msg: &OrchestratorMessage) -> Result<(), DaemonError> {
        self.store.append_orchestrator_message(msg)?;
        self.notify_changed();
        Ok(())
    }

    pub fn begin_streaming_message(&self, role: OrchestratorRole, item_id: Option<&str>) {
        let changed = {
            let mut st = self.state.lock().expect("runtime state mutex poisoned");
            if let Some(existing) = st.streaming_messages.iter_mut().find(|m| m.role == role) {
                if existing.text.is_empty() && existing.item_id.as_deref() == item_id {
                    false
                } else {
                    existing.item_id = item_id.map(str::to_string);
                    existing.text.clear();
                    existing.started_at = Utc::now().to_rfc3339();
                    true
                }
            } else {
                st.streaming_messages.push(StreamingMessage {
                    role,
                    item_id: item_id.map(str::to_string),
                    text: String::new(),
                    started_at: Utc::now().to_rfc3339(),
                });
                true
            }
        };
        if changed {
            self.notify_changed();
        }
    }

    pub fn append_streaming_delta(
        &self,
        role: OrchestratorRole,
        item_id: Option<&str>,
        delta: &str,
    ) {
        if delta.is_empty() {
            return;
        }
        {
            let mut st = self.state.lock().expect("runtime state mutex poisoned");
            if let Some(existing) = st.streaming_messages.iter_mut().find(|m| m.role == role) {
                if let (Some(existing_id), Some(incoming_id)) =
                    (existing.item_id.as_deref(), item_id)
                    && existing_id != incoming_id
                {
                    existing.item_id = Some(incoming_id.to_string());
                    existing.text.clear();
                    existing.started_at = Utc::now().to_rfc3339();
                } else if existing.item_id.is_none() && item_id.is_some() {
                    existing.item_id = item_id.map(str::to_string);
                }
                existing.text.push_str(delta);
            } else {
                st.streaming_messages.push(StreamingMessage {
                    role,
                    item_id: item_id.map(str::to_string),
                    text: delta.to_string(),
                    started_at: Utc::now().to_rfc3339(),
                });
            }
        }
        self.notify_changed();
    }

    pub fn finish_streaming_message(&self, role: OrchestratorRole, item_id: Option<&str>) {
        {
            let mut st = self.state.lock().expect("runtime state mutex poisoned");
            st.streaming_messages.retain(|m| {
                if m.role != role {
                    return true;
                }
                if let (Some(existing_id), Some(finished_id)) =
                    (m.item_id.as_deref(), item_id)
                    && existing_id != finished_id
                {
                    return true;
                }
                false
            });
        }
        self.notify_changed();
    }

    pub fn clear_streaming_message(&self, role: OrchestratorRole) {
        let removed = {
            let mut st = self.state.lock().expect("runtime state mutex poisoned");
            let before = st.streaming_messages.len();
            st.streaming_messages.retain(|m| m.role != role);
            st.streaming_messages.len() != before
        };
        if removed {
            self.notify_changed();
        }
    }

    pub fn clear_empty_streaming_message(&self, role: OrchestratorRole) {
        let removed = {
            let mut st = self.state.lock().expect("runtime state mutex poisoned");
            let before = st.streaming_messages.len();
            st.streaming_messages
                .retain(|m| !(m.role == role && m.text.is_empty()));
            st.streaming_messages.len() != before
        };
        if removed {
            self.notify_changed();
        }
    }

    pub fn clear_all_streaming_messages(&self) {
        let had_any = {
            let mut st = self.state.lock().expect("runtime state mutex poisoned");
            if st.streaming_messages.is_empty() {
                false
            } else {
                st.streaming_messages.clear();
                true
            }
        };
        if had_any {
            self.notify_changed();
        }
    }

    fn notify_changed(&self) {
        self.revision_tx.send_modify(|rev| *rev += 1);
    }

    pub fn handle_request(&self, req: CtlRequest) -> CtlResponse {
        let mut changed = false;
        let message = {
            let mut st = self.state.lock().expect("runtime state mutex poisoned");
            match req {
                CtlRequest::Status => Some("ok".to_string()),
                CtlRequest::Mute => {
                    st.muted = true;
                    changed = true;
                    Some("muted".to_string())
                }
                CtlRequest::Unmute => {
                    st.muted = false;
                    changed = true;
                    Some("unmuted".to_string())
                }
                CtlRequest::ToggleMute => {
                    st.muted = !st.muted;
                    changed = true;
                    Some(if st.muted { "muted" } else { "unmuted" }.to_string())
                }
                CtlRequest::PttDown => {
                    st.ptt_active = true;
                    if st.voice_enabled {
                        st.voice_state = VoiceState::Listening;
                    }
                    changed = true;
                    Some("ptt_down".to_string())
                }
                CtlRequest::PttUp => {
                    st.ptt_active = false;
                    if st.voice_enabled && st.voice_state == VoiceState::Listening {
                        st.voice_state = VoiceState::Standby;
                    }
                    changed = true;
                    Some("ptt_up".to_string())
                }
                CtlRequest::PttToggle => {
                    st.ptt_active = !st.ptt_active;
                    if st.voice_enabled {
                        st.voice_state = if st.ptt_active {
                            VoiceState::Listening
                        } else {
                            VoiceState::Standby
                        };
                    }
                    changed = true;
                    Some(if st.ptt_active { "ptt_down" } else { "ptt_up" }.to_string())
                }
                CtlRequest::ToggleVoice => {
                    st.voice_enabled = !st.voice_enabled;
                    if st.voice_enabled {
                        st.voice_state = VoiceState::Standby;
                    } else {
                        st.ptt_active = false;
                        st.voice_state = VoiceState::Off;
                    }
                    changed = true;
                    Some(
                        if st.voice_enabled {
                            "voice_on"
                        } else {
                            "voice_off"
                        }
                        .to_string(),
                    )
                }
                CtlRequest::TogglePause => {
                    if st.voice_enabled {
                        st.voice_enabled = false;
                        st.muted = true;
                        st.ptt_active = false;
                        st.voice_state = VoiceState::Off;
                        changed = true;
                        Some("paused".to_string())
                    } else {
                        st.voice_enabled = true;
                        st.muted = false;
                        st.voice_state = VoiceState::Standby;
                        changed = true;
                        Some("resumed".to_string())
                    }
                }
                CtlRequest::SwitchProvider { provider } => {
                    let next = provider.unwrap_or_else(|| st.provider.other());
                    st.provider = next;
                    changed = true;
                    Some(format!("provider={}", next.as_str()))
                }
                CtlRequest::FocusTui => {
                    return CtlResponse::Err {
                        error: "focus_tui must be dispatched asynchronously via focus_tui"
                            .to_string(),
                    };
                }
                CtlRequest::ListStopped => {
                    return CtlResponse::Err {
                        error: "list_stopped must be dispatched via the control server"
                            .to_string(),
                    };
                }
                CtlRequest::Restore { .. } => {
                    return CtlResponse::Err {
                        error: "restore must be dispatched asynchronously via restore_agent"
                            .to_string(),
                    };
                }
                CtlRequest::AgentEvent { .. } => {
                    return CtlResponse::Err {
                        error: "agent_event must be dispatched asynchronously via process_agent_event"
                            .to_string(),
                    };
                }
            }
        };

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
        let pre_liveness_handles: std::collections::HashMap<String, identity::LiveHandleSnapshot> =
            existing
                .iter()
                .map(|w| (w.id.clone(), identity::LiveHandleSnapshot::from_agent(w)))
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
                let mut dirty = identity::promote_live_identity(
                    &mut next,
                    item.pid,
                    item.proc_start_time,
                    &self.events,
                );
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
                if next.name != item.name && next.adopted {
                    next.name = item.name.clone();
                    dirty = true;
                }
                if next.status != item.status && next.status != AgentStatus::Archived {
                    let preserve_waiting = item.status == AgentStatus::Idle
                        && matches!(
                            next.status,
                            AgentStatus::Completed | AgentStatus::Failed | AgentStatus::NeedsInput
                        );
                    if !preserve_waiting {
                        next.status = item.status;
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
                    model: None,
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
            let Some(mut fresh) = self.store.get_agent(&current.id)? else {
                continue;
            };
            if !fresh.status.is_live() {
                continue;
            }
            if pre_liveness_handles.get(&current.id)
                != Some(&identity::LiveHandleSnapshot::from_agent(&fresh))
            {
                continue;
            }
            if is_clean {
                self.bump_turn_generation(&fresh.id);
                self.events.take_turn_source(fresh.cli, fresh.pid, None);
                events::mark_agent_archived(&self.store, &mut fresh, &now)?;
                report.archived.push(fresh.id);
            } else {
                self.bump_turn_generation(&fresh.id);
                self.events.take_turn_source(fresh.cli, fresh.pid, None);
                if events::mark_agent_interrupted(&self.store, &mut fresh, &now)? {
                    report.interrupted.push(fresh.id);
                }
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
        let changed = {
            let mut st = self.state.lock().expect("runtime state mutex poisoned");
            if st.context_usage == usage {
                false
            } else {
                st.context_usage = usage;
                true
            }
        };
        if changed {
            self.notify_changed();
        }
    }

    fn build_status(
        &self,
        st: &RuntimeState,
        focused_agent_id: Option<String>,
        agent_count: usize,
        attention_count: usize,
    ) -> DaemonStatus {
        DaemonStatus {
            pid: std::process::id(),
            socket_path: self.socket_path.clone(),
            voice_state: st.voice_state,
            voice_enabled: st.voice_enabled,
            provider: st.provider,
            muted: st.muted,
            ptt_active: st.ptt_active,
            aec_enabled: st.aec_enabled,
            summarizer_state: self.events.summarizer().state(),
            focused_agent_id,
            agent_count,
            attention_count,
            context_usage: st.context_usage.clone(),
        }
    }

    pub fn status(&self) -> DaemonStatus {
        let snap = self.store.snapshot(0).ok();
        let st = self.state.lock().expect("runtime state mutex poisoned");
        let (focused_agent_id, agent_count, attention_count) = match snap {
            Some(s) => (s.focused_agent_id, s.agents.len(), s.attention.len()),
            None => (None, 0, 0),
        };
        self.build_status(&st, focused_agent_id, agent_count, attention_count)
    }

    pub fn snapshot(&self) -> RuntimeSnapshot {
        let store_snap = self.store.snapshot(LOG_HISTORY_LIMIT).ok();
        let (focused_agent_id, agents, attention, messages) = match store_snap {
            Some(s) => (s.focused_agent_id, s.agents, s.attention, s.messages),
            None => (None, Vec::new(), Vec::new(), Vec::new()),
        };
        let (status, streaming_messages) = {
            let st = self.state.lock().expect("runtime state mutex poisoned");
            (
                self.build_status(&st, focused_agent_id, agents.len(), attention.len()),
                st.streaming_messages.clone(),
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
            Ok(CtlRequest::FocusTui) => match runtime.focus_tui().await {
                Ok(outcome) => CtlResponse::Ok {
                    message: Some(outcome.as_str().to_string()),
                    status: Some(runtime.status()),
                    stopped_agents: None,
                    restored_agents: None,
                    failed_restores: None,
                },
                Err(err) => CtlResponse::Err {
                    error: format!("focus_tui error: {err}"),
                },
            },
            Ok(CtlRequest::ListStopped) => match runtime.list_stopped_agents() {
                Ok(stopped) => CtlResponse::Ok {
                    message: Some(format!("{} stopped agent(s)", stopped.len())),
                    status: Some(runtime.status()),
                    stopped_agents: Some(stopped),
                    restored_agents: None,
                    failed_restores: None,
                },
                Err(err) => CtlResponse::Err {
                    error: format!("list_stopped error: {err}"),
                },
            },
            Ok(CtlRequest::Restore {
                agent,
                all,
                resume_turn,
                prompt,
                focus,
            }) => {
                if all {
                    if agent.as_deref().is_some_and(|a| !a.trim().is_empty()) {
                        CtlResponse::Err {
                            error: "restore error: cannot combine 'all' with a specific 'agent'"
                                .to_string(),
                        }
                    } else {
                        match runtime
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
                                    status: Some(runtime.status()),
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
                    match runtime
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
                            status: Some(runtime.status()),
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
            Ok(CtlRequest::AgentEvent { event }) => match runtime.process_agent_event(event).await
            {
                Ok(_) => CtlResponse::Ok {
                    message: Some("agent_event_processed".to_string()),
                    status: Some(runtime.status()),
                    stopped_agents: None,
                    restored_agents: None,
                    failed_restores: None,
                },
                Err(err) => CtlResponse::Err {
                    error: format!("agent_event error: {err}"),
                },
            },
            Ok(req) => runtime.handle_request(req),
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
