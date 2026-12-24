use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use hypersession_core::{CtlRequest, OrchestratorRole, VoiceState, WorkerStatus};
use hypersession_daemon::RuntimeSnapshot;
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TuiState {
    pub selected_worker_index: usize,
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
    Ctl(CtlRequest),
    Quit,
}

pub fn handle_key_event(key: KeyEvent) -> KeyAction {
    match (key.code, key.modifiers) {
        (KeyCode::Char('q'), KeyModifiers::NONE)
        | (KeyCode::Char('c'), KeyModifiers::CONTROL) => KeyAction::Quit,
        (KeyCode::Char('m'), KeyModifiers::NONE) => KeyAction::Ctl(CtlRequest::ToggleMute),
        (KeyCode::Char('p'), KeyModifiers::NONE) => {
            KeyAction::Ctl(CtlRequest::SwitchProvider { provider: None })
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
    render_orchestrator_pane(frame, chunks[2], snapshot);

    let footer = Paragraph::new(
        " j/k ↑/↓: select | Enter: focus | m: toggle mute | p: switch provider | q / Ctrl+C: quit ",
    )
    .style(Style::default().fg(Color::DarkGray));
    frame.render_widget(footer, chunks[3]);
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

    let log = Paragraph::new(text)
        .wrap(Wrap { trim: true })
        .block(Block::default().borders(Borders::ALL).title("Orchestrator"));
    frame.render_widget(log, area);
}
