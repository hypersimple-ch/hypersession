pub mod settings;
pub use crate::settings::{
    SettingsField, SettingsKeyOutcome, SettingsSection, SettingsState, VocabEditMode,
    VocabEditorState, handle_settings_key_event, render_settings_screen,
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
    AttentionReason, ContextUsage, CtlRequest, FrontendCommand, FrontendError, FrontendOutcome,
    FrontendSnapshot, OrchestratorRole, RuntimeFrontend, SummarizerState, VoiceState, AgentCli,
    AgentStatus,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, List, ListItem, ListState, Padding, Paragraph, Scrollbar,
    ScrollbarOrientation, ScrollbarState, Wrap,
};
use ratatui::{Frame, Terminal};
use tokio::signal::unix::{SignalKind, signal};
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

    pub fn selected_agent_id<'a>(&self, snapshot: &'a FrontendSnapshot) -> Option<&'a str> {
        snapshot
            .agents
            .get(self.selected_agent_index)
            .map(|w| w.id.as_str())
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
    AcknowledgeAttention,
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
        (KeyCode::Char('a'), KeyModifiers::NONE) => KeyAction::AcknowledgeAttention,
        (KeyCode::PageUp, _) | (KeyCode::Char('['), KeyModifiers::NONE) => KeyAction::ScrollLogUp,
        (KeyCode::PageDown, _) | (KeyCode::Char(']'), KeyModifiers::NONE) => {
            KeyAction::ScrollLogDown
        }
        (KeyCode::Up, _) | (KeyCode::Char('k'), KeyModifiers::NONE) => KeyAction::SelectPrevAgent,
        (KeyCode::Down, _) | (KeyCode::Char('j'), KeyModifiers::NONE) => {
            KeyAction::SelectNextAgent
        }
        (KeyCode::Enter, KeyModifiers::NONE) => KeyAction::FocusSelectedAgent,
        _ => KeyAction::None,
    }
}

/// Dispatches terminal lifecycle events (such as `Event::FocusLost`) through the frontend seam.
pub async fn handle_terminal_event(
    event: &Event,
    frontend: &dyn RuntimeFrontend,
) -> Result<(), FrontendError> {
    if matches!(event, Event::FocusLost) {
        let _ = frontend.execute(FrontendCommand::TuiFocusLost).await?;
    }
    Ok(())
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
                maybe_ev = events.next() => {
                    match maybe_ev {
                        Some(Ok(Event::Key(key))) => {
                            if let Some(settings) = tui_state.settings.as_mut() {
                                match handle_settings_key_event(settings, key) {
                                    SettingsKeyOutcome::Continue => {}
                                    SettingsKeyOutcome::Cancel => {
                                        tui_state.settings = None;
                                        tui_state.status_notice = None;
                                    }
                                    SettingsKeyOutcome::Save(updated, notice) => {
                                        match frontend
                                            .execute(FrontendCommand::SaveSettings {
                                                config: updated,
                                            })
                                            .await
                                        {
                                            Ok(_) => {
                                                tui_state.settings = None;
                                                tui_state.status_notice = Some(notice);
                                            }
                                            Err(err) => {
                                                error!(%err, "failed to save settings from TUI");
                                                settings.error = Some(err.to_string());
                                            }
                                        }
                                    }
                                }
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

                            tui_state.status_notice = None;
                            match handle_key_event(key) {
                                KeyAction::Quit => break,
                                KeyAction::SelectPrevAgent => {
                                    tui_state.move_up(snapshot.agents.len());
                                }
                                KeyAction::SelectNextAgent => {
                                    tui_state.move_down(snapshot.agents.len());
                                }
                                KeyAction::FocusSelectedAgent => {
                                    if let Some(agent_id) = tui_state.selected_agent_id(&snapshot)
                                        && let Err(err) = frontend
                                            .execute(FrontendCommand::SwitchFocus {
                                                agent_id: agent_id.to_string(),
                                            })
                                            .await
                                    {
                                        error!(%err, agent_id, "failed to switch focus from TUI");
                                        tui_state.status_notice =
                                            Some(format!("Focus error: {err}"));
                                    }
                                }
                                KeyAction::RestoreSelectedAgent => {
                                    if let Some(agent) =
                                        snapshot.agents.get(tui_state.selected_agent_index)
                                    {
                                        if agent.status != AgentStatus::Interrupted {
                                            tui_state.status_notice = Some(format!(
                                                "{} is not interrupted",
                                                agent.name
                                            ));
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
                                                    tui_state.status_notice =
                                                        Some(format!("Restored {}", agent.name));
                                                }
                                                Ok(_) => {
                                                    tui_state.status_notice =
                                                        Some(format!("Restored {}", agent.name));
                                                }
                                                Err(err) => {
                                                    error!(%err, agent_id = %agent.id, "failed to restore agent from TUI");
                                                    tui_state.status_notice =
                                                        Some(format!("Restore error: {err}"));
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
                                        Ok(FrontendOutcome::AgentsRestored {
                                            restored,
                                            failed,
                                        }) => {
                                            tui_state.status_notice = if failed.is_empty() {
                                                Some(format!(
                                                    "Restored {} interrupted agent(s)",
                                                    restored.len()
                                                ))
                                            } else {
                                                Some(format!(
                                                    "Restored {}, failed {}",
                                                    restored.len(),
                                                    failed.len()
                                                ))
                                            };
                                        }
                                        Ok(_) => {
                                            tui_state.status_notice = Some(
                                                "Restored interrupted agents".to_string(),
                                            );
                                        }
                                        Err(err) => {
                                            error!(%err, "failed to restore all interrupted agents from TUI");
                                            tui_state.status_notice =
                                                Some(format!("Restore all error: {err}"));
                                        }
                                    }
                                }
                                KeyAction::ArchiveSelectedAgent => {
                                    if let Some(agent) =
                                        snapshot.agents.get(tui_state.selected_agent_index)
                                    {
                                        match frontend
                                            .execute(FrontendCommand::ArchiveAgent {
                                                agent_id: agent.id.clone(),
                                                force: false,
                                            })
                                            .await
                                        {
                                            Ok(FrontendOutcome::AgentArchived { agent }) => {
                                                tui_state.status_notice =
                                                    Some(format!("Archived {}", agent.name));
                                            }
                                            Ok(_) => {
                                                tui_state.status_notice =
                                                    Some(format!("Archived {}", agent.name));
                                            }
                                            Err(err) => {
                                                error!(%err, agent_id = %agent.id, "failed to archive agent from TUI");
                                                tui_state.status_notice =
                                                    Some(format!("Archive error: {err}"));
                                            }
                                        }
                                    }
                                }
                                KeyAction::OpenSpawnPrompt => {
                                    tui_state.spawn_form = Some(SpawnForm::default());
                                }
                                KeyAction::OpenSettings => {
                                    match frontend.execute(FrontendCommand::LoadSettings).await {
                                        Ok(FrontendOutcome::SettingsLoaded { config }) => {
                                            tui_state.settings = Some(SettingsState::new(config));
                                        }
                                        Ok(_) => {
                                            tui_state.status_notice =
                                                Some("Settings load returned unexpected outcome".to_string());
                                        }
                                        Err(err) => {
                                            error!(%err, "failed to load settings from TUI");
                                            tui_state.status_notice =
                                                Some(format!("Settings load failed: {err}"));
                                        }
                                    }
                                }
                                KeyAction::AcknowledgeAttention => {
                                    let target_id = tui_state
                                        .selected_agent_id(&snapshot)
                                        .filter(|id| {
                                            snapshot.attention.iter().any(|a| a.agent_id == *id)
                                        })
                                        .or_else(|| {
                                            snapshot
                                                .attention
                                                .first()
                                                .map(|a| a.agent_id.as_str())
                                        });
                                    if let Some(wid) = target_id {
                                        match frontend
                                            .execute(FrontendCommand::AcknowledgeAttention {
                                                agent_id: wid.to_string(),
                                            })
                                            .await
                                        {
                                            Ok(_) => {
                                                tui_state.status_notice =
                                                    Some(format!("Acknowledged {wid}"));
                                            }
                                            Err(err) => {
                                                error!(%err, agent_id = wid, "failed to acknowledge attention");
                                                tui_state.status_notice =
                                                    Some(format!("Ack error: {err}"));
                                            }
                                        }
                                    }
                                }
                                KeyAction::ScrollLogUp => {
                                    let rows = terminal
                                        .size()
                                        .map(|s| {
                                            ((s.height.saturating_sub(5) as usize * 66) / 100)
                                                .saturating_sub(2)
                                                .max(4)
                                        })
                                        .unwrap_or(16);
                                    let total = snapshot.messages.len()
                                        + snapshot.streaming_messages.len();
                                    tui_state.scroll_log_up(total, rows);
                                }
                                KeyAction::ScrollLogDown => {
                                    let rows = terminal
                                        .size()
                                        .map(|s| {
                                            ((s.height.saturating_sub(5) as usize * 66) / 100)
                                                .saturating_sub(2)
                                                .max(4)
                                        })
                                        .unwrap_or(16);
                                    let total = snapshot.messages.len()
                                        + snapshot.streaming_messages.len();
                                    tui_state.scroll_log_down(total, rows);
                                }
                                KeyAction::Ctl(req) => {
                                    let _ = frontend
                                        .execute(FrontendCommand::Ctl { request: req })
                                        .await;
                                }
                                KeyAction::None => {}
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

pub fn render_snapshot_with_state(
    frame: &mut Frame<'_>,
    snapshot: &FrontendSnapshot,
    state: &TuiState,
) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Length(1),
            Constraint::Percentage(34),
            Constraint::Percentage(66),
            Constraint::Length(1),
        ])
        .split(frame.area());

    render_status_bar(frame, chunks[0], snapshot);
    render_telemetry_bar(frame, chunks[1], snapshot);

    if let Some(settings) = &state.settings {
        let body = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(1)])
            .split(Rect::new(
                chunks[1].x,
                chunks[1].y,
                chunks[1].width,
                chunks[1]
                    .height
                    .saturating_add(chunks[2].height)
                    .saturating_add(chunks[3].height),
            ));
        render_settings_screen(frame, body[0], settings);
        render_footer(frame, chunks[4], snapshot, state);
        return;
    }

    let middle = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(58), Constraint::Percentage(42)])
        .split(chunks[2]);

    render_agents_pane(frame, middle[0], snapshot, state);
    render_attention_pane(frame, middle[1], snapshot);
    render_orchestrator_pane(frame, chunks[3], snapshot, state);
    render_footer(frame, chunks[4], snapshot, state);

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
                hint_key("Space"),
                hint_desc(":toggle/edit "),
                hint_key("e"),
                hint_desc(":edit "),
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
            hint_key("a"),
            hint_desc(":ack "),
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

fn render_agents_pane(
    frame: &mut Frame<'_>,
    area: Rect,
    snapshot: &FrontendSnapshot,
    state: &TuiState,
) {
    let focused_id = snapshot.status.focused_agent_id.as_deref();
    let mut list_state = ListState::default();
    let items: Vec<ListItem<'_>> = if snapshot.agents.is_empty() {
        vec![ListItem::new(Span::styled(
            "  No active agents — press 'n' to spawn",
            Style::default().fg(Color::DarkGray),
        ))]
    } else {
        let clamped = state.selected_agent_index.min(snapshot.agents.len() - 1);
        list_state.select(Some(clamped));
        snapshot
            .agents
            .iter()
            .map(|w| {
                let is_focused = focused_id == Some(w.id.as_str());
                let marker = if is_focused { "* " } else { "  " };
                let status_span = match w.status {
                    AgentStatus::Idle => Span::styled(" (idle)", Style::default().fg(Color::DarkGray)),
                    AgentStatus::Running => Span::styled(" (running)", Style::default().fg(Color::Green)),
                    AgentStatus::NeedsInput => {
                        Span::styled(" (needs_input)", Style::default().fg(Color::Yellow))
                    }
                    AgentStatus::Completed => {
                        Span::styled(" (completed)", Style::default().fg(Color::Cyan))
                    }
                    AgentStatus::Failed => Span::styled(" (failed)", Style::default().fg(Color::Red)),
                    AgentStatus::Interrupted => Span::styled(
                        " INTERRUPTED",
                        Style::default()
                            .fg(Color::Magenta)
                            .add_modifier(Modifier::BOLD),
                    ),
                    AgentStatus::Archived => {
                        Span::styled(" (archived)", Style::default().fg(Color::DarkGray))
                    }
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

                let mut spans = vec![
                    Span::styled(
                        marker,
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(w.name.as_str(), name_style),
                    status_span,
                ];

                if w.status == AgentStatus::Interrupted
                    && let Some(prev) = w.previous_status
                {
                    let inner_width = area.width.saturating_sub(6) as usize;
                    let used_width: usize = spans.iter().map(|s| s.width()).sum();
                    let prior_text = format!(" (was {})", prev.as_str());
                    if used_width + prior_text.len() <= inner_width {
                        spans.push(Span::styled(
                            prior_text,
                            Style::default().fg(Color::DarkGray),
                        ));
                    }
                }

                if let Some(session_name) = w
                    .session_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && *s != w.name)
                {
                    spans.push(Span::styled(
                        format!(" · {session_name}"),
                        Style::default().fg(Color::Cyan),
                    ));
                }
                if let Some(branch) = w.branch_name.as_deref().filter(|b| !b.is_empty()) {
                    spans.push(Span::styled(
                        format!(" [{branch}]"),
                        Style::default().fg(Color::DarkGray),
                    ));
                }
                if let Some(summary) = w.last_summary.as_deref().filter(|s| !s.is_empty()) {
                    spans.push(Span::styled(
                        format!(" — {summary}"),
                        Style::default().fg(Color::Gray),
                    ));
                }
                ListItem::new(Line::from(spans))
            })
            .collect()
    };

    let running_count = snapshot
        .agents
        .iter()
        .filter(|w| w.status == AgentStatus::Running)
        .count();
    let title = format!(" Agents ({}) ", snapshot.agents.len());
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
    if running_count > 0 {
        block = block.title(
            Line::from(Span::styled(
                format!(" ● {running_count} running "),
                Style::default().fg(Color::Green),
            ))
            .alignment(Alignment::Right),
        );
    }
    let list = List::new(items)
        .highlight_symbol("▸ ")
        .highlight_style(
            Style::default()
                .bg(Color::Indexed(236))
                .add_modifier(Modifier::BOLD),
        )
        .block(block);
    frame.render_stateful_widget(list, area, &mut list_state);
}

fn render_attention_pane(frame: &mut Frame<'_>, area: Rect, snapshot: &FrontendSnapshot) {
    let has_items = !snapshot.attention.is_empty();
    let lines: Vec<Line<'_>> = if !has_items {
        vec![Line::from(Span::styled(
            "Queue empty",
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
        ))]
    } else {
        let mut out = Vec::with_capacity(snapshot.attention.len() * 2);
        for item in &snapshot.attention {
            let reason_color = match item.reason {
                AttentionReason::NeedsInput => Color::Yellow,
                AttentionReason::Failed => Color::Red,
                AttentionReason::Interrupted => Color::Magenta,
                AttentionReason::Completed => Color::Green,
                AttentionReason::Idle => Color::DarkGray,
            };
            out.push(Line::from(vec![
                Span::styled(
                    format!("[{}] ", item.reason.as_str()),
                    Style::default()
                        .fg(reason_color)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("{}: ", item.agent_name),
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(item.summary.as_str()),
            ]));
            if let Some(needs) = item.needs_from_user.as_deref().filter(|s| !s.is_empty()) {
                out.push(Line::from(Span::styled(
                    format!("  ↳ {needs}"),
                    Style::default().fg(Color::DarkGray),
                )));
            }
        }
        out
    };

    let border_color = if has_items {
        Color::Yellow
    } else {
        Color::DarkGray
    };
    let title = format!(" Attention Queue ({}) ", snapshot.attention.len());
    let widget = Paragraph::new(lines).wrap(Wrap { trim: true }).block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(border_color))
            .padding(Padding::horizontal(1))
            .title(Span::styled(
                title,
                Style::default()
                    .fg(if has_items { Color::Yellow } else { Color::White })
                    .add_modifier(Modifier::BOLD),
            )),
    );
    frame.render_widget(widget, area);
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
