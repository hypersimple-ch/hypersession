use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use hypersession_core::{CtlRequest, OrchestratorRole, VoiceState, WorkerStatus};
use hypersession_daemon::RuntimeSnapshot;
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, Paragraph, Wrap};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyAction {
    None,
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
        _ => KeyAction::None,
    }
}

pub fn render_snapshot(frame: &mut Frame<'_>, snapshot: &RuntimeSnapshot) {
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

    render_workers_pane(frame, middle[0], snapshot);
    render_attention_pane(frame, middle[1], snapshot);
    render_orchestrator_pane(frame, chunks[2], snapshot);

    let footer = Paragraph::new(" m: toggle mute | p: switch provider | q / Ctrl+C: quit ")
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
) {
    let focused_id = snapshot.status.focused_worker_id.as_deref();
    let items: Vec<ListItem<'_>> = if snapshot.workers.is_empty() {
        vec![ListItem::new("No active workers")]
    } else {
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
                let summary = w.last_summary.as_deref().unwrap_or("");
                let text = if summary.is_empty() {
                    format!("{marker}[{}] {} ({status_str})", w.cli.as_str(), w.name)
                } else {
                    format!(
                        "{marker}[{}] {} ({status_str}) — {summary}",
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

    let list = List::new(items).block(Block::default().borders(Borders::ALL).title("Workers"));
    frame.render_widget(list, area);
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
