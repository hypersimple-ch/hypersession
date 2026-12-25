use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use hypersession_core::{Agent, AgentCli, AgentStatus, DispatchMode, PendingQuestion};
use tracing::{debug, warn};

use crate::adapters::{
    AgyDispatchConfig, AgentTarget, CliControlAction, cancel_agy, cancel_omp,
    control_agy_with_delay, control_omp, dispatch_agy_slash_command_with_config,
    dispatch_agy_with_config, dispatch_omp,
};
use crate::compositor::{CompositorControl, HyprlandCompositor};
use crate::discovery::{DiscoveredAgent, DiscoveryPaths, discover_agents};
use crate::installer::{default_agy_settings_path, ensure_agy_workspace_trusted};
use crate::proc::is_pid_alive_with_start_time;
use crate::questions::{
    AnswerQuestionResult, DEFAULT_QUESTION_SETTLE_DELAY, QuestionAnswerInput,
    answer_agent_questions_with_delay,
};
use crate::run_agent::consume_clean_exit_marker;
use crate::skills::{SkillEntry, SkillSearchPaths, discover_skills};
use crate::transcripts::{
    TranscriptEntry, default_agy_transcript_path, default_omp_sessions_dir, read_transcript_tail,
    resolve_omp_transcript_path,
};
use crate::transport::{KittyWindowInfo, OmpIpcRequest, TerminalTransport, TransportError};

/// Recent Agent context returned by `AgentBackend::read_context`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentContext {
    Transcript {
        path: PathBuf,
        entries: Vec<TranscriptEntry>,
    },
    ScreenText {
        text: String,
    },
}

/// Short neutral prompt submitted when restoring an interrupted `agy` turn without an explicit prompt.
pub const DEFAULT_RESTORE_PROMPT: &str = "Continue where you left off.";

/// Request payload for spawning a new Agent through a `AgentBackend`.
#[derive(Debug, Clone)]
pub struct SpawnAgentRequest {
    pub cli: AgentCli,
    pub cwd: PathBuf,
    pub name: Option<String>,
    pub model: Option<String>,
    pub prompt: Option<String>,
}

/// Request payload for restoring an interrupted Agent through an `AgentBackend`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreAgentRequest {
    pub cli: AgentCli,
    pub cwd: PathBuf,
    pub name: Option<String>,
    pub model: Option<String>,
    pub session_id: Option<String>,
    pub resume_turn: bool,
    pub prompt: Option<String>,
}

/// Backend handle metadata produced when spawning a new Agent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpawnedAgentHandle {
    pub pid: u32,
    pub proc_start_time: Option<u64>,
    pub kitty_socket: Option<String>,
    pub kitty_window_id: Option<u64>,
    pub session_id: Option<String>,
    pub transcript_path: Option<PathBuf>,
}

/// Discovery and liveness metadata returned for a single reconciliation pass.
#[derive(Debug, Clone, Default)]
pub struct AgentLivenessReport {
    pub discovered: Vec<DiscoveredAgent>,
    /// IDs from the provided `existing` Agents that stopped unexpectedly
    /// (e.g., exited process without clean exit marker, reused PID, or closed host window).
    pub dead_agent_ids: Vec<String>,
    /// IDs from the provided `existing` Agents that exited cleanly and should be archived.
    pub cleanly_exited_agent_ids: Vec<String>,
}

/// Outcome of invoking `AgentBackend::focus_tui`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusTuiOutcome {
    TuiFocused,
    PreviousWindowFocused,
    TuiAlreadyFocused,
}

impl FocusTuiOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TuiFocused => "tui_focused",
            Self::PreviousWindowFocused => "previous_window_focused",
            Self::TuiAlreadyFocused => "tui_already_focused",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PreviousFocusTarget {
    KittyWindow {
        socket: String,
        window_id: u64,
    },
    HyprlandWindow {
        address: String,
        kitty_target: Option<(String, u64)>,
    },
    HyprlandWorkspace {
        workspace_id: i64,
    },
}

/// Target metadata identifying the Kitty window hosting the Hypersession TUI.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TuiWindowTarget {
    pub kitty_socket: Option<String>,
    pub kitty_window_id: Option<u64>,
    pub kitty_pid: Option<u32>,
}

fn find_focused_non_tui_window<'a>(
    windows: &'a [KittyWindowInfo],
    tui_socket: &str,
    tui_window_id: u64,
) -> Option<&'a KittyWindowInfo> {
    let is_non_tui =
        |w: &&KittyWindowInfo| !(w.socket == tui_socket && w.window_id == tui_window_id);
    windows
        .iter()
        .find(|w| w.tab_focused && w.window_focused && is_non_tui(w))
        .or_else(|| windows.iter().find(|w| w.is_focused && is_non_tui(w)))
}

fn parse_kitty_pid_from_socket(socket: &str) -> Option<u32> {
    let (_, tail) = socket.rsplit_once("kitty-")?;
    let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse::<u32>().ok()
    }
}

impl TuiWindowTarget {
    pub fn from_env() -> Self {
        let kitty_socket = std::env::var("KITTY_LISTEN_ON")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let kitty_window_id = std::env::var("KITTY_WINDOW_ID")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok());
        let kitty_pid = std::env::var("KITTY_PID")
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .or_else(|| kitty_socket.as_deref().and_then(parse_kitty_pid_from_socket));
        Self {
            kitty_socket,
            kitty_window_id,
            kitty_pid,
        }
    }
}

/// Async seam separating the Agent control plane from Kitty and CLI-specific mechanics.
#[async_trait::async_trait]
pub trait AgentBackend: Send + Sync {
    async fn discover_for_reconcile(
        &self,
        existing: &[Agent],
    ) -> Result<AgentLivenessReport, TransportError>;

    async fn spawn_agent(
        &self,
        request: &SpawnAgentRequest,
    ) -> Result<SpawnedAgentHandle, TransportError>;

    async fn restore_agent(
        &self,
        request: &RestoreAgentRequest,
    ) -> Result<SpawnedAgentHandle, TransportError>;

    async fn dispatch(
        &self,
        agent: &Agent,
        message: &str,
        mode: DispatchMode,
    ) -> Result<(), TransportError>;

    async fn list_skills(&self, _agent: &Agent) -> Result<Vec<SkillEntry>, TransportError> {
        Ok(Vec::new())
    }

    async fn dispatch_slash_command(
        &self,
        agent: &Agent,
        command_text: &str,
        mode: DispatchMode,
    ) -> Result<(), TransportError> {
        self.dispatch(agent, command_text, mode).await
    }

    async fn answer_question(
        &self,
        agent: &Agent,
        question: &PendingQuestion,
        answer: &str,
    ) -> Result<AnswerQuestionResult, TransportError>;

    async fn answer_question_steps(
        &self,
        agent: &Agent,
        question: &PendingQuestion,
        answers: &[QuestionAnswerInput],
    ) -> Result<AnswerQuestionResult, TransportError> {
        let mut current = question.clone();
        let mut last_result = None;
        let mut answered_count = 0usize;
        let mut confirmed_submit = false;

        for ans in answers {
            let answer_str = if !ans.options.is_empty() {
                if current.current_item().is_some_and(|it| it.multi_select) {
                    ans.options
                        .iter()
                        .map(usize::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                } else {
                    ans.options[0].to_string()
                }
            } else {
                ans.text.clone()
            };
            let res = self.answer_question(agent, &current, &answer_str).await?;
            confirmed_submit |= res.confirmed_submit;
            answered_count += 1;
            let used_fallback = res.used_fallback;
            let label = if !res.matched_options.is_empty() {
                res.matched_options
                    .iter()
                    .map(|m| m.option.label.clone())
                    .collect::<Vec<_>>()
                    .join(", ")
            } else if let Some(ref m) = res.matched_option {
                m.option.label.clone()
            } else {
                answer_str
            };
            last_result = Some(res);
            if used_fallback {
                let mut out = last_result.expect("set above");
                out.answered_count = question.remaining_count();
                out.remaining_count = 0;
                out.confirmed_submit = confirmed_submit;
                return Ok(out);
            }
            let _ = current.advance(label);
        }

        let mut out = last_result.ok_or_else(|| {
            TransportError::Other("at least one answer is required".to_string())
        })?;
        out.answered_count = answered_count;
        out.remaining_count = question.remaining_count().saturating_sub(answered_count);
        out.confirmed_submit = confirmed_submit;
        Ok(out)
    }

    async fn cancel(&self, agent: &Agent) -> Result<(), TransportError>;

    async fn control(
        &self,
        agent: &Agent,
        action: &CliControlAction,
    ) -> Result<(), TransportError>;

    async fn list_models(&self, agents: &[Agent]) -> Result<Vec<String>, TransportError>;

    async fn read_context(
        &self,
        agent: &Agent,
        max_turns: usize,
    ) -> Result<AgentContext, TransportError>;

    /// Optional visual presentation for logical Focus (e.g., focusing a Kitty window).
    /// Implementations without a visual surface succeed as a no-op.
    async fn present_agent(&self, agent: &Agent) -> Result<(), TransportError>;

    /// Optional teardown of the Agent's underlying session/window when archived.
    /// Implementations without a managed surface succeed as a no-op.
    async fn close_agent(&self, agent: &Agent) -> Result<(), TransportError>;

    /// Optional check for whether the Agent's UI surface currently has user focus
    /// (used for ADR-0003 silent keyboard-completion routing).
    async fn is_agent_focused(&self, agent: &Agent) -> Option<bool>;

    /// Focuses the Kitty tab/window hosting the Hypersession TUI (and raises the OS window
    /// on supported compositors like Hyprland), or toggles back to the remembered previous
    /// window when the TUI is already focused.
    async fn focus_tui(
        &self,
        _target: &TuiWindowTarget,
        _process_pid: u32,
    ) -> Result<FocusTuiOutcome, TransportError> {
        Ok(FocusTuiOutcome::TuiFocused)
    }

    /// Clears any remembered previous focus target (e.g., when the TUI loses focus).
    fn clear_previous_focus_target(&self) {}
}

fn agent_target(agent: &Agent) -> AgentTarget<'_> {
    AgentTarget {
        pid: agent.pid,
        kitty_socket: agent.kitty_socket.as_deref(),
        kitty_window_id: agent.kitty_window_id,
    }
}

fn default_hypersession_bin() -> String {
    std::env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "hypersession".to_string())
}

fn build_agent_command(
    cli: AgentCli,
    model: Option<&str>,
    prompt: Option<&str>,
    hypersession_bin: &str,
) -> Vec<String> {
    let mut inner = vec![cli.as_str().to_string()];
    if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
        inner.push("--model".to_string());
        inner.push(m.to_string());
    }
    if let Some(p) = prompt.map(str::trim).filter(|s| !s.is_empty()) {
        match cli {
            AgentCli::Agy => {
                inner.push("--prompt-interactive".to_string());
                inner.push(p.to_string());
            }
            AgentCli::Omp => {
                inner.push(p.to_string());
            }
        }
    }
    match cli {
        AgentCli::Agy => {
            let mut wrapped = vec![
                hypersession_bin.to_string(),
                "run-agent".to_string(),
                "--cli".to_string(),
                "agy".to_string(),
                "--".to_string(),
            ];
            wrapped.extend(inner);
            wrapped
        }
        AgentCli::Omp => inner,
    }
}

fn build_restore_command(request: &RestoreAgentRequest, hypersession_bin: &str) -> Vec<String> {
    let Some(session_id) = request
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return build_agent_command(
            request.cli,
            request.model.as_deref(),
            request.prompt.as_deref(),
            hypersession_bin,
        );
    };

    match request.cli {
        AgentCli::Omp => {
            let flag = if request.resume_turn {
                "--restore"
            } else {
                "--resume"
            };
            vec!["omp".to_string(), flag.to_string(), session_id.to_string()]
        }
        AgentCli::Agy => {
            let mut inner = vec![
                "agy".to_string(),
                "--conversation".to_string(),
                session_id.to_string(),
            ];
            if request.resume_turn {
                let prompt = request
                    .prompt
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(DEFAULT_RESTORE_PROMPT);
                inner.push("--prompt-interactive".to_string());
                inner.push(prompt.to_string());
            }
            let mut wrapped = vec![
                hypersession_bin.to_string(),
                "run-agent".to_string(),
                "--cli".to_string(),
                "agy".to_string(),
                "--".to_string(),
            ];
            wrapped.extend(inner);
            wrapped
        }
    }
}

/// Resolves the JSONL transcript file path for an `agy` or `omp` Agent if it exists.
pub fn resolve_transcript_path(agent: &Agent) -> Option<PathBuf> {
    if let Some(path) = &agent.transcript_path
        && path.is_file()
    {
        return Some(path.clone());
    }
    match agent.cli {
        AgentCli::Agy => {
            let conv_id = agent.session_id.as_deref()?;
            let path = default_agy_transcript_path(conv_id)?;
            path.is_file().then_some(path)
        }
        AgentCli::Omp => {
            let sessions_dir = default_omp_sessions_dir()?;
            let cwd = agent.worktree_path.as_deref().unwrap_or(&agent.repo_path);
            let home_dir = std::env::var_os("HOME").map(PathBuf::from);
            resolve_omp_transcript_path(
                &sessions_dir,
                cwd,
                agent.session_id.as_deref(),
                home_dir.as_deref(),
            )
        }
    }
}

/// `AgentBackend` adapter for Kitty-hosted `omp` and `agy` CLI Agents over `TerminalTransport`.
pub struct KittyAgentBackend {
    transport: Arc<dyn TerminalTransport>,
    discovery_paths: DiscoveryPaths,
    clean_exits_dir: PathBuf,
    hypersession_bin: String,
    agy_settings_path: Option<PathBuf>,
    skill_paths: SkillSearchPaths,
    question_settle_delay: Duration,
    raise_hyprland_window: bool,
    compositor: Arc<dyn CompositorControl>,
    previous_focus_target: std::sync::Mutex<Option<PreviousFocusTarget>>,
}

impl KittyAgentBackend {
    pub fn new(transport: Arc<dyn TerminalTransport>, discovery_paths: DiscoveryPaths) -> Self {
        let clean_exits_dir = discovery_paths.clean_exits_dir();
        Self {
            transport,
            discovery_paths,
            clean_exits_dir,
            hypersession_bin: default_hypersession_bin(),
            agy_settings_path: default_agy_settings_path(),
            skill_paths: SkillSearchPaths::default_paths(),
            question_settle_delay: DEFAULT_QUESTION_SETTLE_DELAY,
            raise_hyprland_window: true,
            compositor: Arc::new(HyprlandCompositor::new()),
            previous_focus_target: std::sync::Mutex::new(None),
        }
    }

    /// Overrides the `hypersession` binary path used to wrap `agy` launches with `run-agent`.
    pub fn with_hypersession_bin(mut self, bin: impl Into<String>) -> Self {
        self.hypersession_bin = bin.into();
        self
    }

    /// Overrides the directory scanned for on-disk clean exit markers.
    pub fn with_clean_exits_dir(mut self, dir: PathBuf) -> Self {
        self.clean_exits_dir = dir;
        self
    }

    /// Controls whether `focus_tui` uses the compositor seam (Hyprland by default) when active.
    /// Disable in unit tests that want Kitty-only behavior.
    pub fn with_hyprland_raise(mut self, enabled: bool) -> Self {
        self.raise_hyprland_window = enabled;
        self
    }

    /// Injects a custom compositor control adapter (e.g., a fake in tests).
    pub fn with_compositor(mut self, compositor: Arc<dyn CompositorControl>) -> Self {
        self.compositor = compositor;
        self
    }

    async fn find_focused_kitty_window_for_pid(
        &self,
        pid: u32,
        tui_socket: &str,
        tui_window_id: u64,
    ) -> Option<(String, u64)> {
        let sockets = self.transport.discover_sockets().await.ok()?;
        for sock in sockets {
            if parse_kitty_pid_from_socket(&sock) != Some(pid) {
                continue;
            }
            let Ok(windows) = self.transport.list_windows(&sock).await else {
                continue;
            };
            if let Some(win) = find_focused_non_tui_window(&windows, tui_socket, tui_window_id) {
                return Some((win.socket.clone(), win.window_id));
            }
        }
        None
    }

    async fn find_focused_kitty_window_across_sockets(
        &self,
        tui_socket: &str,
        tui_window_id: u64,
        cached_tui_windows: Option<&[KittyWindowInfo]>,
    ) -> Option<(String, u64)> {
        if let Some(wins) = cached_tui_windows
            && let Some(win) = find_focused_non_tui_window(wins, tui_socket, tui_window_id)
        {
            return Some((win.socket.clone(), win.window_id));
        }
        let sockets = self.transport.discover_sockets().await.ok()?;
        for sock in sockets {
            if sock == tui_socket && cached_tui_windows.is_some() {
                continue;
            }
            let Ok(windows) = self.transport.list_windows(&sock).await else {
                continue;
            };
            if let Some(win) = find_focused_non_tui_window(&windows, tui_socket, tui_window_id) {
                return Some((win.socket.clone(), win.window_id));
            }
        }
        None
    }

    /// Overrides the settle delay between question keypresses and screen verification.
    pub fn with_question_settle_delay(mut self, delay: Duration) -> Self {
        self.question_settle_delay = delay;
        self
    }

    /// Overrides the AGY `settings.json` path used to auto-trust new Agent workspaces.
    /// Pass `None` to disable automatic `trustedWorkspaces` updates.
    pub fn with_agy_settings_path(mut self, path: Option<PathBuf>) -> Self {
        self.agy_settings_path = path;
        self
    }

    /// Overrides the search paths used when discovering CLI skills and custom commands.
    pub fn with_skill_paths(mut self, paths: SkillSearchPaths) -> Self {
        self.skill_paths = paths;
        self
    }

    pub fn transport(&self) -> &Arc<dyn TerminalTransport> {
        &self.transport
    }

    pub fn discovery_paths(&self) -> &DiscoveryPaths {
        &self.discovery_paths
    }

    fn agy_dispatch_config(&self) -> AgyDispatchConfig {
        AgyDispatchConfig::load_from_settings_path(self.agy_settings_path.as_deref())
    }

    async fn launch_agent_in_kitty(
        &self,
        cli: AgentCli,
        cwd: &Path,
        name: Option<&str>,
        cmd: &[String],
    ) -> Result<SpawnedAgentHandle, TransportError> {
        if cli == AgentCli::Agy
            && let Some(settings_path) = &self.agy_settings_path
        {
            match ensure_agy_workspace_trusted(settings_path, cwd) {
                Ok(true) => {
                    debug!(
                        cwd = %cwd.display(),
                        settings = %settings_path.display(),
                        "added workspace to agy trustedWorkspaces"
                    );
                }
                Ok(false) => {}
                Err(err) => {
                    warn!(
                        %err,
                        cwd = %cwd.display(),
                        settings = %settings_path.display(),
                        "failed to auto-trust workspace in agy settings.json"
                    );
                }
            }
        }

        let sockets = self.transport.discover_sockets().await?;
        let socket = sockets.into_iter().next().ok_or_else(|| {
            TransportError::SocketUnavailable("no kitty socket found".to_string())
        })?;

        let window_id = self.transport.launch_tab(&socket, cwd, name, cmd).await?;

        // Best-effort lookup of the spawned foreground process PID from Kitty.
        let pid = self
            .transport
            .list_windows(&socket)
            .await
            .ok()
            .and_then(|wins| {
                wins.into_iter()
                    .find(|w| w.window_id == window_id)
                    .map(|w| {
                        w.foreground_processes
                            .iter()
                            .find(|fp| {
                                fp.cmdline
                                    .first()
                                    .and_then(|c| Path::new(c).file_name())
                                    .is_some_and(|n| n.to_string_lossy() == cli.as_str())
                            })
                            .map(|fp| fp.pid)
                            .unwrap_or(w.pid)
                    })
            })
            .unwrap_or(0);

        Ok(SpawnedAgentHandle {
            pid,
            proc_start_time: None,
            kitty_socket: Some(socket),
            kitty_window_id: Some(window_id),
            session_id: None,
            transcript_path: None,
        })
    }
}

#[async_trait::async_trait]
impl AgentBackend for KittyAgentBackend {
    async fn discover_for_reconcile(
        &self,
        existing: &[Agent],
    ) -> Result<AgentLivenessReport, TransportError> {
        let sockets = match self.transport.discover_sockets().await {
            Ok(s) => s,
            Err(err) => {
                warn!(%err, "kitty socket discovery failed during reconciliation");
                Vec::new()
            }
        };

        let mut kitty_windows: Vec<KittyWindowInfo> = Vec::new();
        let mut reachable_sockets = HashSet::new();
        for sock in &sockets {
            match self.transport.list_windows(sock).await {
                Ok(wins) => {
                    reachable_sockets.insert(sock.clone());
                    kitty_windows.extend(wins);
                }
                Err(err) => {
                    debug!(socket = %sock, %err, "skipping unreachable kitty socket during reconciliation");
                }
            }
        }

        let is_window_closed = |socket: &Option<String>, window_id: Option<u64>| match (
            socket,
            window_id,
        ) {
            (Some(sock), Some(wid)) if reachable_sockets.contains(sock) => !kitty_windows
                .iter()
                .any(|w| w.socket == *sock && w.window_id == wid),
            _ => false,
        };

        let discovered = discover_agents(&self.discovery_paths, &kitty_windows)
            .into_iter()
            .filter(|item| !is_window_closed(&item.kitty_socket, item.kitty_window_id))
            .collect();

        let is_window_open_reachable = |socket: &Option<String>, window_id: Option<u64>| match (
            socket,
            window_id,
        ) {
            (Some(sock), Some(wid)) if reachable_sockets.contains(sock) => kitty_windows
                .iter()
                .any(|w| w.socket == *sock && w.window_id == wid),
            _ => false,
        };

        let mut dead_agent_ids = Vec::new();
        let mut cleanly_exited_agent_ids = Vec::new();
        for current in existing {
            if matches!(current.status, AgentStatus::Archived | AgentStatus::Interrupted) {
                continue;
            }
            let pid_alive = is_pid_alive_with_start_time(
                &self.discovery_paths.proc_root,
                current.pid,
                current.proc_start_time,
            );
            let window_closed = is_window_closed(&current.kitty_socket, current.kitty_window_id);
            if !pid_alive || window_closed {
                if consume_clean_exit_marker(
                    &self.clean_exits_dir,
                    current.cli,
                    current.pid,
                    current.proc_start_time,
                ) {
                    cleanly_exited_agent_ids.push(current.id.clone());
                } else if current.adopted
                    && current.cli == AgentCli::Agy
                    && current.status != AgentStatus::Running
                    && !window_closed
                    && is_window_open_reachable(&current.kitty_socket, current.kitty_window_id)
                {
                    cleanly_exited_agent_ids.push(current.id.clone());
                } else {
                    dead_agent_ids.push(current.id.clone());
                }
            }
        }

        Ok(AgentLivenessReport {
            discovered,
            dead_agent_ids,
            cleanly_exited_agent_ids,
        })
    }

    async fn spawn_agent(
        &self,
        request: &SpawnAgentRequest,
    ) -> Result<SpawnedAgentHandle, TransportError> {
        let cmd = build_agent_command(
            request.cli,
            request.model.as_deref(),
            request.prompt.as_deref(),
            &self.hypersession_bin,
        );
        self.launch_agent_in_kitty(request.cli, &request.cwd, request.name.as_deref(), &cmd)
            .await
    }

    async fn restore_agent(
        &self,
        request: &RestoreAgentRequest,
    ) -> Result<SpawnedAgentHandle, TransportError> {
        let cmd = build_restore_command(request, &self.hypersession_bin);
        let mut handle = self
            .launch_agent_in_kitty(request.cli, &request.cwd, request.name.as_deref(), &cmd)
            .await?;
        handle.session_id = request
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Ok(handle)
    }

    async fn dispatch(
        &self,
        agent: &Agent,
        message: &str,
        mode: DispatchMode,
    ) -> Result<(), TransportError> {
        let target = agent_target(agent);
        match agent.cli {
            AgentCli::Omp => dispatch_omp(self.transport.as_ref(), target, message, mode).await,
            AgentCli::Agy => {
                dispatch_agy_with_config(
                    self.transport.as_ref(),
                    target,
                    message,
                    mode,
                    &self.agy_dispatch_config(),
                )
                .await
            }
        }
    }

    async fn list_skills(&self, agent: &Agent) -> Result<Vec<SkillEntry>, TransportError> {
        let cwd = agent.worktree_path.as_deref().unwrap_or(&agent.repo_path);
        Ok(discover_skills(agent.cli, cwd, &self.skill_paths))
    }

    async fn dispatch_slash_command(
        &self,
        agent: &Agent,
        command_text: &str,
        mode: DispatchMode,
    ) -> Result<(), TransportError> {
        let target = agent_target(agent);
        match agent.cli {
            AgentCli::Agy => {
                dispatch_agy_slash_command_with_config(
                    self.transport.as_ref(),
                    target,
                    command_text,
                    mode,
                    &self.agy_dispatch_config(),
                )
                .await
            }
            AgentCli::Omp => {
                crate::adapters::dispatch_slash_command(
                    self.transport.as_ref(),
                    target,
                    command_text,
                    mode,
                )
                .await
            }
        }
    }

    async fn answer_question(
        &self,
        agent: &Agent,
        question: &PendingQuestion,
        answer: &str,
    ) -> Result<AnswerQuestionResult, TransportError> {
        let input = [QuestionAnswerInput::text(answer)];
        self.answer_question_steps(agent, question, &input).await
    }

    async fn answer_question_steps(
        &self,
        agent: &Agent,
        question: &PendingQuestion,
        answers: &[QuestionAnswerInput],
    ) -> Result<AnswerQuestionResult, TransportError> {
        let target = agent_target(agent);
        answer_agent_questions_with_delay(
            self.transport.as_ref(),
            agent.cli,
            target,
            question,
            answers,
            self.question_settle_delay,
        )
        .await
    }

    async fn cancel(&self, agent: &Agent) -> Result<(), TransportError> {
        let target = agent_target(agent);
        match agent.cli {
            AgentCli::Omp => cancel_omp(self.transport.as_ref(), target).await,
            AgentCli::Agy => cancel_agy(self.transport.as_ref(), target).await,
        }
    }

    async fn control(
        &self,
        agent: &Agent,
        action: &CliControlAction,
    ) -> Result<(), TransportError> {
        let target = agent_target(agent);
        match agent.cli {
            AgentCli::Omp => control_omp(self.transport.as_ref(), target, action).await,
            AgentCli::Agy => {
                control_agy_with_delay(
                    self.transport.as_ref(),
                    target,
                    action,
                    self.question_settle_delay,
                )
                .await
            }
        }
    }

    async fn list_models(&self, agents: &[Agent]) -> Result<Vec<String>, TransportError> {
        let mut models = Vec::new();
        for agent in agents
            .iter()
            .filter(|w| w.cli == AgentCli::Omp && w.pid > 0)
        {
            if let Ok(resp) = self
                .transport
                .omp_ipc_request(agent.pid, &OmpIpcRequest::ListModels)
                .await
                && resp.ok
                && let Some(found) = resp.models
            {
                for model in found {
                    let trimmed = model.trim();
                    if !trimmed.is_empty() {
                        models.push(trimmed.to_string());
                    }
                }
            }
        }
        Ok(models)
    }

    async fn read_context(
        &self,
        agent: &Agent,
        max_turns: usize,
    ) -> Result<AgentContext, TransportError> {
        if let Some(path) = resolve_transcript_path(agent) {
            let entries = read_transcript_tail(agent.cli, &path, max_turns).map_err(|err| {
                TransportError::Other(format!(
                    "failed to read transcript {}: {err}",
                    path.display()
                ))
            })?;
            return Ok(AgentContext::Transcript { path, entries });
        }

        let (Some(sock), Some(wid)) = (&agent.kitty_socket, agent.kitty_window_id) else {
            return Err(TransportError::SocketUnavailable(format!(
                "no transcript or kitty target for agent {}",
                agent.id
            )));
        };
        let lines = if max_turns == 0 { 100 } else { max_turns * 6 };
        let text = self.transport.get_text(sock, wid, lines).await?;
        Ok(AgentContext::ScreenText { text })
    }

    async fn present_agent(&self, agent: &Agent) -> Result<(), TransportError> {
        if let (Some(sock), Some(wid)) = (&agent.kitty_socket, agent.kitty_window_id) {
            self.transport.focus_window(sock, wid).await?;
        }
        Ok(())
    }

    async fn close_agent(&self, agent: &Agent) -> Result<(), TransportError> {
        if let (Some(sock), Some(wid)) = (&agent.kitty_socket, agent.kitty_window_id) {
            match self.transport.close_window(sock, wid).await {
                Ok(())
                | Err(TransportError::WindowClosed { .. })
                | Err(TransportError::SocketUnavailable(_)) => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    async fn is_agent_focused(&self, agent: &Agent) -> Option<bool> {
        let (Some(sock), Some(wid)) = (&agent.kitty_socket, agent.kitty_window_id) else {
            return None;
        };
        let windows = self.transport.list_windows(sock).await.ok()?;
        windows
            .into_iter()
            .find(|w| w.window_id == wid)
            .map(|w| w.is_focused)
    }

    async fn focus_tui(
        &self,
        target: &TuiWindowTarget,
        process_pid: u32,
    ) -> Result<FocusTuiOutcome, TransportError> {
        let (socket, window_id, cached_windows) = match (&target.kitty_socket, target.kitty_window_id)
        {
            (Some(sock), Some(wid)) => {
                let wins = self.transport.list_windows(sock).await.ok();
                (sock.clone(), wid, wins)
            }
            _ => {
                let sockets = self.transport.discover_sockets().await?;
                let mut found: Option<(String, u64, Vec<crate::transport::KittyWindowInfo>)> = None;
                for sock in &sockets {
                    let Ok(windows) = self.transport.list_windows(sock).await else {
                        continue;
                    };
                    if let Some(wid) = target.kitty_window_id
                        && let Some(win) = windows.iter().find(|w| w.window_id == wid)
                    {
                        found = Some((win.socket.clone(), win.window_id, windows));
                        break;
                    }
                    if let Some(win) = windows.iter().find(|w| w.contains_pid(process_pid)) {
                        found = Some((win.socket.clone(), win.window_id, windows));
                        break;
                    }
                }
                let (sock, wid, wins) = found.ok_or_else(|| {
                    TransportError::SocketUnavailable(
                        "hypersession TUI Kitty window not found".to_string(),
                    )
                })?;
                (sock, wid, Some(wins))
            }
        };

        let kitty_pid = target
            .kitty_pid
            .or_else(|| parse_kitty_pid_from_socket(&socket));
        let use_compositor = self.raise_hyprland_window && self.compositor.is_active();
        let active_window = if use_compositor {
            self.compositor.active_window().await.ok().flatten()
        } else {
            None
        };

        let kitty_tui_is_focused = cached_windows
            .as_ref()
            .and_then(|wins| wins.iter().find(|w| w.window_id == window_id))
            .is_some_and(|w| w.is_focused);

        let tui_is_focused = if use_compositor {
            let os_window_focused = match (&active_window, kitty_pid) {
                (Some(win), Some(kpid)) => win.pid == kpid,
                _ => false,
            };
            kitty_tui_is_focused && os_window_focused
        } else {
            kitty_tui_is_focused
        };

        if tui_is_focused {
            let prev = self
                .previous_focus_target
                .lock()
                .expect("previous_focus_target mutex poisoned")
                .take();
            let Some(prev) = prev else {
                return Ok(FocusTuiOutcome::TuiAlreadyFocused);
            };
            return match prev {
                PreviousFocusTarget::KittyWindow { socket, window_id } => {
                    match self.transport.focus_window(&socket, window_id).await {
                        Ok(()) => Ok(FocusTuiOutcome::PreviousWindowFocused),
                        Err(_) => Ok(FocusTuiOutcome::TuiAlreadyFocused),
                    }
                }
                PreviousFocusTarget::HyprlandWindow {
                    address,
                    kitty_target,
                } => {
                    if !use_compositor {
                        return if let Some((ksock, kwid)) = kitty_target {
                            match self.transport.focus_window(&ksock, kwid).await {
                                Ok(()) => Ok(FocusTuiOutcome::PreviousWindowFocused),
                                Err(_) => Ok(FocusTuiOutcome::TuiAlreadyFocused),
                            }
                        } else {
                            Ok(FocusTuiOutcome::TuiAlreadyFocused)
                        };
                    }
                    if self.compositor.focus_window_by_address(&address).await.is_err() {
                        return Ok(FocusTuiOutcome::TuiAlreadyFocused);
                    }
                    if let Some((ksock, kwid)) = kitty_target {
                        let _ = self.transport.focus_window(&ksock, kwid).await;
                    }
                    Ok(FocusTuiOutcome::PreviousWindowFocused)
                }
                PreviousFocusTarget::HyprlandWorkspace { workspace_id } => {
                    if !use_compositor {
                        return Ok(FocusTuiOutcome::TuiAlreadyFocused);
                    }
                    match self.compositor.switch_workspace(workspace_id).await {
                        Ok(()) => Ok(FocusTuiOutcome::PreviousWindowFocused),
                        Err(_) => Ok(FocusTuiOutcome::TuiAlreadyFocused),
                    }
                }
            };
        }

        let previous = if use_compositor {
            match active_window {
                Some(win) if kitty_pid == Some(win.pid) => cached_windows.as_ref().and_then(|wins| {
                    find_focused_non_tui_window(wins, &socket, window_id).map(|w| {
                        PreviousFocusTarget::KittyWindow {
                            socket: w.socket.clone(),
                            window_id: w.window_id,
                        }
                    })
                }),
                Some(win) => {
                    let kitty_target = self
                        .find_focused_kitty_window_for_pid(win.pid, &socket, window_id)
                        .await;
                    Some(PreviousFocusTarget::HyprlandWindow {
                        address: win.address,
                        kitty_target,
                    })
                }
                None => self
                    .compositor
                    .active_workspace()
                    .await
                    .ok()
                    .flatten()
                    .map(|ws| PreviousFocusTarget::HyprlandWorkspace {
                        workspace_id: ws.id,
                    }),
            }
        } else {
            self.find_focused_kitty_window_across_sockets(
                &socket,
                window_id,
                cached_windows.as_deref(),
            )
            .await
            .map(|(sock, wid)| PreviousFocusTarget::KittyWindow {
                socket: sock,
                window_id: wid,
            })
        };

        self.transport.focus_window(&socket, window_id).await?;

        if use_compositor && let Some(kpid) = kitty_pid {
            let _ = self.compositor.focus_window_by_pid(kpid).await;
        }

        *self
            .previous_focus_target
            .lock()
            .expect("previous_focus_target mutex poisoned") = previous;

        Ok(FocusTuiOutcome::TuiFocused)
    }

    fn clear_previous_focus_target(&self) {
        *self
            .previous_focus_target
            .lock()
            .expect("previous_focus_target mutex poisoned") = None;
    }
}
