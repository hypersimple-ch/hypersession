use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use hypersession_core::config::{MAX_VOICE_SPEED, MIN_VOICE_SPEED, parse_project_roots};
use hypersession_core::{AppConfig, WorkerCli};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph};

/// Preset values cycled with `Left`/`Right` on `SettingsField::DefaultWorkerModel`.
/// Includes AGY's Orchestrator models alongside common `agy` and `omp` defaults.
pub const DEFAULT_WORKER_MODEL_PRESETS: &[&str] = &[
    "",
    "gemini-pro-orchestrator-neon",
    "gemini-pro-orchestrator",
    "gemini-4-neon-high",
    "gemini-4-neon-medium",
    "gemini-helium-medium",
    "gemini-4-carbon-high",
    "anthropic/claude-sonnet-5-5",
    "anthropic/claude-opus-5-5",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsSection {
    WorkerDefaults,
    Projects,
    Voice,
    Summarizer,
    ApiKeys,
}

impl SettingsSection {
    pub fn title(self) -> &'static str {
        match self {
            Self::WorkerDefaults => "Worker Defaults",
            Self::Projects => "Projects",
            Self::Voice => "Voice",
            Self::Summarizer => "Summarizer",
            Self::ApiKeys => "API Keys",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsField {
    DefaultWorkerCli,
    DefaultWorkerModel,
    ProjectRoots,
    VoiceProvider,
    VoiceSpeed,
    VoiceIdleSleepMs,
    ElevenlabsRealtimeModel,
    ElevenlabsRealtimeVoice,
    ElevenlabsLanguage,
    ElevenlabsApiBaseUrl,
    OpenaiRealtimeModel,
    OpenaiRealtimeVoice,
    GeminiLiveModel,
    GeminiLiveVoice,
    GeminiLanguage,
    GeminiThinkingLevel,
    GeminiApiBaseUrl,
    SummarizerApiUrl,
    SummarizerModel,
    ElevenlabsApiKey,
    OpenaiApiKey,
    GeminiApiKey,
    SummarizerApiKey,
}

impl SettingsField {
    pub const ALL: &'static [SettingsField] = &[
        Self::DefaultWorkerCli,
        Self::DefaultWorkerModel,
        Self::ProjectRoots,
        Self::VoiceProvider,
        Self::VoiceSpeed,
        Self::VoiceIdleSleepMs,
        Self::ElevenlabsRealtimeModel,
        Self::ElevenlabsRealtimeVoice,
        Self::ElevenlabsLanguage,
        Self::ElevenlabsApiBaseUrl,
        Self::OpenaiRealtimeModel,
        Self::OpenaiRealtimeVoice,
        Self::GeminiLiveModel,
        Self::GeminiLiveVoice,
        Self::GeminiLanguage,
        Self::GeminiThinkingLevel,
        Self::GeminiApiBaseUrl,
        Self::SummarizerApiUrl,
        Self::SummarizerModel,
        Self::ElevenlabsApiKey,
        Self::OpenaiApiKey,
        Self::GeminiApiKey,
        Self::SummarizerApiKey,
    ];

    pub fn section(self) -> SettingsSection {
        match self {
            Self::DefaultWorkerCli | Self::DefaultWorkerModel => SettingsSection::WorkerDefaults,
            Self::ProjectRoots => SettingsSection::Projects,
            Self::VoiceProvider
            | Self::VoiceSpeed
            | Self::VoiceIdleSleepMs
            | Self::ElevenlabsRealtimeModel
            | Self::ElevenlabsRealtimeVoice
            | Self::ElevenlabsLanguage
            | Self::ElevenlabsApiBaseUrl
            | Self::OpenaiRealtimeModel
            | Self::OpenaiRealtimeVoice
            | Self::GeminiLiveModel
            | Self::GeminiLiveVoice
            | Self::GeminiLanguage
            | Self::GeminiThinkingLevel
            | Self::GeminiApiBaseUrl => SettingsSection::Voice,
            Self::SummarizerApiUrl | Self::SummarizerModel => SettingsSection::Summarizer,
            Self::ElevenlabsApiKey
            | Self::OpenaiApiKey
            | Self::GeminiApiKey
            | Self::SummarizerApiKey => SettingsSection::ApiKeys,
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::DefaultWorkerCli => "default_worker_cli",
            Self::DefaultWorkerModel => "default_worker_model",
            Self::ProjectRoots => "project_roots",
            Self::VoiceProvider => "voice_provider",
            Self::VoiceSpeed => "voice_speed",
            Self::VoiceIdleSleepMs => "voice_idle_sleep_ms",
            Self::ElevenlabsRealtimeModel => "elevenlabs_realtime_model",
            Self::ElevenlabsRealtimeVoice => "elevenlabs_realtime_voice",
            Self::ElevenlabsLanguage => "elevenlabs_language",
            Self::ElevenlabsApiBaseUrl => "elevenlabs_api_base_url",
            Self::OpenaiRealtimeModel => "openai_realtime_model",
            Self::OpenaiRealtimeVoice => "openai_realtime_voice",
            Self::GeminiLiveModel => "gemini_live_model",
            Self::GeminiLiveVoice => "gemini_live_voice",
            Self::GeminiLanguage => "gemini_language",
            Self::GeminiThinkingLevel => "gemini_thinking_level",
            Self::GeminiApiBaseUrl => "gemini_api_base_url",
            Self::SummarizerApiUrl => "summarizer_api_url",
            Self::SummarizerModel => "summarizer_model",
            Self::ElevenlabsApiKey => "elevenlabs_api_key",
            Self::OpenaiApiKey => "openai_api_key",
            Self::GeminiApiKey => "gemini_api_key",
            Self::SummarizerApiKey => "summarizer_api_key",
        }
    }

    pub fn is_enum(self) -> bool {
        matches!(self, Self::DefaultWorkerCli | Self::VoiceProvider)
    }

    pub fn is_secret(self) -> bool {
        matches!(
            self,
            Self::ElevenlabsApiKey
                | Self::OpenaiApiKey
                | Self::GeminiApiKey
                | Self::SummarizerApiKey
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SettingsState {
    pub config: AppConfig,
    original: AppConfig,
    pub selected_index: usize,
    pub editing: Option<String>,
    pub scroll_offset: usize,
    pub error: Option<String>,
}

impl SettingsState {
    pub fn new(config: AppConfig) -> Self {
        Self {
            original: config.clone(),
            config,
            selected_index: 0,
            editing: None,
            scroll_offset: 0,
            error: None,
        }
    }

    pub fn selected_field(&self) -> SettingsField {
        let idx = self.selected_index.min(SettingsField::ALL.len() - 1);
        SettingsField::ALL[idx]
    }

    pub fn is_editing(&self) -> bool {
        self.editing.is_some()
    }

    pub fn move_up(&mut self) {
        if self.selected_index > 0 {
            self.selected_index -= 1;
        }
    }

    pub fn move_down(&mut self) {
        if self.selected_index + 1 < SettingsField::ALL.len() {
            self.selected_index += 1;
        }
    }

    pub fn field_raw_value(&self, field: SettingsField) -> String {
        match field {
            SettingsField::DefaultWorkerCli => self.config.default_worker_cli.as_str().to_string(),
            SettingsField::DefaultWorkerModel => {
                self.config.default_worker_model.clone().unwrap_or_default()
            }
            SettingsField::ProjectRoots => self
                .config
                .project_roots
                .iter()
                .map(|p| p.to_string_lossy())
                .collect::<Vec<_>>()
                .join(", "),
            SettingsField::VoiceProvider => self.config.voice_provider.as_str().to_string(),
            SettingsField::VoiceSpeed => self.config.voice_speed.to_string(),
            SettingsField::VoiceIdleSleepMs => self.config.voice_idle_sleep_ms.to_string(),
            SettingsField::ElevenlabsRealtimeModel => self.config.elevenlabs_realtime_model.clone(),
            SettingsField::ElevenlabsRealtimeVoice => self.config.elevenlabs_realtime_voice.clone(),
            SettingsField::ElevenlabsLanguage => {
                self.config.elevenlabs_language.clone().unwrap_or_default()
            }
            SettingsField::ElevenlabsApiBaseUrl => self.config.elevenlabs_api_base_url.clone(),
            SettingsField::OpenaiRealtimeModel => self.config.openai_realtime_model.clone(),
            SettingsField::OpenaiRealtimeVoice => self.config.openai_realtime_voice.clone(),
            SettingsField::GeminiLiveModel => self.config.gemini_live_model.clone(),
            SettingsField::GeminiLiveVoice => self.config.gemini_live_voice.clone(),
            SettingsField::GeminiLanguage => self.config.gemini_language.clone().unwrap_or_default(),
            SettingsField::GeminiThinkingLevel => {
                self.config.gemini_thinking_level.clone().unwrap_or_default()
            }
            SettingsField::GeminiApiBaseUrl => self.config.gemini_api_base_url.clone(),
            SettingsField::SummarizerApiUrl => self.config.summarizer_api_url.clone(),
            SettingsField::SummarizerModel => self.config.summarizer_model.clone(),
            SettingsField::ElevenlabsApiKey => {
                self.config.elevenlabs_api_key.clone().unwrap_or_default()
            }
            SettingsField::OpenaiApiKey => self.config.openai_api_key.clone().unwrap_or_default(),
            SettingsField::GeminiApiKey => self.config.gemini_api_key.clone().unwrap_or_default(),
            SettingsField::SummarizerApiKey => {
                self.config.summarizer_api_key.clone().unwrap_or_default()
            }
        }
    }

    pub fn display_value(&self, field: SettingsField, active_edit: bool) -> String {
        if active_edit && let Some(buf) = &self.editing {
            return buf.clone();
        }
        if field.is_secret() {
            let raw = self.field_raw_value(field);
            return if raw.is_empty() {
                "(unset)".to_string()
            } else {
                "••••".to_string()
            };
        }
        let raw = self.field_raw_value(field);
        if raw.is_empty() {
            "(unset)".to_string()
        } else {
            raw
        }
    }

    pub fn toggle_enum(&mut self, field: SettingsField) {
        match field {
            SettingsField::DefaultWorkerCli => {
                self.config.default_worker_cli = match self.config.default_worker_cli {
                    WorkerCli::Omp => WorkerCli::Agy,
                    WorkerCli::Agy => WorkerCli::Omp,
                };
            }
            SettingsField::VoiceProvider => {
                self.config.voice_provider = self.config.voice_provider.other();
            }
            _ => {}
        }
    }

    pub fn cycle_model_preset(&mut self, forward: bool) {
        let current = self
            .config
            .default_worker_model
            .as_deref()
            .map(str::trim)
            .unwrap_or("");
        let len = DEFAULT_WORKER_MODEL_PRESETS.len();
        let next_idx = match DEFAULT_WORKER_MODEL_PRESETS
            .iter()
            .position(|preset| *preset == current)
        {
            Some(idx) if forward => (idx + 1) % len,
            Some(idx) => (idx + len - 1) % len,
            None if forward => 1.min(len - 1),
            None => len - 1,
        };
        let next = DEFAULT_WORKER_MODEL_PRESETS[next_idx];
        self.config.default_worker_model = (!next.is_empty()).then(|| next.to_string());
    }

    pub fn apply_field_value(&mut self, field: SettingsField, raw: &str) -> Result<(), String> {
        let trimmed = raw.trim();
        let opt = (!trimmed.is_empty()).then(|| trimmed.to_string());
        match field {
            SettingsField::DefaultWorkerCli | SettingsField::VoiceProvider => {}
            SettingsField::DefaultWorkerModel => {
                self.config.default_worker_model = opt;
            }
            SettingsField::ProjectRoots => {
                self.config.project_roots = parse_project_roots(trimmed);
            }
            SettingsField::VoiceSpeed => {
                let parsed = trimmed
                    .parse::<f32>()
                    .map_err(|_| format!("invalid voice_speed: '{trimmed}'"))?;
                if !parsed.is_finite() {
                    return Err(format!("invalid voice_speed: '{trimmed}'"));
                }
                self.config.voice_speed = parsed.clamp(MIN_VOICE_SPEED, MAX_VOICE_SPEED);
            }
            SettingsField::VoiceIdleSleepMs => {
                let parsed = trimmed
                    .parse::<u64>()
                    .map_err(|_| format!("invalid voice_idle_sleep_ms: '{trimmed}'"))?;
                self.config.voice_idle_sleep_ms = parsed;
            }
            SettingsField::ElevenlabsRealtimeModel => {
                if let Some(v) = opt {
                    self.config.elevenlabs_realtime_model = v;
                }
            }
            SettingsField::ElevenlabsRealtimeVoice => {
                if let Some(v) = opt {
                    self.config.elevenlabs_realtime_voice = v;
                }
            }
            SettingsField::ElevenlabsLanguage => {
                self.config.elevenlabs_language = opt;
            }
            SettingsField::ElevenlabsApiBaseUrl => {
                if let Some(v) = opt {
                    self.config.elevenlabs_api_base_url = v;
                }
            }
            SettingsField::OpenaiRealtimeModel => {
                if let Some(v) = opt {
                    self.config.openai_realtime_model = v;
                }
            }
            SettingsField::OpenaiRealtimeVoice => {
                if let Some(v) = opt {
                    self.config.openai_realtime_voice = v;
                }
            }
            SettingsField::GeminiLiveModel => {
                if let Some(v) = opt {
                    self.config.gemini_live_model = v;
                }
            }
            SettingsField::GeminiLiveVoice => {
                if let Some(v) = opt {
                    self.config.gemini_live_voice = v;
                }
            }
            SettingsField::GeminiLanguage => {
                self.config.gemini_language = opt;
            }
            SettingsField::GeminiThinkingLevel => {
                self.config.gemini_thinking_level = opt;
            }
            SettingsField::GeminiApiBaseUrl => {
                if let Some(v) = opt {
                    self.config.gemini_api_base_url = v;
                }
            }
            SettingsField::SummarizerApiUrl => {
                if let Some(v) = opt {
                    self.config.summarizer_api_url = v;
                }
            }
            SettingsField::SummarizerModel => {
                if let Some(v) = opt {
                    self.config.summarizer_model = v;
                }
            }
            SettingsField::ElevenlabsApiKey => {
                self.config.elevenlabs_api_key = opt;
            }
            SettingsField::OpenaiApiKey => {
                self.config.openai_api_key = opt;
            }
            SettingsField::GeminiApiKey => {
                self.config.gemini_api_key = opt;
            }
            SettingsField::SummarizerApiKey => {
                self.config.summarizer_api_key = opt;
            }
        }
        Ok(())
    }

    pub fn save_notice(&self) -> String {
        let immediate_changed = self.config.default_worker_cli != self.original.default_worker_cli
            || self.config.default_worker_model != self.original.default_worker_model
            || self.config.project_roots != self.original.project_roots;

        let reconnect_changed = self.config.voice_provider != self.original.voice_provider
            || (self.config.voice_speed - self.original.voice_speed).abs() > f32::EPSILON
            || self.config.voice_idle_sleep_ms != self.original.voice_idle_sleep_ms
            || self.config.elevenlabs_api_key != self.original.elevenlabs_api_key
            || self.config.elevenlabs_realtime_model != self.original.elevenlabs_realtime_model
            || self.config.elevenlabs_realtime_voice != self.original.elevenlabs_realtime_voice
            || self.config.elevenlabs_language != self.original.elevenlabs_language
            || self.config.elevenlabs_api_base_url != self.original.elevenlabs_api_base_url
            || self.config.openai_api_key != self.original.openai_api_key
            || self.config.openai_realtime_model != self.original.openai_realtime_model
            || self.config.openai_realtime_voice != self.original.openai_realtime_voice
            || self.config.gemini_api_key != self.original.gemini_api_key
            || self.config.gemini_live_model != self.original.gemini_live_model
            || self.config.gemini_live_voice != self.original.gemini_live_voice
            || self.config.gemini_language != self.original.gemini_language
            || self.config.gemini_thinking_level != self.original.gemini_thinking_level
            || self.config.gemini_api_base_url != self.original.gemini_api_base_url
            || self.config.summarizer_api_url != self.original.summarizer_api_url
            || self.config.summarizer_api_key != self.original.summarizer_api_key
            || self.config.summarizer_model != self.original.summarizer_model;

        match (immediate_changed, reconnect_changed) {
            (true, true) => {
                "Settings saved. Worker defaults and project roots apply immediately; voice, summarizer, and API key changes apply on next voice reconnect or daemon restart.".to_string()
            }
            (true, false) => {
                "Settings saved. Worker defaults and project roots apply immediately.".to_string()
            }
            (false, true) => {
                "Settings saved. Voice, summarizer, and API key changes apply on next voice reconnect or daemon restart.".to_string()
            }
            (false, false) => "Settings saved.".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum SettingsKeyOutcome {
    Continue,
    Cancel,
    Save(AppConfig, String),
}

pub fn handle_settings_key_event(state: &mut SettingsState, key: KeyEvent) -> SettingsKeyOutcome {
    if state.editing.is_some() {
        match (key.code, key.modifiers) {
            (KeyCode::Char('s'), KeyModifiers::CONTROL) => {
                if let Some(buf) = state.editing.take() {
                    let field = state.selected_field();
                    if let Err(err) = state.apply_field_value(field, &buf) {
                        state.editing = Some(buf);
                        state.error = Some(err);
                        return SettingsKeyOutcome::Continue;
                    }
                }
                state.error = None;
                let notice = state.save_notice();
                return SettingsKeyOutcome::Save(state.config.clone(), notice);
            }
            (KeyCode::Esc, _) => {
                state.editing = None;
                state.error = None;
                return SettingsKeyOutcome::Continue;
            }
            (KeyCode::Enter, _) => {
                if let Some(buf) = state.editing.take() {
                    let field = state.selected_field();
                    if let Err(err) = state.apply_field_value(field, &buf) {
                        state.editing = Some(buf);
                        state.error = Some(err);
                        return SettingsKeyOutcome::Continue;
                    }
                }
                state.error = None;
                return SettingsKeyOutcome::Continue;
            }
            (KeyCode::Backspace, _) => {
                if let Some(buf) = state.editing.as_mut() {
                    buf.pop();
                }
                return SettingsKeyOutcome::Continue;
            }
            (KeyCode::Char('u'), KeyModifiers::CONTROL) => {
                if let Some(buf) = state.editing.as_mut() {
                    buf.clear();
                }
                return SettingsKeyOutcome::Continue;
            }
            (KeyCode::Char(c), m) if m == KeyModifiers::NONE || m == KeyModifiers::SHIFT => {
                if let Some(buf) = state.editing.as_mut() {
                    buf.push(c);
                }
                return SettingsKeyOutcome::Continue;
            }
            _ => return SettingsKeyOutcome::Continue,
        }
    }

    match (key.code, key.modifiers) {
        (KeyCode::Esc, _) => SettingsKeyOutcome::Cancel,
        (KeyCode::Char('s'), KeyModifiers::CONTROL) | (KeyCode::Enter, KeyModifiers::NONE) => {
            state.error = None;
            let notice = state.save_notice();
            SettingsKeyOutcome::Save(state.config.clone(), notice)
        }
        (KeyCode::Up, _) | (KeyCode::Char('k'), KeyModifiers::NONE) => {
            state.error = None;
            state.move_up();
            SettingsKeyOutcome::Continue
        }
        (KeyCode::Down, _) | (KeyCode::Char('j'), KeyModifiers::NONE) => {
            state.error = None;
            state.move_down();
            SettingsKeyOutcome::Continue
        }
        (KeyCode::Char(' '), KeyModifiers::NONE)
        | (KeyCode::Left, _)
        | (KeyCode::Right, _) => {
            let field = state.selected_field();
            state.error = None;
            if field.is_enum() {
                state.toggle_enum(field);
            } else if field == SettingsField::DefaultWorkerModel
                && matches!(key.code, KeyCode::Left | KeyCode::Right)
            {
                state.cycle_model_preset(key.code == KeyCode::Right);
            } else if key.code == KeyCode::Char(' ') {
                state.editing = Some(state.field_raw_value(field));
            }
            SettingsKeyOutcome::Continue
        }
        (KeyCode::Char('e'), KeyModifiers::NONE) | (KeyCode::Char('i'), KeyModifiers::NONE) => {
            let field = state.selected_field();
            state.error = None;
            if field.is_enum() {
                state.toggle_enum(field);
            } else {
                state.editing = Some(state.field_raw_value(field));
            }
            SettingsKeyOutcome::Continue
        }
        _ => SettingsKeyOutcome::Continue,
    }
}

pub fn render_settings_screen(frame: &mut Frame<'_>, area: Rect, state: &SettingsState) {
    let mut lines: Vec<Line<'_>> = Vec::new();
    let mut current_section: Option<SettingsSection> = None;
    let mut selected_line_idx: usize = 0;

    for (idx, &field) in SettingsField::ALL.iter().enumerate() {
        let section = field.section();
        if current_section != Some(section) {
            if current_section.is_some() {
                lines.push(Line::from(""));
            }
            current_section = Some(section);
            lines.push(Line::from(Span::styled(
                format!(" {} ", section.title()),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )));
        }

        let is_selected = idx == state.selected_index;
        let is_editing = is_selected && state.editing.is_some();
        if is_selected {
            selected_line_idx = lines.len();
        }

        let prefix = if is_selected { "▸ " } else { "  " };
        let key_style = if is_selected {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        };
        let raw_display = state.display_value(field, is_editing);
        let value_style = if is_editing {
            Style::default()
                .fg(Color::White)
                .bg(Color::Indexed(236))
                .add_modifier(Modifier::BOLD)
        } else if is_selected {
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD)
        } else if raw_display == "(unset)" {
            Style::default().fg(Color::DarkGray)
        } else {
            Style::default().fg(Color::White)
        };

        let mut spans = vec![
            Span::styled(format!("{prefix}{:<26} ", field.key()), key_style),
            Span::styled(raw_display, value_style),
        ];
        if is_editing {
            spans.push(Span::styled("▌", Style::default().fg(Color::Cyan)));
        } else if is_selected && field.is_enum() {
            spans.push(Span::styled(
                "  (Space: cycle)",
                Style::default().fg(Color::DarkGray),
            ));
        } else if is_selected && field == SettingsField::DefaultWorkerModel {
            spans.push(Span::styled(
                "  (←/→: preset, e: edit)",
                Style::default().fg(Color::DarkGray),
            ));
        }

        lines.push(Line::from(spans));
    }

    if let Some(err) = &state.error {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!(" ✗ {err}"),
            Style::default()
                .fg(Color::Red)
                .add_modifier(Modifier::BOLD),
        )));
    }

    let inner_height = area.height.saturating_sub(2) as usize;
    let total_lines = lines.len();
    let max_scroll = total_lines.saturating_sub(inner_height);
    let scroll_y = if inner_height == 0 || total_lines <= inner_height {
        0
    } else if selected_line_idx < state.scroll_offset {
        selected_line_idx
    } else if selected_line_idx >= state.scroll_offset + inner_height {
        (selected_line_idx + 1).saturating_sub(inner_height)
    } else {
        state.scroll_offset
    }
    .min(max_scroll) as u16;

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::Cyan))
        .padding(Padding::horizontal(1))
        .title(Span::styled(
            " Settings ",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));

    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(lines).scroll((scroll_y, 0)).block(block), area);
}
