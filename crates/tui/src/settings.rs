use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use hypersession_core::config::{
    MAX_VOICE_SPEED, MIN_VOICE_SPEED, parse_custom_vocabulary, parse_project_roots, parse_shortcut,
};
use hypersession_core::{AgentCli, AppConfig, PromptClarificationMode};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph};

/// Preset values cycled with `Left`/`Right` on `SettingsField::DefaultAgentModel`.
/// Includes AGY's Orchestrator models alongside common `agy` and `omp` defaults.
pub const DEFAULT_AGENT_MODEL_PRESETS: &[&str] = &[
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

/// Preset values cycled with `Left`/`Right` on `SettingsField::TuiFocusShortcut`.
pub const TUI_FOCUS_SHORTCUT_PRESETS: &[&str] = &[
    "super+section",
    "super+home",
    "alt+h",
    "ctrl+shift+h",
    "home",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsSection {
    AgentDefaults,
    Shortcuts,
    Projects,
    Voice,
    Summarizer,
    ApiKeys,
}

impl SettingsSection {
    pub fn title(self) -> &'static str {
        match self {
            Self::AgentDefaults => "Agent Defaults",
            Self::Shortcuts => "Shortcuts",
            Self::Projects => "Projects",
            Self::Voice => "Voice",
            Self::Summarizer => "Summarizer",
            Self::ApiKeys => "API Keys",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsField {
    DefaultAgentCli,
    DefaultAgentModel,
    TuiFocusShortcut,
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
    GeminiCustomVocabulary,
    GeminiApiBaseUrl,
    SummarizerApiUrl,
    SummarizerModel,
    PromptClarificationMode,
    ElevenlabsApiKey,
    OpenaiApiKey,
    GeminiApiKey,
    SummarizerApiKey,
}

impl SettingsField {
    pub const ALL: &'static [SettingsField] = &[
        Self::DefaultAgentCli,
        Self::DefaultAgentModel,
        Self::TuiFocusShortcut,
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
        Self::GeminiCustomVocabulary,
        Self::GeminiApiBaseUrl,
        Self::SummarizerApiUrl,
        Self::SummarizerModel,
        Self::PromptClarificationMode,
        Self::ElevenlabsApiKey,
        Self::OpenaiApiKey,
        Self::GeminiApiKey,
        Self::SummarizerApiKey,
    ];

    pub fn section(self) -> SettingsSection {
        match self {
            Self::DefaultAgentCli | Self::DefaultAgentModel => SettingsSection::AgentDefaults,
            Self::TuiFocusShortcut => SettingsSection::Shortcuts,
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
            | Self::GeminiCustomVocabulary
            | Self::GeminiApiBaseUrl => SettingsSection::Voice,
            Self::SummarizerApiUrl
            | Self::SummarizerModel
            | Self::PromptClarificationMode => SettingsSection::Summarizer,
            Self::ElevenlabsApiKey
            | Self::OpenaiApiKey
            | Self::GeminiApiKey
            | Self::SummarizerApiKey => SettingsSection::ApiKeys,
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::DefaultAgentCli => "default_agent_cli",
            Self::DefaultAgentModel => "default_agent_model",
            Self::TuiFocusShortcut => "tui_focus_shortcut",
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
            Self::GeminiCustomVocabulary => "gemini_custom_vocabulary",
            Self::GeminiApiBaseUrl => "gemini_api_base_url",
            Self::SummarizerApiUrl => "summarizer_api_url",
            Self::SummarizerModel => "summarizer_model",
            Self::PromptClarificationMode => "prompt_clarification_mode",
            Self::ElevenlabsApiKey => "elevenlabs_api_key",
            Self::OpenaiApiKey => "openai_api_key",
            Self::GeminiApiKey => "gemini_api_key",
            Self::SummarizerApiKey => "summarizer_api_key",
        }
    }

    pub fn is_enum(self) -> bool {
        matches!(
            self,
            Self::DefaultAgentCli | Self::VoiceProvider | Self::PromptClarificationMode
        )
    }

    pub fn is_list(self) -> bool {
        matches!(self, Self::GeminiCustomVocabulary)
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VocabEditMode {
    Add(String),
    Edit { index: usize, buffer: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VocabEditorState {
    pub items: Vec<String>,
    pub selected: usize,
    pub editing: Option<VocabEditMode>,
    pub error: Option<String>,
}

impl VocabEditorState {
    pub fn new(items: Vec<String>) -> Self {
        Self {
            items,
            selected: 0,
            editing: None,
            error: None,
        }
    }

    pub fn is_typing(&self) -> bool {
        self.editing.is_some()
    }

    pub fn move_up(&mut self) {
        if self.selected > 0 {
            self.selected -= 1;
        }
    }

    pub fn move_down(&mut self) {
        if self.selected + 1 < self.items.len() {
            self.selected += 1;
        }
    }

    pub fn start_add(&mut self) {
        self.error = None;
        self.editing = Some(VocabEditMode::Add(String::new()));
    }

    pub fn start_edit(&mut self) {
        self.error = None;
        if let Some(current) = self.items.get(self.selected) {
            self.editing = Some(VocabEditMode::Edit {
                index: self.selected,
                buffer: current.clone(),
            });
        } else {
            self.start_add();
        }
    }

    pub fn delete_selected(&mut self) {
        self.error = None;
        if self.selected < self.items.len() {
            self.items.remove(self.selected);
            if self.selected >= self.items.len() && self.selected > 0 {
                self.selected -= 1;
            }
        }
    }

    pub fn commit_input(&mut self) -> Result<(), String> {
        let Some(mode) = self.editing.take() else {
            return Ok(());
        };
        let (edit_index, raw) = match &mode {
            VocabEditMode::Add(buf) => (None, buf.as_str()),
            VocabEditMode::Edit { index, buffer } => (Some(*index), buffer.as_str()),
        };
        let term = raw.trim();
        if term.is_empty() {
            self.editing = Some(mode);
            let err = "term cannot be empty".to_string();
            self.error = Some(err.clone());
            return Err(err);
        }
        if term.contains(',') || term.contains('\n') {
            self.editing = Some(mode);
            let err = "term cannot contain commas or newlines".to_string();
            self.error = Some(err.clone());
            return Err(err);
        }
        let duplicate = self
            .items
            .iter()
            .enumerate()
            .any(|(i, existing)| Some(i) != edit_index && existing == term);
        if duplicate {
            let err = format!("term '{term}' already exists");
            self.editing = Some(mode);
            self.error = Some(err.clone());
            return Err(err);
        }
        match edit_index {
            None => {
                self.items.push(term.to_string());
                self.selected = self.items.len() - 1;
            }
            Some(idx) if idx < self.items.len() => {
                self.items[idx] = term.to_string();
                self.selected = idx;
            }
            Some(_) => {
                self.items.push(term.to_string());
                self.selected = self.items.len() - 1;
            }
        }
        self.error = None;
        Ok(())
    }

    fn buffer_mut(&mut self) -> Option<&mut String> {
        match self.editing.as_mut() {
            Some(VocabEditMode::Add(buf)) => Some(buf),
            Some(VocabEditMode::Edit { buffer, .. }) => Some(buffer),
            None => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SettingsState {
    pub config: AppConfig,
    original: AppConfig,
    pub selected_index: usize,
    pub editing: Option<String>,
    pub vocab_editor: Option<VocabEditorState>,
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
            vocab_editor: None,
            scroll_offset: 0,
            error: None,
        }
    }

    pub fn selected_field(&self) -> SettingsField {
        let idx = self.selected_index.min(SettingsField::ALL.len() - 1);
        SettingsField::ALL[idx]
    }

    pub fn is_editing(&self) -> bool {
        self.editing.is_some() || self.vocab_editor.is_some()
    }

    pub fn is_vocab_editor_open(&self) -> bool {
        self.vocab_editor.is_some()
    }

    pub fn is_vocab_typing(&self) -> bool {
        self.vocab_editor
            .as_ref()
            .is_some_and(VocabEditorState::is_typing)
    }

    pub fn open_vocab_editor(&mut self) {
        self.error = None;
        self.vocab_editor = Some(VocabEditorState::new(
            self.config.gemini_custom_vocabulary.clone(),
        ));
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
            SettingsField::DefaultAgentCli => self.config.default_agent_cli.as_str().to_string(),
            SettingsField::DefaultAgentModel => {
                self.config.default_agent_model.clone().unwrap_or_default()
            }
            SettingsField::TuiFocusShortcut => self.config.tui_focus_shortcut.clone(),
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
            SettingsField::GeminiCustomVocabulary => self.config.gemini_custom_vocabulary.join(", "),
            SettingsField::GeminiApiBaseUrl => self.config.gemini_api_base_url.clone(),
            SettingsField::SummarizerApiUrl => self.config.summarizer_api_url.clone(),
            SettingsField::SummarizerModel => self.config.summarizer_model.clone(),
            SettingsField::PromptClarificationMode => {
                self.config.prompt_clarification_mode.as_str().to_string()
            }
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
            SettingsField::DefaultAgentCli => {
                self.config.default_agent_cli = match self.config.default_agent_cli {
                    AgentCli::Omp => AgentCli::Agy,
                    AgentCli::Agy => AgentCli::Omp,
                };
            }
            SettingsField::VoiceProvider => {
                self.config.voice_provider = self.config.voice_provider.other();
            }
            SettingsField::PromptClarificationMode => {
                self.config.prompt_clarification_mode =
                    self.config.prompt_clarification_mode.other();
            }
            _ => {}
        }
    }

    pub fn cycle_model_preset(&mut self, forward: bool) {
        let current = self
            .config
            .default_agent_model
            .as_deref()
            .map(str::trim)
            .unwrap_or("");
        let len = DEFAULT_AGENT_MODEL_PRESETS.len();
        let next_idx = match DEFAULT_AGENT_MODEL_PRESETS
            .iter()
            .position(|preset| *preset == current)
        {
            Some(idx) if forward => (idx + 1) % len,
            Some(idx) => (idx + len - 1) % len,
            None if forward => 1.min(len - 1),
            None => len - 1,
        };
        let next = DEFAULT_AGENT_MODEL_PRESETS[next_idx];
        self.config.default_agent_model = (!next.is_empty()).then(|| next.to_string());
    }

    pub fn cycle_shortcut_preset(&mut self, forward: bool) {
        let current = self.config.tui_focus_shortcut.trim();
        let len = TUI_FOCUS_SHORTCUT_PRESETS.len();
        let next_idx = match TUI_FOCUS_SHORTCUT_PRESETS
            .iter()
            .position(|preset| *preset == current)
        {
            Some(idx) if forward => (idx + 1) % len,
            Some(idx) => (idx + len - 1) % len,
            None if forward => 0,
            None => len - 1,
        };
        self.config.tui_focus_shortcut = TUI_FOCUS_SHORTCUT_PRESETS[next_idx].to_string();
    }

    pub fn apply_field_value(&mut self, field: SettingsField, raw: &str) -> Result<(), String> {
        let trimmed = raw.trim();
        let opt = (!trimmed.is_empty()).then(|| trimmed.to_string());
        match field {
            SettingsField::DefaultAgentCli | SettingsField::VoiceProvider => {}
            SettingsField::DefaultAgentModel => {
                self.config.default_agent_model = opt;
            }
            SettingsField::TuiFocusShortcut => {
                let spec = parse_shortcut(trimmed)?;
                self.config.tui_focus_shortcut = spec.canonical();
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
            SettingsField::GeminiCustomVocabulary => {
                self.config.gemini_custom_vocabulary = parse_custom_vocabulary(trimmed);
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
            SettingsField::PromptClarificationMode => {
                if let Some(v) = opt {
                    self.config.prompt_clarification_mode = PromptClarificationMode::parse(&v)
                        .ok_or_else(|| {
                            format!(
                                "invalid prompt_clarification_mode '{v}' (expected 'live' or 'supervisor')"
                            )
                        })?;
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
        let shared_key_changed = self.config.gemini_api_key != self.original.gemini_api_key
            || self.config.openai_api_key != self.original.openai_api_key;

        let immediate_changed = self.config.default_agent_cli != self.original.default_agent_cli
            || self.config.default_agent_model != self.original.default_agent_model
            || self.config.tui_focus_shortcut != self.original.tui_focus_shortcut
            || self.config.project_roots != self.original.project_roots
            || self.config.summarizer_api_url != self.original.summarizer_api_url
            || self.config.summarizer_api_key != self.original.summarizer_api_key
            || self.config.summarizer_model != self.original.summarizer_model
            || self.config.prompt_clarification_mode != self.original.prompt_clarification_mode;

        let reconnect_changed = self.config.voice_provider != self.original.voice_provider
            || (self.config.voice_speed - self.original.voice_speed).abs() > f32::EPSILON
            || self.config.voice_idle_sleep_ms != self.original.voice_idle_sleep_ms
            || self.config.elevenlabs_api_key != self.original.elevenlabs_api_key
            || self.config.elevenlabs_realtime_model != self.original.elevenlabs_realtime_model
            || self.config.elevenlabs_realtime_voice != self.original.elevenlabs_realtime_voice
            || self.config.elevenlabs_language != self.original.elevenlabs_language
            || self.config.elevenlabs_api_base_url != self.original.elevenlabs_api_base_url
            || self.config.openai_realtime_model != self.original.openai_realtime_model
            || self.config.openai_realtime_voice != self.original.openai_realtime_voice
            || self.config.gemini_live_model != self.original.gemini_live_model
            || self.config.gemini_live_voice != self.original.gemini_live_voice
            || self.config.gemini_language != self.original.gemini_language
            || self.config.gemini_thinking_level != self.original.gemini_thinking_level
            || self.config.gemini_custom_vocabulary != self.original.gemini_custom_vocabulary
            || self.config.gemini_api_base_url != self.original.gemini_api_base_url;

        match (immediate_changed, reconnect_changed, shared_key_changed) {
            (false, false, true) => {
                "Settings saved. Summarizer key changes apply immediately; Realtime voice uses the new key on next reconnect.".to_string()
            }
            (true, true, _) | (true, false, true) | (false, true, true) => {
                "Settings saved. Agent defaults, project roots, and summarizer settings apply immediately; voice settings and voice API key changes apply on next voice reconnect.".to_string()
            }
            (true, false, false) => {
                "Settings saved. Agent defaults, project roots, and summarizer settings apply immediately.".to_string()
            }
            (false, true, false) => {
                "Settings saved. Voice settings and voice API key changes apply on next voice reconnect.".to_string()
            }
            (false, false, false) => "Settings saved.".to_string(),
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
    if let Some(editor) = state.vocab_editor.as_mut() {
        if editor.is_typing() {
            match (key.code, key.modifiers) {
                (KeyCode::Char('s'), KeyModifiers::CONTROL) => {
                    if editor.commit_input().is_err() {
                        return SettingsKeyOutcome::Continue;
                    }
                    let items = state.vocab_editor.take().expect("vocab editor open").items;
                    state.config.gemini_custom_vocabulary = items;
                    state.error = None;
                    let notice = state.save_notice();
                    return SettingsKeyOutcome::Save(state.config.clone(), notice);
                }
                (KeyCode::Esc, _) => {
                    editor.editing = None;
                    editor.error = None;
                    return SettingsKeyOutcome::Continue;
                }
                (KeyCode::Enter, _) => {
                    let _ = editor.commit_input();
                    return SettingsKeyOutcome::Continue;
                }
                (KeyCode::Backspace, _) => {
                    if let Some(buf) = editor.buffer_mut() {
                        buf.pop();
                    }
                    return SettingsKeyOutcome::Continue;
                }
                (KeyCode::Char('u'), KeyModifiers::CONTROL) => {
                    if let Some(buf) = editor.buffer_mut() {
                        buf.clear();
                    }
                    return SettingsKeyOutcome::Continue;
                }
                (KeyCode::Char(c), m) if m == KeyModifiers::NONE || m == KeyModifiers::SHIFT => {
                    if let Some(buf) = editor.buffer_mut() {
                        buf.push(c);
                    }
                    return SettingsKeyOutcome::Continue;
                }
                _ => return SettingsKeyOutcome::Continue,
            }
        }

        match (key.code, key.modifiers) {
            (KeyCode::Esc, _) => {
                state.vocab_editor = None;
                return SettingsKeyOutcome::Continue;
            }
            (KeyCode::Enter, KeyModifiers::NONE) => {
                let items = state.vocab_editor.take().expect("vocab editor open").items;
                state.config.gemini_custom_vocabulary = items;
                state.error = None;
                return SettingsKeyOutcome::Continue;
            }
            (KeyCode::Char('s'), KeyModifiers::CONTROL) => {
                let items = state.vocab_editor.take().expect("vocab editor open").items;
                state.config.gemini_custom_vocabulary = items;
                state.error = None;
                let notice = state.save_notice();
                return SettingsKeyOutcome::Save(state.config.clone(), notice);
            }
            (KeyCode::Up, _) | (KeyCode::Char('k'), KeyModifiers::NONE) => {
                editor.error = None;
                editor.move_up();
                return SettingsKeyOutcome::Continue;
            }
            (KeyCode::Down, _) | (KeyCode::Char('j'), KeyModifiers::NONE) => {
                editor.error = None;
                editor.move_down();
                return SettingsKeyOutcome::Continue;
            }
            (KeyCode::Char('a'), KeyModifiers::NONE)
            | (KeyCode::Char('n'), KeyModifiers::NONE) => {
                editor.start_add();
                return SettingsKeyOutcome::Continue;
            }
            (KeyCode::Char('e'), KeyModifiers::NONE)
            | (KeyCode::Char('i'), KeyModifiers::NONE)
            | (KeyCode::Char(' '), KeyModifiers::NONE) => {
                editor.start_edit();
                return SettingsKeyOutcome::Continue;
            }
            (KeyCode::Char('d'), KeyModifiers::NONE)
            | (KeyCode::Backspace, _)
            | (KeyCode::Delete, _) => {
                editor.delete_selected();
                return SettingsKeyOutcome::Continue;
            }
            _ => return SettingsKeyOutcome::Continue,
        }
    }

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
            } else if field.is_list() && key.code == KeyCode::Char(' ') {
                state.open_vocab_editor();
            } else if field == SettingsField::DefaultAgentModel
                && matches!(key.code, KeyCode::Left | KeyCode::Right)
            {
                state.cycle_model_preset(key.code == KeyCode::Right);
            } else if field == SettingsField::TuiFocusShortcut
                && matches!(key.code, KeyCode::Left | KeyCode::Right)
            {
                state.cycle_shortcut_preset(key.code == KeyCode::Right);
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
            } else if field.is_list() {
                state.open_vocab_editor();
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
        } else if is_selected && field.is_list() {
            spans.push(Span::styled(
                "  (Space/e: manage)",
                Style::default().fg(Color::DarkGray),
            ));
        } else if is_selected
            && (field == SettingsField::DefaultAgentModel
                || field == SettingsField::TuiFocusShortcut)
        {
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

    if let Some(editor) = &state.vocab_editor {
        render_vocab_editor(frame, area, editor);
    }
}

fn render_vocab_editor(frame: &mut Frame<'_>, area: Rect, editor: &VocabEditorState) {
    let modal_w = area.width.saturating_sub(8).clamp(32, 64);
    let desired_h = (editor.items.len() as u16).saturating_add(7);
    let modal_h = area.height.saturating_sub(2).clamp(8, desired_h.max(10));
    let x = area.x + area.width.saturating_sub(modal_w) / 2;
    let y = area.y + area.height.saturating_sub(modal_h) / 2;
    let modal = Rect::new(x, y, modal_w, modal_h);

    let mut lines: Vec<Line<'_>> = Vec::new();
    if editor.items.is_empty() && !matches!(editor.editing, Some(VocabEditMode::Add(_))) {
        lines.push(Line::from(Span::styled(
            "  (no terms yet — press 'a' to add)",
            Style::default().fg(Color::DarkGray),
        )));
    } else {
        for (idx, item) in editor.items.iter().enumerate() {
            let is_selected = idx == editor.selected && editor.editing.is_none();
            if let Some(VocabEditMode::Edit { index, buffer }) = &editor.editing
                && *index == idx
            {
                lines.push(Line::from(vec![
                    Span::styled(
                        "▸ ",
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        buffer.clone(),
                        Style::default()
                            .fg(Color::White)
                            .bg(Color::Indexed(236))
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled("▌", Style::default().fg(Color::Cyan)),
                ]));
            } else {
                let prefix = if is_selected { "▸ " } else { "  " };
                let style = if is_selected {
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::White)
                };
                lines.push(Line::from(Span::styled(format!("{prefix}{item}"), style)));
            }
        }
    }

    if let Some(VocabEditMode::Add(buffer)) = &editor.editing {
        lines.push(Line::from(vec![
            Span::styled(
                "+ ",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                buffer.clone(),
                Style::default()
                    .fg(Color::White)
                    .bg(Color::Indexed(236))
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("▌", Style::default().fg(Color::Green)),
        ]));
    }

    if let Some(err) = &editor.error {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!(" ✗ {err}"),
            Style::default()
                .fg(Color::Red)
                .add_modifier(Modifier::BOLD),
        )));
    }

    let inner_height = modal.height.saturating_sub(2) as usize;
    let total_lines = lines.len();
    let max_scroll = total_lines.saturating_sub(inner_height);
    let focus_idx = match &editor.editing {
        Some(VocabEditMode::Add(_)) => total_lines.saturating_sub(1),
        Some(VocabEditMode::Edit { index, .. }) => *index,
        None => editor.selected,
    };
    let scroll_y = focus_idx
        .saturating_add(1)
        .saturating_sub(inner_height)
        .min(max_scroll) as u16;

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::Yellow))
        .padding(Padding::horizontal(1))
        .title(Span::styled(
            format!(" Custom Vocabulary ({}) ", editor.items.len()),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));

    frame.render_widget(Clear, modal);
    frame.render_widget(Paragraph::new(lines).scroll((scroll_y, 0)).block(block), modal);
}
