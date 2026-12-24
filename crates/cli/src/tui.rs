use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use hypersession_core::{CtlRequest, OrchestratorRole, VoiceState, WorkerCli, WorkerStatus};
use hypersession_daemon::RuntimeSnapshot;
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap};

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
    pub cli: WorkerCli,
    pub prompt: String,
    pub active_field: SpawnField,
}

impl Default for SpawnForm {
    fn default() -> Self {
        Self {
            project: String::new(),
            cli: WorkerCli::Omp,
            prompt: String::new(),
            active_field: SpawnField::Project,
        }
    }
}

impl SpawnForm {
    pub fn toggle_cli(&mut self) {
        self.cli = match self.cli {
            WorkerCli::Omp => WorkerCli::Agy,
            WorkerCli::Agy => WorkerCli::Omp,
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
                        form.cli = WorkerCli::Omp;
                    } else if c == 'a' || c == 'A' {
                        form.cli = WorkerCli::Agy;
                    }
                }
            }
            SpawnKeyOutcome::Continue
        }
        _ => SpawnKeyOutcome::Continue,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TuiState {
    pub selected_worker_index: usize,
    pub spawn_form: Option<SpawnForm>,
    pub status_notice: Option<String>,
    /// `None` auto-follows the newest log lines at the bottom; `Some(offset)` pins scroll from top.
    pub log_scroll: Option<u16>,
}

impl TuiState {
    pub fn clamp(&mut self, worker_count: usize) {
        if worker_count == 0 {
            self.selected_worker_index = 0;
        } else if self.selected_worker_index >= worker_count {
            self.selected_worker_index = worker_count - 1;
        }
    }

    pub fn move_up(&mut self, worker_count: usize) {
        if worker_count == 0 {
            self.selected_worker_index = 0;
            return;
        }
        self.clamp(worker_count);
        if self.selected_worker_index > 0 {
            self.selected_worker_index -= 1;
        }
    }

    pub fn move_down(&mut self, worker_count: usize) {
        if worker_count == 0 {
            self.selected_worker_index = 0;
            return;
        }
        self.clamp(worker_count);
        if self.selected_worker_index + 1 < worker_count {
            self.selected_worker_index += 1;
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

    pub fn selected_worker_id<'a>(&self, snapshot: &'a RuntimeSnapshot) -> Option<&'a str> {
        snapshot
            .workers
            .get(self.selected_worker_index)
            .map(|w| w.id.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyAction {
    None,
    SelectPrevWorker,
    SelectNextWorker,
    FocusSelectedWorker,
    OpenSpawnPrompt,
    AcknowledgeAttention,
    ScrollLogUp,
    ScrollLogDown,
    PttSpace,
    Ctl(CtlRequest),
    Quit,
}

pub fn handle_key_event(key: KeyEvent) -> KeyAction {
    match (key.code, key.modifiers) {
        (KeyCode::Char('q'), KeyModifiers::NONE)
        | (KeyCode::Char('c'), KeyModifiers::CONTROL) => KeyAction::Quit,
        (KeyCode::Char('m'), KeyModifiers::NONE) => KeyAction::Ctl(CtlRequest::ToggleMute),
        (KeyCode::Char('v'), KeyModifiers::NONE) => KeyAction::Ctl(CtlRequest::ToggleVoice),
        (KeyCode::Char(' '), KeyModifiers::NONE) => KeyAction::PttSpace,
        (KeyCode::Char('p'), KeyModifiers::NONE) => {
            KeyAction::Ctl(CtlRequest::SwitchProvider { provider: None })
        }
        (KeyCode::Char('n'), KeyModifiers::NONE) => KeyAction::OpenSpawnPrompt,
        (KeyCode::Char('a'), KeyModifiers::NONE) => KeyAction::AcknowledgeAttention,
        (KeyCode::PageUp, _) | (KeyCode::Char('['), KeyModifiers::NONE) => KeyAction::ScrollLogUp,
        (KeyCode::PageDown, _) | (KeyCode::Char(']'), KeyModifiers::NONE) => {
            KeyAction::ScrollLogDown
        }
        (KeyCode::Up, _) | (KeyCode::Char('k'), KeyModifiers::NONE) => KeyAction::SelectPrevWorker,
        (KeyCode::Down, _) | (KeyCode::Char('j'), KeyModifiers::NONE) => {
            KeyAction::SelectNextWorker
        }
        (KeyCode::Enter, KeyModifiers::NONE) => KeyAction::FocusSelectedWorker,
        _ => KeyAction::None,
    }
}

pub fn render_snapshot(frame: &mut Frame<'_>, snapshot: &RuntimeSnapshot) {
    let default_state = TuiState::default();
    render_snapshot_with_state(frame, snapshot, &default_state);
}

pub fn render_snapshot_with_state(
    frame: &mut Frame<'_>,
    snapshot: &RuntimeSnapshot,
    state: &TuiState,
) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(8),
            Constraint::Length(8),
            Constraint::Length(1),
        ])
        .split(frame.area());

    render_status_bar(frame, chunks[0], snapshot);

    let middle = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
        .split(chunks[1]);

    render_workers_pane(frame, middle[0], snapshot, state);
    render_attention_pane(frame, middle[1], snapshot);
    render_orchestrator_pane(frame, chunks[2], snapshot, state);

    let footer_text = if state.spawn_form.is_some() {
        " Tab: field | Space(CLI): omp/agy | Enter: spawn | Esc: cancel ".to_string()
    } else if let Some(note) = &state.status_notice {
        format!(" {note} ")
    } else {
        " j/k: select | Enter: focus | n: spawn | a: ack | [/]: scroll | m: mute | Space: PTT | v: voice | p: provider | q: quit "
            .to_string()
    };
    let footer = Paragraph::new(footer_text).style(Style::default().fg(Color::DarkGray));
    frame.render_widget(footer, chunks[3]);

    if let Some(form) = &state.spawn_form {
        render_spawn_modal(frame, form);
    }
}

fn render_spawn_modal(frame: &mut Frame<'_>, form: &SpawnForm) {
    let area = frame.area();
    let popup_w = area.width.saturating_sub(8).clamp(24, 68);
    let popup_h = 7u16.min(area.height);
    let x = area.x + (area.width.saturating_sub(popup_w)) / 2;
    let y = area.y + (area.height.saturating_sub(popup_h)) / 2;
    let rect = ratatui::layout::Rect::new(x, y, popup_w, popup_h);

    let mark = |field: SpawnField, label: &str, value: &str| {
        let active = form.active_field == field;
        let prefix = if active { "> " } else { "  " };
        let style = if active {
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        Line::from(vec![
            Span::styled(format!("{prefix}{label}: "), style),
            Span::raw(value.to_string()),
        ])
    };

    let lines = vec![
        mark(SpawnField::Project, "Project", &form.project),
        mark(SpawnField::Cli, "CLI", form.cli.as_str()),
        mark(SpawnField::Prompt, "Prompt", &form.prompt),
        Line::from(""),
        Line::from(Span::styled(
            "Enter: spawn | Esc: cancel | Tab: next field",
            Style::default().fg(Color::DarkGray),
        )),
    ];

    let modal = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title("Quick Spawn Worker"),
        );
    frame.render_widget(ratatui::widgets::Clear, rect);
    frame.render_widget(modal, rect);
}

fn render_status_bar(frame: &mut Frame<'_>, area: ratatui::layout::Rect, snapshot: &RuntimeSnapshot) {
    let st = &snapshot.status;
    let voice_label = match st.voice_state {
        VoiceState::Off => "OFF",
        VoiceState::Standby => "STANDBY",
        VoiceState::Listening => "LISTENING",
        VoiceState::Speaking => "SPEAKING",
        VoiceState::Error => "ERROR",
    };
    let voice_color = match st.voice_state {
        VoiceState::Off => Color::DarkGray,
        VoiceState::Standby => Color::Yellow,
        VoiceState::Listening => Color::Green,
        VoiceState::Speaking => Color::Cyan,
        VoiceState::Error => Color::Red,
    };

    let mic_text = if st.muted { "MIC:MUTE" } else { "MIC:ON" };
    let mic_color = if st.muted { Color::Red } else { Color::Green };
    let ptt_text = if st.ptt_active { "PTT:ON" } else { "PTT:OFF" };
    let aec_text = if st.aec_enabled { "AEC:ON" } else { "AEC:OFF" };

    let line = Line::from(vec![
        Span::styled(
            " HYPERSESSION ",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" | "),
        Span::styled(
            voice_label,
            Style::default()
                .fg(voice_color)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" | "),
        Span::styled(st.provider.as_str(), Style::default().fg(Color::Magenta)),
        Span::raw(" | "),
        Span::styled(mic_text, Style::default().fg(mic_color)),
        Span::raw(" "),
        Span::raw(ptt_text),
        Span::raw(" "),
        Span::raw(aec_text),
        Span::raw(format!(" | W:{} Q:{}", st.worker_count, st.attention_count)),
    ]);

    let bar = Paragraph::new(line).block(Block::default().borders(Borders::ALL).title("Status"));
    frame.render_widget(bar, area);
}

fn render_workers_pane(
    frame: &mut Frame<'_>,
    area: ratatui::layout::Rect,
    snapshot: &RuntimeSnapshot,
    state: &TuiState,
) {
    let focused_id = snapshot.status.focused_worker_id.as_deref();
    let mut list_state = ListState::default();
    let items: Vec<ListItem<'_>> = if snapshot.workers.is_empty() {
        vec![ListItem::new("No active workers")]
    } else {
        let clamped = state.selected_worker_index.min(snapshot.workers.len() - 1);
        list_state.select(Some(clamped));
        snapshot
            .workers
            .iter()
            .map(|w| {
                let is_focused = focused_id == Some(w.id.as_str());
                let marker = if is_focused { "* " } else { "  " };
                let status_str = match w.status {
                    WorkerStatus::Idle => "idle",
                    WorkerStatus::Running => "running",
                    WorkerStatus::NeedsInput => "needs_input",
                    WorkerStatus::Completed => "completed",
                    WorkerStatus::Failed => "failed",
                    WorkerStatus::Archived => "archived",
                };
                let branch = w
                    .branch_name
                    .as_deref()
                    .filter(|b| !b.is_empty())
                    .map(|b| format!(" [{b}]"))
                    .unwrap_or_default();
                let summary = w.last_summary.as_deref().unwrap_or("");
                let text = if summary.is_empty() {
                    format!("{marker}[{}] {} ({status_str}){branch}", w.cli.as_str(), w.name)
                } else {
                    format!(
                        "{marker}[{}] {} ({status_str}){branch} — {summary}",
                        w.cli.as_str(),
                        w.name
                    )
                };
                let style = if is_focused {
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                ListItem::new(text).style(style)
            })
            .collect()
    };

    let list = List::new(items)
        .highlight_symbol("> ")
        .highlight_style(Style::default().bg(Color::DarkGray))
        .block(Block::default().borders(Borders::ALL).title("Workers"));
    frame.render_stateful_widget(list, area, &mut list_state);
}

fn render_attention_pane(
    frame: &mut Frame<'_>,
    area: ratatui::layout::Rect,
    snapshot: &RuntimeSnapshot,
) {
    let lines: Vec<Line<'_>> = if snapshot.attention.is_empty() {
        vec![Line::from("Queue empty")]
    } else {
        snapshot
            .attention
            .iter()
            .map(|item| {
                Line::from(format!(
                    "[{}] {}: {}",
                    item.reason.as_str(),
                    item.worker_name,
                    item.summary
                ))
            })
            .collect()
    };

    let widget = Paragraph::new(lines).wrap(Wrap { trim: true }).block(
        Block::default()
            .borders(Borders::ALL)
            .title("Attention Queue"),
    );
    frame.render_widget(widget, area);
}

fn render_orchestrator_pane(
    frame: &mut Frame<'_>,
    area: ratatui::layout::Rect,
    snapshot: &RuntimeSnapshot,
    state: &TuiState,
) {
    let text: Vec<Line<'_>> = if snapshot.messages.is_empty() {
        vec![Line::from("No orchestrator messages yet.")]
    } else {
        snapshot
            .messages
            .iter()
            .map(|m| {
                let role = match m.role {
                    OrchestratorRole::User => "User",
                    OrchestratorRole::Assistant => "Orchestrator",
                    OrchestratorRole::Tool => "Tool",
                    OrchestratorRole::System => "System",
                };
                Line::from(vec![
                    Span::styled(
                        format!("[{role}] "),
                        Style::default().add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(m.text.as_str()),
                ])
            })
            .collect()
    };

    let visible_rows = area.height.saturating_sub(2) as usize;
    let total_lines = text.len();
    let max_scroll = total_lines.saturating_sub(visible_rows) as u16;
    let scroll_y = state.log_scroll.unwrap_or(max_scroll).min(max_scroll);

    let log = Paragraph::new(text)
        .wrap(Wrap { trim: true })
        .scroll((scroll_y, 0))
        .block(Block::default().borders(Borders::ALL).title("Orchestrator"));
    frame.render_widget(log, area);
}
