pub mod settings;
pub use crate::settings::{
    OptionChoice, OptionPickerState, SettingsField, SettingsKeyOutcome, SettingsOptionCatalog,
    SettingsSection, SettingsState, VocabEditMode, VocabEditorState, handle_settings_key_event,
    render_settings_screen,
};

use std::io;
use std::sync::Arc;
use std::time::Duration;

use crossterm::event::{
    DisableFocusChange, EnableFocusChange, Event, EventStream, KeyCode, KeyEvent, KeyModifiers,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures_util::StreamExt;
use hypersession_core::{
    Agent, AgentCli, AgentStatus, ContextUsage, CtlRequest, FrontendCommand, FrontendError,
    FrontendOutcome, FrontendSnapshot, OrchestratorRole, RuntimeFrontend, SummarizerState,
    VoiceState, cmp_agents_by_attention_priority,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, Padding, Paragraph, Scrollbar, ScrollbarOrientation,
    ScrollbarState, Wrap,
};
use ratatui::{Frame, Terminal};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;
use tracing::error;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnField {
    Project,
    Cli,
    Prompt,
}

impl SpawnField {
    pub fn next(self) -> Self {
        match self {
            Self::Project => Self::Cli,
            Self::Cli => Self::Prompt,
            Self::Prompt => Self::Project,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Self::Project => Self::Prompt,
            Self::Cli => Self::Project,
            Self::Prompt => Self::Cli,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnForm {
    pub project: String,
    pub cli: AgentCli,
    pub prompt: String,
    pub active_field: SpawnField,
}

impl Default for SpawnForm {
    fn default() -> Self {
        Self {
            project: String::new(),
            cli: AgentCli::Omp,
            prompt: String::new(),
            active_field: SpawnField::Project,
        }
    }
}

impl SpawnForm {
    pub fn toggle_cli(&mut self) {
        self.cli = match self.cli {
            AgentCli::Omp => AgentCli::Agy,
            AgentCli::Agy => AgentCli::Omp,
        };
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpawnKeyOutcome {
    Continue,
    Cancel,
    Submit(SpawnForm),
}

pub fn handle_spawn_key_event(form: &mut SpawnForm, key: KeyEvent) -> SpawnKeyOutcome {
    match (key.code, key.modifiers) {
        (KeyCode::Esc, _) => SpawnKeyOutcome::Cancel,
        (KeyCode::Enter, _) => SpawnKeyOutcome::Submit(form.clone()),
        (KeyCode::Tab, _) => {
            form.active_field = form.active_field.next();
            SpawnKeyOutcome::Continue
        }
        (KeyCode::BackTab, _) => {
            form.active_field = form.active_field.prev();
            SpawnKeyOutcome::Continue
        }
        (KeyCode::Backspace, _) => {
            match form.active_field {
                SpawnField::Project => {
                    form.project.pop();
                }
                SpawnField::Prompt => {
                    form.prompt.pop();
                }
                SpawnField::Cli => form.toggle_cli(),
            }
            SpawnKeyOutcome::Continue
        }
        (KeyCode::Char(' '), _) if form.active_field == SpawnField::Cli => {
            form.toggle_cli();
            SpawnKeyOutcome::Continue
        }
        (KeyCode::Char(c), m) if m == KeyModifiers::NONE || m == KeyModifiers::SHIFT => {
            match form.active_field {
                SpawnField::Project => form.project.push(c),
                SpawnField::Prompt => form.prompt.push(c),
                SpawnField::Cli => {
                    if c == 'o' || c == 'O' {
                        form.cli = AgentCli::Omp;
                    } else if c == 'a' || c == 'A' {
                        form.cli = AgentCli::Agy;
                    }
                }
            }
            SpawnKeyOutcome::Continue
        }
        _ => SpawnKeyOutcome::Continue,
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct TuiState {
    pub selected_agent_index: usize,
    pub spawn_form: Option<SpawnForm>,
    pub settings: Option<SettingsState>,
    pub status_notice: Option<String>,
    /// `None` auto-follows the newest log lines at the bottom; `Some(offset)` pins scroll from top.
    pub log_scroll: Option<u16>,
}

/// Returns snapshot Agents sorted by the canonical attention-priority comparator
/// so rendering and keyboard selection always share the exact same order.
pub fn ordered_agents(snapshot: &FrontendSnapshot) -> Vec<&Agent> {
    let mut agents: Vec<&Agent> = snapshot.agents.iter().collect();
    agents.sort_by(|a, b| cmp_agents_by_attention_priority(a, b));
    agents
}

impl TuiState {
    pub fn clamp(&mut self, agent_count: usize) {
        if agent_count == 0 {
            self.selected_agent_index = 0;
        } else if self.selected_agent_index >= agent_count {
            self.selected_agent_index = agent_count - 1;
        }
    }

    pub fn move_up(&mut self, agent_count: usize) {
        if agent_count == 0 {
            self.selected_agent_index = 0;
            return;
        }
        self.clamp(agent_count);
        if self.selected_agent_index > 0 {
            self.selected_agent_index -= 1;
        }
    }

    pub fn move_down(&mut self, agent_count: usize) {
        if agent_count == 0 {
            self.selected_agent_index = 0;
            return;
        }
        self.clamp(agent_count);
        if self.selected_agent_index + 1 < agent_count {
            self.selected_agent_index += 1;
        }
    }

    pub fn scroll_log_up(&mut self, total_lines: usize, visible_rows: usize) {
        let max_scroll = total_lines.saturating_sub(visible_rows) as u16;
        let step = (visible_rows / 2).max(1) as u16;
        let current = self.log_scroll.unwrap_or(max_scroll);
        self.log_scroll = Some(current.saturating_sub(step));
    }

    pub fn scroll_log_down(&mut self, total_lines: usize, visible_rows: usize) {
        let max_scroll = total_lines.saturating_sub(visible_rows) as u16;
        let step = (visible_rows / 2).max(1) as u16;
        let current = self.log_scroll.unwrap_or(max_scroll);
        let next = current.saturating_add(step);
        if next >= max_scroll {
            self.log_scroll = None;
        } else {
            self.log_scroll = Some(next);
        }
    }

    pub fn selected_agent<'a>(&self, snapshot: &'a FrontendSnapshot) -> Option<&'a Agent> {
        ordered_agents(snapshot)
            .get(self.selected_agent_index)
            .copied()
    }

    pub fn selected_agent_id<'a>(&self, snapshot: &'a FrontendSnapshot) -> Option<&'a str> {
        self.selected_agent(snapshot).map(|w| w.id.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyAction {
    None,
    SelectPrevAgent,
    SelectNextAgent,
    FocusSelectedAgent,
    RestoreSelectedAgent,
    RestoreAllInterrupted,
    ArchiveSelectedAgent,
    OpenSpawnPrompt,
    OpenSettings,
    ScrollLogUp,
    ScrollLogDown,
    Ctl(CtlRequest),
    Quit,
}

pub fn handle_key_event(key: KeyEvent) -> KeyAction {
    match (key.code, key.modifiers) {
        (KeyCode::Char('q'), KeyModifiers::NONE)
        | (KeyCode::Char('c'), KeyModifiers::CONTROL) => KeyAction::Quit,
        (KeyCode::Char('m'), KeyModifiers::NONE) => KeyAction::Ctl(CtlRequest::ToggleMute),
        (KeyCode::Char('v'), KeyModifiers::NONE) => KeyAction::Ctl(CtlRequest::ToggleVoice),
        (KeyCode::Char(' '), KeyModifiers::NONE) => KeyAction::Ctl(CtlRequest::TogglePause),
        (KeyCode::Char('p'), KeyModifiers::NONE) => {
            KeyAction::Ctl(CtlRequest::SwitchProvider { provider: None })
        }
        (KeyCode::Char('n'), KeyModifiers::NONE) => KeyAction::OpenSpawnPrompt,
        (KeyCode::Char('r'), KeyModifiers::NONE) => KeyAction::RestoreSelectedAgent,
        (KeyCode::Char('R'), m) if m == KeyModifiers::SHIFT || m == KeyModifiers::NONE => {
            KeyAction::RestoreAllInterrupted
        }
        (KeyCode::Char('x'), KeyModifiers::NONE) => KeyAction::ArchiveSelectedAgent,
        (KeyCode::Char('s'), KeyModifiers::NONE) => KeyAction::OpenSettings,
        (KeyCode::PageUp, _) | (KeyCode::Char('['), KeyModifiers::NONE) => KeyAction::ScrollLogUp,
        (KeyCode::PageDown, _) | (KeyCode::Char(']'), KeyModifiers::NONE) => {
            KeyAction::ScrollLogDown
        }
        (KeyCode::Up, _)
        | (KeyCode::Left, _)
        | (KeyCode::Char('k'), KeyModifiers::NONE)
        | (KeyCode::Char('h'), KeyModifiers::NONE) => KeyAction::SelectPrevAgent,
        (KeyCode::Down, _)
        | (KeyCode::Right, _)
        | (KeyCode::Char('j'), KeyModifiers::NONE)
        | (KeyCode::Char('l'), KeyModifiers::NONE) => KeyAction::SelectNextAgent,
        (KeyCode::Enter, KeyModifiers::NONE) => KeyAction::FocusSelectedAgent,
        _ => KeyAction::None,
    }
}

/// Dispatches terminal lifecycle events (such as `Event::FocusLost`) through the frontend seam.
/// Handles a single main-screen key event against `snapshot`, updating `tui_state`
/// and dispatching any resulting `FrontendCommand`s through `frontend`.
/// Returns `true` if the user requested to quit.
pub async fn dispatch_main_key_event(
    key: KeyEvent,
    snapshot: &FrontendSnapshot,
    tui_state: &mut TuiState,
    frontend: &dyn RuntimeFrontend,
    log_visible_rows: usize,
) -> bool {
    tui_state.status_notice = None;
    match handle_key_event(key) {
        KeyAction::Quit => return true,
        KeyAction::SelectPrevAgent => {
            tui_state.move_up(snapshot.agents.len());
        }
        KeyAction::SelectNextAgent => {
            tui_state.move_down(snapshot.agents.len());
        }
        KeyAction::FocusSelectedAgent => {
            if let Some(agent_id) = tui_state.selected_agent_id(snapshot)
                && let Err(err) = frontend
                    .execute(FrontendCommand::SwitchFocus {
                        agent_id: agent_id.to_string(),
                    })
                    .await
            {
                error!(%err, agent_id, "failed to switch focus from TUI");
                tui_state.status_notice = Some(format!("Focus error: {err}"));
            }
        }
        KeyAction::RestoreSelectedAgent => {
            if let Some(agent) = tui_state.selected_agent(snapshot) {
                if agent.status != AgentStatus::Interrupted {
                    tui_state.status_notice = Some(format!("{} is not interrupted", agent.name));
                } else {
                    match frontend
                        .execute(FrontendCommand::RestoreAgent {
                            agent_id: agent.id.clone(),
                            resume_turn: None,
                            prompt: None,
                            focus: true,
                        })
                        .await
                    {
                        Ok(FrontendOutcome::AgentRestored { agent }) => {
                            tui_state.status_notice = Some(format!("Restored {}", agent.name));
                        }
                        Ok(_) => {
                            tui_state.status_notice = Some(format!("Restored {}", agent.name));
                        }
                        Err(err) => {
                            error!(%err, agent_id = %agent.id, "failed to restore agent from TUI");
                            tui_state.status_notice = Some(format!("Restore error: {err}"));
                        }
                    }
                }
            }
        }
        KeyAction::RestoreAllInterrupted => {
            match frontend
                .execute(FrontendCommand::RestoreAllAgents {
                    resume_turn: None,
                    prompt: None,
                })
                .await
            {
                Ok(FrontendOutcome::AgentsRestored { restored, failed }) => {
                    tui_state.status_notice = if failed.is_empty() {
                        Some(format!("Restored {} interrupted agent(s)", restored.len()))
                    } else {
                        Some(format!(
                            "Restored {}, failed {}",
                            restored.len(),
                            failed.len()
                        ))
                    };
                }
                Ok(_) => {
                    tui_state.status_notice = Some("Restored interrupted agents".to_string());
                }
                Err(err) => {
                    error!(%err, "failed to restore all interrupted agents from TUI");
                    tui_state.status_notice = Some(format!("Restore all error: {err}"));
                }
            }
        }
        KeyAction::ArchiveSelectedAgent => {
            if let Some(agent) = tui_state.selected_agent(snapshot) {
                match frontend
                    .execute(FrontendCommand::ArchiveAgent {
                        agent_id: agent.id.clone(),
                        force: false,
                    })
                    .await
                {
                    Ok(FrontendOutcome::AgentArchived { agent }) => {
                        tui_state.status_notice = Some(format!("Archived {}", agent.name));
                    }
                    Ok(_) => {
                        tui_state.status_notice = Some(format!("Archived {}", agent.name));
                    }
                    Err(err) => {
                        error!(%err, agent_id = %agent.id, "failed to archive agent from TUI");
                        tui_state.status_notice = Some(format!("Archive error: {err}"));
                    }
                }
            }
        }
        KeyAction::OpenSpawnPrompt => {
            tui_state.spawn_form = Some(SpawnForm::default());
        }
        KeyAction::OpenSettings => match frontend.execute(FrontendCommand::LoadSettings).await {
            Ok(FrontendOutcome::SettingsLoaded { config }) => {
                tui_state.settings = Some(SettingsState::new(config));
            }
            Ok(_) => {
                tui_state.status_notice =
                    Some("Settings load returned unexpected outcome".to_string());
            }
            Err(err) => {
                error!(%err, "failed to load settings from TUI");
                tui_state.status_notice = Some(format!("Settings load failed: {err}"));
            }
        },
        KeyAction::ScrollLogUp => {
            let total = snapshot.messages.len() + snapshot.streaming_messages.len();
            tui_state.scroll_log_up(total, log_visible_rows);
        }
        KeyAction::ScrollLogDown => {
            let total = snapshot.messages.len() + snapshot.streaming_messages.len();
            tui_state.scroll_log_down(total, log_visible_rows);
        }
        KeyAction::Ctl(req) => {
            let _ = frontend
                .execute(FrontendCommand::Ctl { request: req })
                .await;
        }
        KeyAction::None => {}
    }
    false
}

pub async fn handle_terminal_event(
    event: &Event,
    frontend: &dyn RuntimeFrontend,
) -> Result<(), FrontendError> {
    if matches!(event, Event::FocusLost) {
        let _ = frontend.execute(FrontendCommand::TuiFocusLost).await?;
    }
    Ok(())
}

/// Result sent back from background settings option discovery tasks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsDiscoveryEvent {
    pub generation: u64,
    pub result: Result<SettingsOptionCatalog, String>,
}

/// Starts a non-blocking background `FrontendCommand::DiscoverSettingsOptions` call
/// for the currently open Settings screen, returning the monotonic generation ID if started.
pub fn start_settings_discovery(
    tui_state: &mut TuiState,
    frontend: Arc<dyn RuntimeFrontend>,
    tx: &mpsc::UnboundedSender<SettingsDiscoveryEvent>,
) -> Option<u64> {
    let settings = tui_state.settings.as_mut()?;
    let generation = settings.begin_discovery();
    let config = settings.config.clone();
    let tx = tx.clone();
    tokio::spawn(async move {
        let result = match frontend
            .execute(FrontendCommand::DiscoverSettingsOptions { config })
            .await
        {
            Ok(FrontendOutcome::SettingsOptionsDiscovered { options }) => Ok(options),
            Ok(_) => Err("unexpected outcome for settings option discovery".to_string()),
            Err(err) => Err(err.to_string()),
        };
        let _ = tx.send(SettingsDiscoveryEvent { generation, result });
    });
    Some(generation)
}

/// Applies a completed background discovery result to the open Settings screen,
/// ignoring stale generations or results arriving after Settings was closed.
pub fn apply_settings_discovery_event(
    tui_state: &mut TuiState,
    event: SettingsDiscoveryEvent,
) -> bool {
    let Some(settings) = tui_state.settings.as_mut() else {
        return false;
    };
    match event.result {
        Ok(catalog) => settings.apply_discovered_catalog(event.generation, catalog),
        Err(_) => {
            settings.finish_discovery_error(event.generation);
            false
        }
    }
}

/// Handles a key event while the Settings screen is open, dispatching save and
/// background discovery refresh actions through `frontend`.
pub async fn handle_settings_screen_key(
    tui_state: &mut TuiState,
    key: KeyEvent,
    frontend: &Arc<dyn RuntimeFrontend>,
    discovery_tx: &mpsc::UnboundedSender<SettingsDiscoveryEvent>,
) {
    let outcome = match tui_state.settings.as_mut() {
        Some(settings) => handle_settings_key_event(settings, key),
        None => return,
    };
    match outcome {
        SettingsKeyOutcome::Continue => {}
        SettingsKeyOutcome::Cancel => {
            tui_state.settings = None;
            tui_state.status_notice = None;
        }
        SettingsKeyOutcome::RefreshOptions => {
            let _ = start_settings_discovery(tui_state, frontend.clone(), discovery_tx);
        }
        SettingsKeyOutcome::Save(updated, notice) => {
            match frontend
                .execute(FrontendCommand::SaveSettings { config: updated })
                .await
            {
                Ok(_) => {
                    tui_state.settings = None;
                    tui_state.status_notice = Some(notice);
                }
                Err(err) => {
                    error!(%err, "failed to save settings from TUI");
                    if let Some(settings) = tui_state.settings.as_mut() {
                        settings.error = Some(err.to_string());
                    }
                }
            }
        }
    }
}

pub async fn run_tui(frontend: Arc<dyn RuntimeFrontend>) -> io::Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableFocusChange)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut sigint = signal(SignalKind::interrupt())?;
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut rev_rx = frontend.subscribe();
    let mut events = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    let mut tui_state = TuiState::default();
    let (discovery_tx, mut discovery_rx) = mpsc::unbounded_channel::<SettingsDiscoveryEvent>();

    let res: io::Result<()> = async {
        loop {
            let snapshot = frontend.snapshot();
            tui_state.clamp(snapshot.agents.len());
            terminal.draw(|frame| render_snapshot_with_state(frame, &snapshot, &tui_state))?;

            tokio::select! {
                _ = sigint.recv() => break,
                _ = sigterm.recv() => break,
                _ = tick.tick() => {}
                _ = rev_rx.changed() => {}
                Some(ev) = discovery_rx.recv() => {
                    let _ = apply_settings_discovery_event(&mut tui_state, ev);
                }
                maybe_ev = events.next() => {
                    match maybe_ev {
                        Some(Ok(Event::Key(key))) => {
                            if tui_state.settings.is_some() {
                                handle_settings_screen_key(
                                    &mut tui_state,
                                    key,
                                    &frontend,
                                    &discovery_tx,
                                )
                                .await;
                                continue;
                            }

                            if let Some(form) = tui_state.spawn_form.as_mut() {
                                match handle_spawn_key_event(form, key) {
                                    SpawnKeyOutcome::Continue => {}
                                    SpawnKeyOutcome::Cancel => {
                                        tui_state.spawn_form = None;
                                        tui_state.status_notice = None;
                                    }
                                    SpawnKeyOutcome::Submit(submitted) => {
                                        tui_state.spawn_form = None;
                                        let project = submitted.project.trim().to_string();
                                        if project.is_empty() {
                                            tui_state.status_notice =
                                                Some("Spawn cancelled: empty project".to_string());
                                        } else {
                                            let prompt = if submitted.prompt.trim().is_empty() {
                                                None
                                            } else {
                                                Some(submitted.prompt.trim().to_string())
                                            };
                                            let cmd = FrontendCommand::SpawnAgent {
                                                project,
                                                name: None,
                                                model: None,
                                                cli: Some(submitted.cli),
                                                prompt,
                                                use_worktree: None,
                                                branch_name: None,
                                                base_branch: None,
                                                focus: true,
                                            };
                                            match frontend.execute(cmd).await {
                                                Ok(FrontendOutcome::AgentSpawned { agent }) => {
                                                    tui_state.status_notice =
                                                        Some(format!("Spawned {}", agent.name));
                                                }
                                                Ok(_) => {
                                                    tui_state.status_notice =
                                                        Some("Spawned agent".to_string());
                                                }
                                                Err(err) => {
                                                    error!(%err, "failed to spawn agent from TUI");
                                                    tui_state.status_notice =
                                                        Some(format!("Spawn error: {err}"));
                                                }
                                            }
                                        }
                                    }
                                }
                                continue;
                            }

                            let log_visible_rows = terminal
                                .size()
                                .map(|s| {
                                    let body_h = s.height.saturating_sub(5) as usize;
                                    let log_h = if s.width >= SIDE_BY_SIDE_MIN_WIDTH {
                                        body_h
                                    } else {
                                        body_h / 2
                                    };
                                    log_h.saturating_sub(2).max(4)
                                })
                                .unwrap_or(16);
                            let was_settings_open = tui_state.settings.is_some();
                            if dispatch_main_key_event(
                                key,
                                &snapshot,
                                &mut tui_state,
                                frontend.as_ref(),
                                log_visible_rows,
                            )
                            .await
                            {
                                break;
                            }
                            if !was_settings_open && tui_state.settings.is_some() {
                                let _ = start_settings_discovery(
                                    &mut tui_state,
                                    frontend.clone(),
                                    &discovery_tx,
                                );
                            }
                        }
                        Some(Ok(ev)) => {
                            if let Err(err) = handle_terminal_event(&ev, frontend.as_ref()).await {
                                error!(%err, "failed to handle terminal event");
                            }
                        }
                        Some(Err(err)) => return Err(err),
                        None => break,
                    }
                }
            }
        }
        Ok(())
    }
    .await;

    let _ = disable_raw_mode();
    let _ = execute!(
        terminal.backend_mut(),
        DisableFocusChange,
        LeaveAlternateScreen
    );
    let _ = terminal.show_cursor();
    res
}

pub fn render_snapshot(frame: &mut Frame<'_>, snapshot: &FrontendSnapshot) {
    let default_state = TuiState::default();
    render_snapshot_with_state(frame, snapshot, &default_state);
}

const SIDE_BY_SIDE_MIN_WIDTH: u16 = 100;
const TWO_COL_CARD_MIN_INNER_WIDTH: u16 = 54;

pub fn render_snapshot_with_state(
    frame: &mut Frame<'_>,
    snapshot: &FrontendSnapshot,
    state: &TuiState,
) {
    let outer = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(frame.area());

    render_status_bar(frame, outer[0], snapshot);
    render_telemetry_bar(frame, outer[1], snapshot);

    if let Some(settings) = &state.settings {
        let body = Rect::new(
            outer[1].x,
            outer[1].y,
            outer[1].width,
            outer[1].height.saturating_add(outer[2].height),
        );
        render_settings_screen(frame, body, settings);
        render_footer(frame, outer[3], snapshot, state);
        return;
    }

    let body = if frame.area().width >= SIDE_BY_SIDE_MIN_WIDTH {
        Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(60), Constraint::Percentage(40)])
            .split(outer[2])
    } else {
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(outer[2])
    };

    render_agents_pane(frame, body[0], snapshot, state);
    render_orchestrator_pane(frame, body[1], snapshot, state);
    render_footer(frame, outer[3], snapshot, state);

    if let Some(form) = &state.spawn_form {
        render_spawn_modal(frame, form);
    }
}

pub fn format_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 10_000 {
        format!("{}k", (tokens + 500) / 1_000)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

fn context_usage_color(pct: f64) -> Color {
    if pct >= 85.0 {
        Color::Red
    } else if pct >= 60.0 {
        Color::Yellow
    } else {
        Color::Green
    }
}

fn context_progress_bar(pct: f64, width: usize) -> (String, String) {
    let clamped = pct.clamp(0.0, 100.0);
    let filled = ((clamped / 100.0) * width as f64).round() as usize;
    let filled = filled.min(width);
    let empty = width.saturating_sub(filled);
    ("█".repeat(filled), "░".repeat(empty))
}

fn summarizer_badge(state: SummarizerState) -> (&'static str, &'static str, Color) {
    match state {
        SummarizerState::Up => ("●", "SUM:UP", Color::Green),
        SummarizerState::Working => ("◉", "SUM:WORKING", Color::Cyan),
        SummarizerState::Down => ("○", "SUM:DOWN", Color::Yellow),
        SummarizerState::Error => ("✗", "SUM:ERROR", Color::Red),
    }
}

fn render_telemetry_bar(frame: &mut Frame<'_>, area: Rect, snapshot: &FrontendSnapshot) {
    let (dot, label, color) = summarizer_badge(snapshot.status.summarizer_state);
    // "│ " (2) + "{dot} " (2) + label + " " (1)
    let badge_width = (2 + 2 + label.len() + 1).min(area.width as usize) as u16;
    let bar_chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Min(0), Constraint::Length(badge_width)])
        .split(area);

    render_context_window_bar(frame, bar_chunks[0], snapshot.status.context_usage.as_ref());

    let badge = Paragraph::new(Line::from(vec![
        Span::styled("│ ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            format!("{dot} {label} "),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ),
    ]))
    .alignment(Alignment::Right);
    frame.render_widget(badge, bar_chunks[1]);
}

fn render_context_window_bar(frame: &mut Frame<'_>, area: Rect, usage: Option<&ContextUsage>) {
    let bar_width: usize = if area.width >= 90 { 24 } else if area.width >= 60 { 16 } else { 10 };

    let line = match usage {
        Some(ctx) => {
            let used_str = format_tokens(ctx.used_tokens);
            let mut spans = vec![Span::styled(
                " CTX ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )];

            if let (Some(limit), Some(pct)) = (ctx.limit_tokens, ctx.usage_percent()) {
                let color = context_usage_color(pct);
                let (filled, empty) = context_progress_bar(pct, bar_width);
                let limit_str = format_tokens(limit);
                spans.push(Span::styled("[", Style::default().fg(Color::DarkGray)));
                spans.push(Span::styled(filled, Style::default().fg(color)));
                spans.push(Span::styled(empty, Style::default().fg(Color::DarkGray)));
                spans.push(Span::styled("] ", Style::default().fg(Color::DarkGray)));
                spans.push(Span::styled(
                    format!("{used_str} / {limit_str}"),
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                ));
                spans.push(Span::styled(
                    format!(" ({pct:.0}%)"),
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                ));
            } else {
                spans.push(Span::styled(
                    format!("{used_str} tokens"),
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                ));
                spans.push(Span::styled(" (—%)", Style::default().fg(Color::DarkGray)));
            }

            if area.width >= 72 && (ctx.prompt_tokens > 0 || ctx.response_tokens > 0) {
                spans.push(Span::styled(
                    format!(
                        "  in:{} out:{}",
                        format_tokens(ctx.prompt_tokens),
                        format_tokens(ctx.response_tokens)
                    ),
                    Style::default().fg(Color::DarkGray),
                ));
            }
            Line::from(spans)
        }
        None => {
            let (_, empty) = context_progress_bar(0.0, bar_width);
            Line::from(vec![
                Span::styled(
                    " CTX ",
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!("[{empty}] "), Style::default().fg(Color::DarkGray)),
                Span::styled(
                    "Context window: — (—%)",
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::ITALIC),
                ),
            ])
        }
    };

    frame.render_widget(Paragraph::new(line), area);
}

fn render_footer(
    frame: &mut Frame<'_>,
    area: Rect,
    snapshot: &FrontendSnapshot,
    state: &TuiState,
) {
    let line = if let Some(settings) = &state.settings {
        if settings.is_vocab_typing() {
            Line::from(vec![
                hint_key(" Enter"),
                hint_desc(":confirm term "),
                hint_key("Ctrl+U"),
                hint_desc(":clear "),
                hint_key("Ctrl+S"),
                hint_desc(":save "),
                hint_key("Esc"),
                hint_desc(":cancel input"),
            ])
        } else if settings.is_vocab_editor_open() {
            Line::from(vec![
                hint_key(" j/k"),
                hint_desc(":nav "),
                hint_key("a"),
                hint_desc(":add "),
                hint_key("e"),
                hint_desc(":edit "),
                hint_key("d"),
                hint_desc(":delete "),
                hint_key("Enter"),
                hint_desc(":apply "),
                hint_key("Ctrl+S"),
                hint_desc(":save "),
                hint_key("Esc"),
                hint_desc(":cancel"),
            ])
        } else if settings.is_option_picker_open() {
            let mut spans = vec![
                hint_key(" j/k"),
                hint_desc(":nav "),
                hint_key("Enter"),
                hint_desc(":select "),
            ];
            if !settings.is_option_picker_strict() {
                spans.push(hint_key("e"));
                spans.push(hint_desc(":custom "));
            }
            spans.extend([
                hint_key("Ctrl+S"),
                hint_desc(":save "),
                hint_key("Esc"),
                hint_desc(":cancel"),
            ]);
            Line::from(spans)
        } else if settings.is_editing() {
            Line::from(vec![
                hint_key(" Enter"),
                hint_desc(":apply "),
                hint_key("Ctrl+U"),
                hint_desc(":clear "),
                hint_key("Ctrl+S"),
                hint_desc(":save "),
                hint_key("Esc"),
                hint_desc(":cancel edit"),
            ])
        } else {
            Line::from(vec![
                hint_key(" j/k"),
                hint_desc(":nav "),
                hint_key("←/→"),
                hint_desc(":cycle "),
                hint_key("Space"),
                hint_desc(":choose/edit "),
                hint_key("e"),
                hint_desc(":type "),
                hint_key("r"),
                hint_desc(":refresh "),
                hint_key("Tab"),
                hint_desc(":section "),
                hint_key("Enter/Ctrl+S"),
                hint_desc(":save "),
                hint_key("Esc"),
                hint_desc(":cancel"),
            ])
        }
    } else if state.spawn_form.is_some() {
        Line::from(vec![
            hint_key(" Tab"),
            hint_desc(":field  "),
            hint_key("Space"),
            hint_desc(":omp/agy  "),
            hint_key("Enter"),
            hint_desc(":spawn  "),
            hint_key("Esc"),
            hint_desc(":cancel"),
        ])
    } else if let Some(note) = &state.status_notice {
        Line::from(Span::styled(
            format!(" ● {note} "),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ))
    } else {
        let space_desc = if snapshot.status.voice_enabled {
            ":pause "
        } else {
            ":resume "
        };
        Line::from(vec![
            hint_key(" j/k"),
            hint_desc(":sel "),
            hint_key("⏎"),
            hint_desc(":focus "),
            hint_key("n"),
            hint_desc(":new "),
            hint_key("r"),
            hint_desc(":restore "),
            hint_key("R"),
            hint_desc(":restore all "),
            hint_key("x"),
            hint_desc(":archive "),
            hint_key("[/]"),
            hint_desc(":scr "),
            hint_key("Space"),
            hint_desc(space_desc),
            hint_key("p"),
            hint_desc(":prov "),
            hint_key("s"),
            hint_desc(":settings "),
            hint_key("q"),
            hint_desc(":quit"),
        ])
    };
    frame.render_widget(Paragraph::new(line), area);
}

fn hint_key(label: &'static str) -> Span<'static> {
    Span::styled(
        label,
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    )
}

fn hint_desc(label: &'static str) -> Span<'static> {
    Span::styled(label, Style::default().fg(Color::DarkGray))
}

fn render_spawn_modal(frame: &mut Frame<'_>, form: &SpawnForm) {
    let area = frame.area();
    let popup_w = area.width.saturating_sub(8).clamp(28, 72);
    let popup_h = 9u16.min(area.height);
    let x = area.x + (area.width.saturating_sub(popup_w)) / 2;
    let y = area.y + (area.height.saturating_sub(popup_h)) / 2;
    let rect = Rect::new(x, y, popup_w, popup_h);

    let mark = |field: SpawnField, label: &str, value: &str, is_text: bool| {
        let active = form.active_field == field;
        let prefix = if active { "▸ " } else { "  " };
        let label_style = if active {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        let value_style = if active {
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        };
        let mut spans = vec![
            Span::styled(format!("{prefix}{label:<8} "), label_style),
            Span::styled(value.to_string(), value_style),
        ];
        if active && is_text {
            spans.push(Span::styled("▌", Style::default().fg(Color::Cyan)));
        }
        Line::from(spans)
    };

    let lines = vec![
        mark(SpawnField::Project, "Project:", &form.project, true),
        mark(SpawnField::Cli, "CLI:", form.cli.as_str(), false),
        mark(SpawnField::Prompt, "Prompt:", &form.prompt, true),
        Line::from(""),
        Line::from(Span::styled(
            "Enter: spawn · Space: toggle CLI · Tab: next · Esc: cancel",
            Style::default().fg(Color::DarkGray),
        )),
    ];

    let modal = Paragraph::new(lines).wrap(Wrap { trim: false }).block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::Cyan))
            .padding(Padding::horizontal(1))
            .title(Span::styled(
                " Quick Spawn Agent ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )),
    );
    frame.render_widget(Clear, rect);
    frame.render_widget(modal, rect);
}

fn render_status_bar(frame: &mut Frame<'_>, area: Rect, snapshot: &FrontendSnapshot) {
    let st = &snapshot.status;
    let (voice_dot, voice_label, voice_color) = match st.voice_state {
        VoiceState::Off => ("⏸", "PAUSED", Color::Yellow),
        VoiceState::Standby => ("◐", "STANDBY", Color::Yellow),
        VoiceState::Listening => ("●", "LISTENING", Color::Green),
        VoiceState::Speaking => ("◉", "SPEAKING", Color::Cyan),
        VoiceState::Error => ("✗", "ERROR", Color::Red),
    };

    let (mic_text, mic_color) = if st.voice_enabled && st.muted && st.ptt_active {
        ("MIC:PTT", Color::Yellow)
    } else if !st.voice_enabled || st.muted {
        ("MIC:OFF", Color::Red)
    } else {
        ("MIC:ON", Color::Green)
    };
    let aec_text = if st.aec_enabled { "AEC:ON" } else { "AEC:OFF" };
    let aec_color = if st.aec_enabled {
        Color::Green
    } else {
        Color::Red
    };
    let q_color = if st.attention_count > 0 {
        Color::Yellow
    } else {
        Color::DarkGray
    };

    let sep = || Span::styled(" │ ", Style::default().fg(Color::DarkGray));

    let mut spans = vec![
        Span::styled(
            " HYPERSESSION",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        sep(),
        Span::styled(
            format!("{voice_dot} {voice_label}"),
            Style::default()
                .fg(voice_color)
                .add_modifier(Modifier::BOLD),
        ),
        sep(),
        Span::styled(
            st.provider.as_str(),
            Style::default()
                .fg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
        ),
        sep(),
        Span::styled(
            mic_text,
            Style::default().fg(mic_color).add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(aec_text, Style::default().fg(aec_color)),
        sep(),
        Span::styled(
            format!("A:{}", st.agent_count),
            Style::default().fg(Color::White),
        ),
        Span::raw(" "),
        Span::styled(
            format!("Q:{}", st.attention_count),
            Style::default().fg(q_color).add_modifier(Modifier::BOLD),
        ),
    ];

    if let Some(focused_id) = st.focused_agent_id.as_deref()
        && let Some(w) = snapshot.agents.iter().find(|w| w.id == focused_id)
    {
        spans.push(sep());
        spans.push(Span::styled(
            format!("★ {}", w.name),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    }

    let border_color = match st.voice_state {
        VoiceState::Listening => Color::Green,
        VoiceState::Speaking => Color::Cyan,
        VoiceState::Error => Color::Red,
        _ => Color::DarkGray,
    };

    let bar = Paragraph::new(Line::from(spans)).block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(border_color)),
    );
    frame.render_widget(bar, area);
}

fn wrap_text(text: &str, max_width: usize) -> Vec<String> {
    let width = max_width.max(1);
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut current_len = 0usize;

    for word in text.split_whitespace() {
        let word_len = word.chars().count();
        if !current.is_empty() && current_len + 1 + word_len <= width {
            current.push(' ');
            current.push_str(word);
            current_len += 1 + word_len;
            continue;
        }
        if !current.is_empty() {
            lines.push(std::mem::take(&mut current));
        }
        if word_len <= width {
            current.push_str(word);
            current_len = word_len;
        } else {
            let mut chunk = String::new();
            let mut chunk_len = 0usize;
            for ch in word.chars() {
                if chunk_len == width {
                    lines.push(chunk);
                    chunk = String::new();
                    chunk_len = 0;
                }
                chunk.push(ch);
                chunk_len += 1;
            }
            current = chunk;
            current_len = chunk_len;
        }
    }

    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

fn agent_status_emoji(status: AgentStatus) -> &'static str {
    match status {
        AgentStatus::NeedsInput => "🔔",
        AgentStatus::Failed => "❌",
        AgentStatus::Interrupted => "🛑",
        AgentStatus::Completed => "✅",
        AgentStatus::Running => "🚀",
        AgentStatus::Idle => "💤",
        AgentStatus::Archived => "📦",
    }
}

fn agent_status_color(status: AgentStatus) -> Color {
    match status {
        AgentStatus::NeedsInput => Color::Yellow,
        AgentStatus::Failed => Color::Red,
        AgentStatus::Interrupted => Color::Magenta,
        AgentStatus::Completed => Color::Cyan,
        AgentStatus::Running => Color::Green,
        AgentStatus::Idle | AgentStatus::Archived => Color::DarkGray,
    }
}

fn agent_status_fallback_label(status: AgentStatus) -> &'static str {
    match status {
        AgentStatus::NeedsInput => "needs input",
        AgentStatus::Failed => "failed",
        AgentStatus::Interrupted => "interrupted",
        AgentStatus::Completed => "completed",
        AgentStatus::Running => "running",
        AgentStatus::Idle => "idle",
        AgentStatus::Archived => "archived",
    }
}

fn build_agent_card<'a>(
    agent: &'a Agent,
    is_focused: bool,
    is_selected: bool,
    card_width: u16,
) -> (Block<'a>, Vec<Line<'a>>, u16) {
    let (border_type, border_style) = if is_selected {
        (
            BorderType::Thick,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        (
            BorderType::Rounded,
            Style::default().fg(agent_status_color(agent.status)),
        )
    };

    let name_style = if is_focused {
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD)
    };

    let mut left_spans = vec![Span::raw(" ")];
    if is_selected {
        left_spans.push(Span::styled(
            "▸ ",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
    }
    left_spans.push(Span::raw(format!("{} ", agent_status_emoji(agent.status))));
    if is_focused {
        left_spans.push(Span::styled(
            "★ ",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    }
    left_spans.push(Span::styled(agent.name.as_str(), name_style));

    if agent.status == AgentStatus::Interrupted {
        left_spans.push(Span::styled(
            " INTERRUPTED",
            Style::default()
                .fg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
        ));
        if let Some(prev) = agent.previous_status {
            let prior_text = format!(" (was {})", prev.as_str());
            let current_w = Line::from(left_spans.clone()).width();
            if current_w + prior_text.len() + 1 <= card_width.saturating_sub(2) as usize {
                left_spans.push(Span::styled(
                    prior_text,
                    Style::default().fg(Color::DarkGray),
                ));
            }
        }
    }
    left_spans.push(Span::raw(" "));
    let left_line = Line::from(left_spans);

    let mut card_block = Block::default()
        .borders(Borders::ALL)
        .border_type(border_type)
        .border_style(border_style)
        .padding(Padding::horizontal(1))
        .title_top(left_line.clone());

    if let Some(branch) = agent.branch_name.as_deref().filter(|b| !b.is_empty()) {
        let branch_label = format!(" [{branch}] ");
        let branch_span = Span::styled(branch_label.clone(), Style::default().fg(Color::DarkGray));
        let branch_line = Line::from(branch_span).alignment(Alignment::Right);
        if left_line.width() + branch_label.len() <= card_width.saturating_sub(2) as usize {
            card_block = card_block.title_top(branch_line);
        } else {
            card_block = card_block.title_bottom(branch_line);
        }
    }

    let body_width = card_width.saturating_sub(4).max(1) as usize;
    let mut body_lines: Vec<Line<'a>> = Vec::new();

    if let Some(session_name) = agent
        .session_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != agent.name)
    {
        for wrapped in wrap_text(session_name, body_width) {
            body_lines.push(Line::from(Span::styled(
                wrapped,
                Style::default().fg(Color::Cyan),
            )));
        }
    }

    if let Some(summary) = agent
        .last_summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        for wrapped in wrap_text(summary, body_width) {
            body_lines.push(Line::from(Span::styled(
                wrapped,
                Style::default().fg(Color::Gray),
            )));
        }
    }

    if let Some(needs) = agent
        .needs_from_user
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let needs_width = body_width.saturating_sub(2).max(1);
        let needs_color = if agent.status == AgentStatus::NeedsInput {
            Color::Yellow
        } else {
            Color::DarkGray
        };
        for (idx, wrapped) in wrap_text(needs, needs_width).into_iter().enumerate() {
            let prefix = if idx == 0 { "↳ " } else { "  " };
            body_lines.push(Line::from(Span::styled(
                format!("{prefix}{wrapped}"),
                Style::default().fg(needs_color),
            )));
        }
    }

    if body_lines.is_empty() {
        body_lines.push(Line::from(Span::styled(
            agent_status_fallback_label(agent.status),
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
        )));
    }

    let card_height = (body_lines.len() as u16).saturating_add(2);
    (card_block, body_lines, card_height)
}

fn render_agents_pane(
    frame: &mut Frame<'_>,
    area: Rect,
    snapshot: &FrontendSnapshot,
    state: &TuiState,
) {
    let focused_id = snapshot.status.focused_agent_id.as_deref();
    let ordered = ordered_agents(snapshot);
    let running_count = ordered
        .iter()
        .filter(|w| w.status == AgentStatus::Running)
        .count();

    let title = format!(" Agents ({}) ", ordered.len());
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::DarkGray))
        .padding(Padding::horizontal(1))
        .title(Span::styled(
            title,
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ));
    if running_count > 0 && area.width >= 30 {
        block = block.title(
            Line::from(Span::styled(
                format!(" 🚀 {running_count} running "),
                Style::default().fg(Color::Green),
            ))
            .alignment(Alignment::Right),
        );
    }

    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    if ordered.is_empty() {
        let empty = Paragraph::new(Line::from(Span::styled(
            "  No active agents — press 'n' to spawn",
            Style::default().fg(Color::DarkGray),
        )));
        frame.render_widget(empty, inner);
        return;
    }

    let selected_idx = state.selected_agent_index.min(ordered.len() - 1);
    let cols = if inner.width >= TWO_COL_CARD_MIN_INNER_WIDTH && ordered.len() > 1 {
        2
    } else {
        1
    };
    let (left_w, right_w, right_x) = if cols == 2 {
        let col_gap = 1u16;
        let lw = inner.width.saturating_sub(col_gap) / 2;
        let rw = inner.width.saturating_sub(col_gap).saturating_sub(lw);
        (lw, rw, inner.x.saturating_add(lw).saturating_add(col_gap))
    } else {
        (inner.width, 0, inner.x)
    };

    let mut rows: Vec<(
        (Block<'_>, Vec<Line<'_>>),
        Option<(Block<'_>, Vec<Line<'_>>)>,
        u16,
    )> = Vec::new();
    let mut row_heights: Vec<u16> = Vec::new();
    let mut row_tops: Vec<u16> = Vec::new();
    let mut total_h: u16 = 0;

    for (row_idx, chunk) in ordered.chunks(cols).enumerate() {
        let left_agent_idx = row_idx * cols;
        let left_agent = chunk[0];
        let (left_block, left_lines, left_h) = build_agent_card(
            left_agent,
            focused_id == Some(left_agent.id.as_str()),
            left_agent_idx == selected_idx,
            left_w,
        );

        let (right_card, right_h) = if let Some(right_agent) = chunk.get(1) {
            let right_agent_idx = left_agent_idx + 1;
            let (rb, rl, rh) = build_agent_card(
                right_agent,
                focused_id == Some(right_agent.id.as_str()),
                right_agent_idx == selected_idx,
                right_w,
            );
            (Some((rb, rl)), rh)
        } else {
            (None, 0)
        };

        let row_h = left_h.max(right_h);
        row_tops.push(total_h);
        row_heights.push(row_h);
        total_h = total_h.saturating_add(row_h);
        rows.push(((left_block, left_lines), right_card, row_h));
    }

    let selected_row = selected_idx / cols;
    let sel_bottom = row_tops[selected_row].saturating_add(row_heights[selected_row]);
    let mut first_row = selected_row;
    for r in 0..=selected_row {
        if sel_bottom.saturating_sub(row_tops[r]) <= inner.height {
            first_row = r;
            break;
        }
    }

    let mut cur_y = inner.y;
    let bottom_y = inner.y.saturating_add(inner.height);
    for (r, ((left_block, left_lines), right_card, row_h)) in
        rows.into_iter().enumerate().skip(first_row)
    {
        if cur_y >= bottom_y {
            break;
        }
        let rem = bottom_y.saturating_sub(cur_y);
        if r > first_row && rem < 3 {
            break;
        }
        let draw_h = row_h.min(rem);
        let left_rect = Rect::new(inner.x, cur_y, left_w, draw_h);
        frame.render_widget(Paragraph::new(Text::from(left_lines)).block(left_block), left_rect);

        if let Some((right_block, right_lines)) = right_card {
            let right_rect = Rect::new(right_x, cur_y, right_w, draw_h);
            frame.render_widget(
                Paragraph::new(Text::from(right_lines)).block(right_block),
                right_rect,
            );
        }

        cur_y = cur_y.saturating_add(draw_h);
    }

    if total_h > inner.height {
        let max_scroll = total_h.saturating_sub(inner.height) as usize;
        let position = (row_tops[first_row] as usize).min(max_scroll);
        let mut scrollbar_state = ScrollbarState::new(max_scroll).position(position);
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .thumb_style(Style::default().fg(Color::Cyan))
            .track_style(Style::default().fg(Color::DarkGray));
        frame.render_stateful_widget(
            scrollbar,
            Rect::new(
                area.x,
                area.y.saturating_add(1),
                area.width,
                area.height.saturating_sub(2),
            ),
            &mut scrollbar_state,
        );
    }
}

fn short_hhmm(iso: &str) -> Option<&str> {
    let (_, time_part) = iso.split_once('T')?;
    time_part.get(..5)
}

fn wrapped_line_count(lines: &[Line<'_>], width: usize) -> usize {
    let w = width.max(1);
    lines
        .iter()
        .map(|line| {
            let line_w = line.width();
            if line_w == 0 {
                1
            } else {
                line_w.div_ceil(w)
            }
        })
        .sum()
}

fn render_orchestrator_pane(
    frame: &mut Frame<'_>,
    area: Rect,
    snapshot: &FrontendSnapshot,
    state: &TuiState,
) {
    let is_streaming = !snapshot.streaming_messages.is_empty();
    let total_messages = snapshot.messages.len() + snapshot.streaming_messages.len();
    let text: Vec<Line<'_>> = if total_messages == 0 {
        let empty_hint = if !snapshot.status.voice_enabled {
            "Paused (mic off, voice disconnected). Press Space to resume."
        } else {
            "No orchestrator messages yet. Speak to start, or press Space to pause."
        };
        vec![Line::from(Span::styled(
            empty_hint,
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
        ))]
    } else {
        let mut lines = Vec::with_capacity(total_messages);
        for m in &snapshot.messages {
            let (role, role_color, body_style) = match m.role {
                OrchestratorRole::User => (
                    "User",
                    Color::Green,
                    Style::default().fg(Color::White),
                ),
                OrchestratorRole::Assistant => (
                    "Orchestrator",
                    Color::Cyan,
                    Style::default().fg(Color::White),
                ),
                OrchestratorRole::Tool => (
                    "Tool",
                    Color::Magenta,
                    Style::default().fg(Color::Gray),
                ),
                OrchestratorRole::System => (
                    "System",
                    Color::DarkGray,
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::ITALIC),
                ),
            };

            let mut spans = Vec::with_capacity(4);
            if let Some(hhmm) = short_hhmm(&m.created_at) {
                spans.push(Span::styled(
                    format!("{hhmm} "),
                    Style::default().fg(Color::DarkGray),
                ));
            }
            spans.push(Span::styled(
                format!("[{role}] "),
                Style::default()
                    .fg(role_color)
                    .add_modifier(Modifier::BOLD),
            ));
            if m.role == OrchestratorRole::Tool
                && let Some(ok) = m.tool_ok
            {
                let (sym, col) = if ok {
                    ("✓ ", Color::Green)
                } else {
                    ("✗ ", Color::Red)
                };
                spans.push(Span::styled(sym, Style::default().fg(col)));
            }
            spans.push(Span::styled(m.text.as_str(), body_style));
            lines.push(Line::from(spans));
        }

        for m in &snapshot.streaming_messages {
            let (role, role_color) = match m.role {
                OrchestratorRole::User => ("User", Color::Green),
                OrchestratorRole::Assistant => ("Orchestrator", Color::Cyan),
                OrchestratorRole::Tool => ("Tool", Color::Magenta),
                OrchestratorRole::System => ("System", Color::DarkGray),
            };

            let mut spans = Vec::with_capacity(4);
            if let Some(hhmm) = short_hhmm(&m.started_at) {
                spans.push(Span::styled(
                    format!("{hhmm} "),
                    Style::default().fg(Color::DarkGray),
                ));
            }
            spans.push(Span::styled(
                format!("[{role}] "),
                Style::default()
                    .fg(role_color)
                    .add_modifier(Modifier::BOLD),
            ));
            if m.text.is_empty() {
                spans.push(Span::styled(
                    "…",
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::ITALIC),
                ));
            } else {
                spans.push(Span::styled(
                    m.text.as_str(),
                    Style::default().fg(Color::White),
                ));
                spans.push(Span::styled("▌", Style::default().fg(role_color)));
            }
            lines.push(Line::from(spans));
        }

        lines
    };

    let border_color = match snapshot.status.voice_state {
        VoiceState::Listening => Color::Green,
        VoiceState::Speaking => Color::Cyan,
        VoiceState::Error => Color::Red,
        _ => Color::Gray,
    };

    let inner_width = area.width.saturating_sub(4).max(1) as usize;
    let visible_rows = area.height.saturating_sub(2) as usize;

    let total_lines = wrapped_line_count(&text, inner_width);
    let draft_paragraph = Paragraph::new(text).wrap(Wrap { trim: true });
    let max_scroll = total_lines.saturating_sub(visible_rows) as u16;
    let scroll_y = state.log_scroll.unwrap_or(max_scroll).min(max_scroll);
    let is_live = state.log_scroll.is_none() || scroll_y >= max_scroll;

    let status_badge = if is_live && !snapshot.status.voice_enabled {
        Span::styled(
            " ⏸ PAUSED ",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )
    } else if is_live && is_streaming {
        Span::styled(
            " ◉ STREAMING ",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )
    } else if is_live {
        Span::styled(
            " ● LIVE ",
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled(
            format!(" ↑ SCROLLED {}/{} ", scroll_y.saturating_add(1), max_scroll.saturating_add(1)),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )
    };

    let title = format!(" Orchestrator ({total_messages}) ");
    let log = draft_paragraph.scroll((scroll_y, 0)).block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(border_color))
            .padding(Padding::horizontal(1))
            .title(Span::styled(
                title,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ))
            .title(Line::from(status_badge).alignment(Alignment::Right)),
    );
    frame.render_widget(log, area);

    if total_lines > visible_rows {
        let mut scrollbar_state =
            ScrollbarState::new(max_scroll as usize).position(scroll_y as usize);
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .thumb_style(Style::default().fg(Color::Cyan))
            .track_style(Style::default().fg(Color::DarkGray));
        frame.render_stateful_widget(
            scrollbar,
            Rect::new(
                area.x,
                area.y.saturating_add(1),
                area.width,
                area.height.saturating_sub(2),
            ),
            &mut scrollbar_state,
        );
    }
}
