use std::sync::atomic::{AtomicU64, Ordering};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use hypersession_core::config::{
    MAX_GEMINI_VAD_SILENCE_DURATION_MS, MAX_VOICE_SPEED, MIN_GEMINI_VAD_SILENCE_DURATION_MS,
    MIN_VOICE_SPEED, normalize_elevenlabs_turn_eagerness, parse_custom_vocabulary,
    parse_project_roots, parse_shortcut,
};
pub use hypersession_core::{
    ELEVENLABS_REALTIME_VOICE_FALLBACK_OPTIONS, GEMINI_API_BASE_URL_OPTIONS,
    GEMINI_LIVE_MODEL_FALLBACK_OPTIONS, OPENAI_REALTIME_MODEL_FALLBACK_OPTIONS, OptionChoice,
    SettingsOptionCatalog,
};
use hypersession_core::{AgentCli, AppConfig, PromptClarificationMode, VoiceProvider};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph};

/// Preset step increment used when adjusting `voice_speed` with arrows or `+/-`.
pub const VOICE_SPEED_STEP: f32 = 0.05;

/// Larger step increment used when adjusting `voice_speed` with `Shift+Left`/`Shift+Right`.
pub const VOICE_SPEED_LARGE_STEP: f32 = 0.25;

/// Process-wide monotonic counter for background settings discovery requests
/// so late responses from a closed Settings session cannot collide with a reopened one.
static NEXT_DISCOVERY_GENERATION: AtomicU64 = AtomicU64::new(1);

fn picker_max_index(field: SettingsField, opts_len: usize) -> usize {
    if field.is_strict_option() {
        opts_len.saturating_sub(1)
    } else {
        opts_len
    }
}

/// Number of items skipped by `Shift+Left`/`Shift+Right` and `PageUp`/`PageDown`.
const OPTION_JUMP_STEP: isize = 10;

/// Active state for the visual option picker modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OptionPickerState {
    pub field: SettingsField,
    pub selected: usize,
}

pub const DEFAULT_AGENT_CLI_OPTIONS: &[OptionChoice] = &[
    OptionChoice::static_choice("omp", "omp"),
    OptionChoice::static_choice("agy", "agy"),
];

pub const VOICE_PROVIDER_OPTIONS: &[OptionChoice] = &[
    OptionChoice::static_choice("elevenlabs", "elevenlabs"),
    OptionChoice::static_choice("openai", "openai"),
    OptionChoice::static_choice("gemini", "gemini"),
];

pub const PROMPT_CLARIFICATION_MODE_OPTIONS: &[OptionChoice] = &[
    OptionChoice::static_choice("live", "live"),
    OptionChoice::static_choice("supervisor", "supervisor"),
];

pub const DEFAULT_AGENT_MODEL_OPTIONS: &[OptionChoice] = &[
    OptionChoice::static_choice("", "(auto / CLI default)"),
    OptionChoice::static_choice(
        "gemini-pro-orchestrator-neon",
        "gemini-pro-orchestrator-neon",
    ),
    OptionChoice::static_choice("gemini-pro-orchestrator", "gemini-pro-orchestrator"),
    OptionChoice::static_choice("gemini-4-neon-high", "gemini-4-neon-high"),
    OptionChoice::static_choice("gemini-4-neon-medium", "gemini-4-neon-medium"),
    OptionChoice::static_choice("gemini-helium-medium", "gemini-helium-medium"),
    OptionChoice::static_choice("gemini-4-carbon-high", "gemini-4-carbon-high"),
    OptionChoice::static_choice(
        "anthropic/claude-sonnet-5-5",
        "anthropic/claude-sonnet-5-5",
    ),
    OptionChoice::static_choice("anthropic/claude-opus-5-5", "anthropic/claude-opus-5-5"),
];

pub const TUI_FOCUS_SHORTCUT_OPTIONS: &[OptionChoice] = &[
    OptionChoice::static_choice("super+section", "super+section (Super+§)"),
    OptionChoice::static_choice("super+home", "super+home"),
    OptionChoice::static_choice("alt+h", "alt+h"),
    OptionChoice::static_choice("ctrl+shift+h", "ctrl+shift+h"),
    OptionChoice::static_choice("home", "home"),
];

pub const VOICE_SPEED_OPTIONS: &[OptionChoice] = &[
    OptionChoice::static_choice("0.75", "0.75x"),
    OptionChoice::static_choice("0.85", "0.85x"),
    OptionChoice::static_choice("0.9", "0.90x"),
    OptionChoice::static_choice("0.95", "0.95x"),
    OptionChoice::static_choice("1", "1.00x"),
    OptionChoice::static_choice("1.05", "1.05x"),
    OptionChoice::static_choice("1.1", "1.10x"),
    OptionChoice::static_choice("1.15", "1.15x (default)"),
    OptionChoice::static_choice("1.2", "1.20x"),
    OptionChoice::static_choice("1.25", "1.25x"),
    OptionChoice::static_choice("1.35", "1.35x"),
    OptionChoice::static_choice("1.5", "1.50x"),
];

pub const VOICE_IDLE_SLEEP_MS_OPTIONS: &[OptionChoice] = &[
    OptionChoice::static_choice("0", "0 (disabled)"),
    OptionChoice::static_choice("5000", "5000 (5s)"),
    OptionChoice::static_choice("10000", "10000 (10s)"),
    OptionChoice::static_choice("15000", "15000 (15s, default)"),
    OptionChoice::static_choice("30000", "30000 (30s)"),
    OptionChoice::static_choice("60000", "60000 (1m)"),
    OptionChoice::static_choice("120000", "120000 (2m)"),
    OptionChoice::static_choice("300000", "300000 (5m)"),
];

pub const ELEVENLABS_REALTIME_MODEL_OPTIONS: &[OptionChoice] = &[
    OptionChoice::static_choice(
        "eleven_realtime_v1_max",
        "eleven_realtime_v1_max (best tool calling)",
    ),
    OptionChoice::static_choice(
        "eleven_realtime_v1_mini",
        "eleven_realtime_v1_mini (faster)",
    ),
];

pub const ELEVENLABS_REALTIME_VOICE_OPTIONS: &[OptionChoice] =
    ELEVENLABS_REALTIME_VOICE_FALLBACK_OPTIONS;

pub const ELEVENLABS_LANGUAGE_OPTIONS: &[OptionChoice] = &[
    OptionChoice::static_choice("", "(auto-detect)"),
    OptionChoice::static_choice("en", "en (English)"),
    OptionChoice::static_choice("fr", "fr (French)"),
    OptionChoice::static_choice("de", "de (German)"),
    OptionChoice::static_choice("es", "es (Spanish)"),
    OptionChoice::static_choice("it", "it (Italian)"),
    OptionChoice::static_choice("pt", "pt (Portuguese)"),
    OptionChoice::static_choice("nl", "nl (Dutch)"),
    OptionChoice::static_choice("ja", "ja (Japanese)"),
    OptionChoice::static_choice("ko", "ko (Korean)"),
    OptionChoice::static_choice("zh", "zh (Chinese)"),
];

pub const ELEVENLABS_TURN_EAGERNESS_OPTIONS: &[OptionChoice] = &[
    OptionChoice::static_choice("low", "low (patient, default)"),
    OptionChoice::static_choice("medium", "medium (balanced)"),
    OptionChoice::static_choice("high", "high (fast)"),
];

pub const ELEVENLABS_API_BASE_URL_OPTIONS: &[OptionChoice] = &[
    OptionChoice::static_choice(
        "https://api.elevenlabs.io",
        "https://api.elevenlabs.io (Global)",
    ),
    OptionChoice::static_choice(
        "https://api.us.elevenlabs.io",
        "https://api.us.elevenlabs.io (US)",
    ),
    OptionChoice::static_choice(
        "https://api.eu.residency.elevenlabs.io",
        "https://api.eu.residency.elevenlabs.io (EU)",
    ),
    OptionChoice::static_choice(
        "https://api.in.residency.elevenlabs.io",
        "https://api.in.residency.elevenlabs.io (India)",
    ),
    OptionChoice::static_choice(
        "https://api.sg.residency.elevenlabs.io",
        "https://api.sg.residency.elevenlabs.io (Singapore)",
    ),
];

pub const OPENAI_REALTIME_MODEL_OPTIONS: &[OptionChoice] = OPENAI_REALTIME_MODEL_FALLBACK_OPTIONS;

pub const OPENAI_REALTIME_VOICE_OPTIONS: &[OptionChoice] = &[
    OptionChoice::static_choice("marin", "marin"),
    OptionChoice::static_choice("cedar", "cedar"),
    OptionChoice::static_choice("alloy", "alloy"),
    OptionChoice::static_choice("ash", "ash"),
    OptionChoice::static_choice("ballad", "ballad"),
    OptionChoice::static_choice("coral", "coral"),
    OptionChoice::static_choice("echo", "echo"),
    OptionChoice::static_choice("sage", "sage"),
    OptionChoice::static_choice("shimmer", "shimmer"),
    OptionChoice::static_choice("verse", "verse"),
];

pub const GEMINI_LIVE_MODEL_OPTIONS: &[OptionChoice] = GEMINI_LIVE_MODEL_FALLBACK_OPTIONS;

pub const GEMINI_LIVE_VOICE_OPTIONS: &[OptionChoice] = &[
    OptionChoice::static_choice("Kore", "Kore"),
    OptionChoice::static_choice("Puck", "Puck"),
    OptionChoice::static_choice("Charon", "Charon"),
    OptionChoice::static_choice("Fenrir", "Fenrir"),
    OptionChoice::static_choice("Aoede", "Aoede"),
    OptionChoice::static_choice("Leda", "Leda"),
    OptionChoice::static_choice("Orus", "Orus"),
    OptionChoice::static_choice("Zephyr", "Zephyr"),
];

pub const GEMINI_LANGUAGE_OPTIONS: &[OptionChoice] = &[
    OptionChoice::static_choice("", "(auto-detect)"),
    OptionChoice::static_choice("en-US", "en-US (English US)"),
    OptionChoice::static_choice("en-GB", "en-GB (English UK)"),
    OptionChoice::static_choice("fr-FR", "fr-FR (French)"),
    OptionChoice::static_choice("de-DE", "de-DE (German)"),
    OptionChoice::static_choice("es-ES", "es-ES (Spanish)"),
    OptionChoice::static_choice("it-IT", "it-IT (Italian)"),
    OptionChoice::static_choice("pt-BR", "pt-BR (Portuguese BR)"),
    OptionChoice::static_choice("ja-JP", "ja-JP (Japanese)"),
    OptionChoice::static_choice("ko-KR", "ko-KR (Korean)"),
    OptionChoice::static_choice("zh-CN", "zh-CN (Chinese)"),
];

pub const GEMINI_THINKING_LEVEL_OPTIONS: &[OptionChoice] = &[
    OptionChoice::static_choice("", "(unset / off)"),
    OptionChoice::static_choice("minimal", "minimal"),
    OptionChoice::static_choice("low", "low (default)"),
    OptionChoice::static_choice("medium", "medium"),
    OptionChoice::static_choice("high", "high"),
];

pub const GEMINI_VAD_SILENCE_DURATION_MS_OPTIONS: &[OptionChoice] = &[
    OptionChoice::static_choice("500", "500 (0.5s)"),
    OptionChoice::static_choice("700", "700 (0.7s)"),
    OptionChoice::static_choice("1000", "1000 (1.0s, default)"),
    OptionChoice::static_choice("1200", "1200 (1.2s)"),
    OptionChoice::static_choice("1500", "1500 (1.5s)"),
    OptionChoice::static_choice("1800", "1800 (1.8s)"),
    OptionChoice::static_choice("2500", "2500 (2.5s)"),
];

pub const SUMMARIZER_API_URL_OPTIONS: &[OptionChoice] = &[
    OptionChoice::static_choice(
        "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions",
        "Gemini (OpenAI-compat)",
    ),
    OptionChoice::static_choice("https://api.openai.com/v1/chat/completions", "OpenAI"),
    OptionChoice::static_choice(
        "http://localhost:11434/v1/chat/completions",
        "Ollama (local)",
    ),
];

pub const SUMMARIZER_MODEL_OPTIONS: &[OptionChoice] = &[
    OptionChoice::static_choice("gemini-3.5-flash-lite", "gemini-3.5-flash-lite (default)"),
    OptionChoice::static_choice("gemini-2.5-flash-lite", "gemini-2.5-flash-lite"),
    OptionChoice::static_choice("gemini-2.5-flash", "gemini-2.5-flash"),
    OptionChoice::static_choice("gpt-4.1-mini", "gpt-4.1-mini"),
    OptionChoice::static_choice("gpt-4.1-nano", "gpt-4.1-nano"),
    OptionChoice::static_choice("gpt-4o-mini", "gpt-4o-mini"),
];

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
    ElevenlabsTurnEagerness,
    ElevenlabsApiBaseUrl,
    OpenaiRealtimeModel,
    OpenaiRealtimeVoice,
    GeminiLiveModel,
    GeminiLiveVoice,
    GeminiLanguage,
    GeminiThinkingLevel,
    GeminiVadSilenceDurationMs,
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
        Self::ElevenlabsTurnEagerness,
        Self::ElevenlabsApiBaseUrl,
        Self::OpenaiRealtimeModel,
        Self::OpenaiRealtimeVoice,
        Self::GeminiLiveModel,
        Self::GeminiLiveVoice,
        Self::GeminiLanguage,
        Self::GeminiThinkingLevel,
        Self::GeminiVadSilenceDurationMs,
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
            | Self::ElevenlabsTurnEagerness
            | Self::ElevenlabsApiBaseUrl
            | Self::OpenaiRealtimeModel
            | Self::OpenaiRealtimeVoice
            | Self::GeminiLiveModel
            | Self::GeminiLiveVoice
            | Self::GeminiLanguage
            | Self::GeminiThinkingLevel
            | Self::GeminiVadSilenceDurationMs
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
            Self::ElevenlabsTurnEagerness => "elevenlabs_turn_eagerness",
            Self::ElevenlabsApiBaseUrl => "elevenlabs_api_base_url",
            Self::OpenaiRealtimeModel => "openai_realtime_model",
            Self::OpenaiRealtimeVoice => "openai_realtime_voice",
            Self::GeminiLiveModel => "gemini_live_model",
            Self::GeminiLiveVoice => "gemini_live_voice",
            Self::GeminiLanguage => "gemini_language",
            Self::GeminiThinkingLevel => "gemini_thinking_level",
            Self::GeminiVadSilenceDurationMs => "gemini_vad_silence_duration_ms",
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

    pub fn is_strict_option(self) -> bool {
        matches!(
            self,
            Self::DefaultAgentCli
                | Self::VoiceProvider
                | Self::PromptClarificationMode
                | Self::ElevenlabsTurnEagerness
                | Self::GeminiThinkingLevel
        )
    }

    pub fn is_list(self) -> bool {
        matches!(self, Self::GeminiCustomVocabulary)
    }

    pub fn options(self) -> Option<&'static [OptionChoice]> {
        match self {
            Self::DefaultAgentModel => Some(DEFAULT_AGENT_MODEL_OPTIONS),
            Self::TuiFocusShortcut => Some(TUI_FOCUS_SHORTCUT_OPTIONS),
            Self::VoiceSpeed => Some(VOICE_SPEED_OPTIONS),
            Self::VoiceIdleSleepMs => Some(VOICE_IDLE_SLEEP_MS_OPTIONS),
            Self::ElevenlabsRealtimeModel => Some(ELEVENLABS_REALTIME_MODEL_OPTIONS),
            Self::ElevenlabsRealtimeVoice => Some(ELEVENLABS_REALTIME_VOICE_OPTIONS),
            Self::ElevenlabsLanguage => Some(ELEVENLABS_LANGUAGE_OPTIONS),
            Self::ElevenlabsTurnEagerness => Some(ELEVENLABS_TURN_EAGERNESS_OPTIONS),
            Self::ElevenlabsApiBaseUrl => Some(ELEVENLABS_API_BASE_URL_OPTIONS),
            Self::OpenaiRealtimeModel => Some(OPENAI_REALTIME_MODEL_OPTIONS),
            Self::OpenaiRealtimeVoice => Some(OPENAI_REALTIME_VOICE_OPTIONS),
            Self::GeminiLiveModel => Some(GEMINI_LIVE_MODEL_OPTIONS),
            Self::GeminiLiveVoice => Some(GEMINI_LIVE_VOICE_OPTIONS),
            Self::GeminiLanguage => Some(GEMINI_LANGUAGE_OPTIONS),
            Self::GeminiThinkingLevel => Some(GEMINI_THINKING_LEVEL_OPTIONS),
            Self::GeminiVadSilenceDurationMs => Some(GEMINI_VAD_SILENCE_DURATION_MS_OPTIONS),
            Self::GeminiApiBaseUrl => Some(GEMINI_API_BASE_URL_OPTIONS),
            Self::SummarizerApiUrl => Some(SUMMARIZER_API_URL_OPTIONS),
            Self::SummarizerModel => Some(SUMMARIZER_MODEL_OPTIONS),
            Self::DefaultAgentCli
            | Self::VoiceProvider
            | Self::PromptClarificationMode
            | Self::GeminiCustomVocabulary
            | Self::ProjectRoots
            | Self::ElevenlabsApiKey
            | Self::OpenaiApiKey
            | Self::GeminiApiKey
            | Self::SummarizerApiKey => None,
        }
    }

    pub fn has_options(self) -> bool {
        self.options().is_some()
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
    pub option_picker: Option<OptionPickerState>,
    pub catalog: SettingsOptionCatalog,
    pub discovering: bool,
    pub discovery_generation: u64,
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
            option_picker: None,
            catalog: SettingsOptionCatalog::default(),
            discovering: false,
            discovery_generation: 0,
            scroll_offset: 0,
            error: None,
        }
    }

    pub fn visible_fields(&self) -> Vec<SettingsField> {
        let mut fields = vec![
            SettingsField::DefaultAgentCli,
            SettingsField::DefaultAgentModel,
            SettingsField::TuiFocusShortcut,
            SettingsField::ProjectRoots,
            SettingsField::VoiceProvider,
            SettingsField::VoiceIdleSleepMs,
        ];
        match self.config.voice_provider {
            VoiceProvider::Elevenlabs => fields.extend_from_slice(&[
                SettingsField::ElevenlabsRealtimeModel,
                SettingsField::ElevenlabsRealtimeVoice,
                SettingsField::ElevenlabsLanguage,
                SettingsField::ElevenlabsTurnEagerness,
                SettingsField::ElevenlabsApiBaseUrl,
            ]),
            VoiceProvider::Openai => fields.extend_from_slice(&[
                SettingsField::VoiceSpeed,
                SettingsField::OpenaiRealtimeModel,
                SettingsField::OpenaiRealtimeVoice,
            ]),
            VoiceProvider::Gemini => fields.extend_from_slice(&[
                SettingsField::GeminiLiveModel,
                SettingsField::GeminiLiveVoice,
                SettingsField::GeminiLanguage,
                SettingsField::GeminiThinkingLevel,
                SettingsField::GeminiVadSilenceDurationMs,
                SettingsField::GeminiCustomVocabulary,
                SettingsField::GeminiApiBaseUrl,
            ]),
        }
        fields.extend_from_slice(&[
            SettingsField::SummarizerApiUrl,
            SettingsField::SummarizerModel,
            SettingsField::PromptClarificationMode,
            SettingsField::ElevenlabsApiKey,
            SettingsField::OpenaiApiKey,
            SettingsField::GeminiApiKey,
            SettingsField::SummarizerApiKey,
        ]);
        fields
    }

    pub fn selected_field(&self) -> SettingsField {
        let visible = self.visible_fields();
        let idx = self.selected_index.min(visible.len().saturating_sub(1));
        visible[idx]
    }

    pub fn begin_discovery(&mut self) -> u64 {
        let generation = NEXT_DISCOVERY_GENERATION.fetch_add(1, Ordering::Relaxed);
        self.discovery_generation = generation;
        self.discovering = true;
        generation
    }

    pub fn apply_discovered_catalog(
        &mut self,
        generation: u64,
        catalog: SettingsOptionCatalog,
    ) -> bool {
        if generation != self.discovery_generation {
            return false;
        }
        self.catalog = catalog;
        self.discovering = false;
        if let Some(field) = self.option_picker.as_ref().map(|p| p.field) {
            let max_idx = self
                .options_for(field)
                .map(|opts| picker_max_index(field, opts.len()))
                .unwrap_or(0);
            if let Some(picker) = self.option_picker.as_mut()
                && picker.selected > max_idx
            {
                picker.selected = max_idx;
            }
        }
        true
    }

    pub fn finish_discovery_error(&mut self, generation: u64) {
        if generation == self.discovery_generation {
            self.discovering = false;
        }
    }

    pub fn options_for(&self, field: SettingsField) -> Option<Vec<OptionChoice>> {
        match field {
            SettingsField::DefaultAgentCli => Some(DEFAULT_AGENT_CLI_OPTIONS.to_vec()),
            SettingsField::VoiceProvider => Some(VOICE_PROVIDER_OPTIONS.to_vec()),
            SettingsField::PromptClarificationMode => {
                Some(PROMPT_CLARIFICATION_MODE_OPTIONS.to_vec())
            }
            SettingsField::DefaultAgentModel => Some(
                self.catalog
                    .agent_models_for(self.config.default_agent_cli)
                    .to_vec(),
            ),
            SettingsField::ElevenlabsRealtimeVoice => Some(self.catalog.elevenlabs_voices.clone()),
            SettingsField::OpenaiRealtimeModel => Some(self.catalog.openai_realtime_models.clone()),
            SettingsField::GeminiLiveModel => Some(self.catalog.gemini_live_models.clone()),
            SettingsField::SummarizerModel => Some(
                self.catalog
                    .summarizer_models_for(&self.config.summarizer_api_url),
            ),
            other => other.options().map(<[OptionChoice]>::to_vec),
        }
    }

    pub fn option_position_label(&self, field: SettingsField) -> Option<String> {
        let opts = self.options_for(field)?;
        if opts.is_empty() {
            return None;
        }
        match opts
            .iter()
            .position(|choice| self.matches_option(field, choice.value.as_ref()))
        {
            Some(idx) => Some(format!("({}/{})", idx + 1, opts.len())),
            None => Some("(custom)".to_string()),
        }
    }

    pub fn is_editing(&self) -> bool {
        self.editing.is_some() || self.vocab_editor.is_some() || self.option_picker.is_some()
    }

    pub fn is_option_picker_open(&self) -> bool {
        self.option_picker.is_some()
    }

    pub fn is_option_picker_strict(&self) -> bool {
        self.option_picker
            .as_ref()
            .is_some_and(|p| p.field.is_strict_option())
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

    pub fn matches_option(&self, field: SettingsField, choice_value: &str) -> bool {
        if field == SettingsField::VoiceSpeed {
            choice_value
                .parse::<f32>()
                .is_ok_and(|target| (self.config.voice_speed - target).abs() < 0.001)
        } else {
            self.field_raw_value(field).trim() == choice_value
        }
    }

    pub fn open_option_picker(&mut self, field: SettingsField) {
        let Some(opts) = self.options_for(field) else {
            return;
        };
        let fallback = if field.is_strict_option() {
            0
        } else {
            opts.len()
        };
        let selected = opts
            .iter()
            .position(|choice| self.matches_option(field, choice.value.as_ref()))
            .unwrap_or(fallback);
        self.error = None;
        self.option_picker = Some(OptionPickerState { field, selected });
    }

    pub fn move_up(&mut self) {
        if self.selected_index > 0 {
            self.selected_index -= 1;
        }
    }

    pub fn move_down(&mut self) {
        let visible_len = self.visible_fields().len();
        if self.selected_index + 1 < visible_len {
            self.selected_index += 1;
        }
    }

    pub fn jump_next_section(&mut self) {
        let visible = self.visible_fields();
        let current = self.selected_field().section();
        let starts = section_start_indices(&visible);
        let current_pos = starts
            .iter()
            .position(|&idx| visible[idx].section() == current)
            .unwrap_or(0);
        let next_pos = (current_pos + 1) % starts.len();
        self.selected_index = starts[next_pos];
    }

    pub fn jump_prev_section(&mut self) {
        let visible = self.visible_fields();
        let current = self.selected_field().section();
        let starts = section_start_indices(&visible);
        let current_pos = starts
            .iter()
            .position(|&idx| visible[idx].section() == current)
            .unwrap_or(0);
        let prev_pos = (current_pos + starts.len() - 1) % starts.len();
        self.selected_index = starts[prev_pos];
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
            SettingsField::ElevenlabsTurnEagerness => self.config.elevenlabs_turn_eagerness.clone(),
            SettingsField::ElevenlabsApiBaseUrl => self.config.elevenlabs_api_base_url.clone(),
            SettingsField::OpenaiRealtimeModel => self.config.openai_realtime_model.clone(),
            SettingsField::OpenaiRealtimeVoice => self.config.openai_realtime_voice.clone(),
            SettingsField::GeminiLiveModel => self.config.gemini_live_model.clone(),
            SettingsField::GeminiLiveVoice => self.config.gemini_live_voice.clone(),
            SettingsField::GeminiLanguage => self.config.gemini_language.clone().unwrap_or_default(),
            SettingsField::GeminiThinkingLevel => {
                self.config.gemini_thinking_level.clone().unwrap_or_default()
            }
            SettingsField::GeminiVadSilenceDurationMs => {
                self.config.gemini_vad_silence_duration_ms.to_string()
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

    pub fn cycle_enum(&mut self, field: SettingsField, forward: bool) {
        match field {
            SettingsField::DefaultAgentCli => {
                self.config.default_agent_cli = match self.config.default_agent_cli {
                    AgentCli::Omp => AgentCli::Agy,
                    AgentCli::Agy => AgentCli::Omp,
                };
            }
            SettingsField::VoiceProvider => {
                if forward {
                    self.config.voice_provider = self.config.voice_provider.other();
                } else {
                    self.config.voice_provider = self.config.voice_provider.other().other();
                }
                let max_idx = self.visible_fields().len().saturating_sub(1);
                if self.selected_index > max_idx {
                    self.selected_index = max_idx;
                }
            }
            SettingsField::PromptClarificationMode => {
                self.config.prompt_clarification_mode =
                    self.config.prompt_clarification_mode.other();
            }
            _ => {}
        }
    }

    pub fn toggle_enum(&mut self, field: SettingsField) {
        self.cycle_enum(field, true);
    }

    pub fn step_voice_speed(&mut self, delta: f32) {
        let next = (self.config.voice_speed + delta).clamp(MIN_VOICE_SPEED, MAX_VOICE_SPEED);
        self.config.voice_speed = (next * 100.0).round() / 100.0;
    }

    pub fn cycle_option_by(&mut self, field: SettingsField, delta: isize) {
        let Some(opts) = self.options_for(field) else {
            return;
        };
        let len = opts.len();
        if len == 0 {
            return;
        }
        let len_i = len as isize;
        let next_idx = match opts
            .iter()
            .position(|choice| self.matches_option(field, choice.value.as_ref()))
        {
            Some(idx) => (idx as isize + delta).rem_euclid(len_i) as usize,
            None if delta >= 0 => {
                let start = if len > 1 && opts[0].value.is_empty() {
                    1
                } else {
                    0
                };
                if delta <= 1 {
                    start
                } else {
                    (start as isize + delta - 1).rem_euclid(len_i) as usize
                }
            }
            None => (len_i + delta).rem_euclid(len_i) as usize,
        };
        let _ = self.apply_field_value(field, opts[next_idx].value.as_ref());
    }

    pub fn cycle_option_preset(&mut self, field: SettingsField, forward: bool) {
        self.cycle_option_by(field, if forward { 1 } else { -1 });
    }

    pub fn cycle_model_preset(&mut self, forward: bool) {
        self.cycle_option_preset(SettingsField::DefaultAgentModel, forward);
    }

    pub fn cycle_shortcut_preset(&mut self, forward: bool) {
        self.cycle_option_preset(SettingsField::TuiFocusShortcut, forward);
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
            SettingsField::ElevenlabsTurnEagerness => {
                let normalized = normalize_elevenlabs_turn_eagerness(trimmed).ok_or_else(|| {
                    format!(
                        "invalid elevenlabs_turn_eagerness: '{trimmed}' (expected one of: low, medium, high)"
                    )
                })?;
                self.config.elevenlabs_turn_eagerness = normalized.to_string();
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
                if !GEMINI_THINKING_LEVEL_OPTIONS
                    .iter()
                    .any(|choice| choice.value.as_ref() == trimmed)
                {
                    return Err(format!(
                        "invalid gemini_thinking_level: '{trimmed}' (expected one of: unset, minimal, low, medium, high)"
                    ));
                }
                self.config.gemini_thinking_level = opt;
            }
            SettingsField::GeminiVadSilenceDurationMs => {
                let parsed = trimmed
                    .parse::<u32>()
                    .map_err(|_| format!("invalid gemini_vad_silence_duration_ms: '{trimmed}'"))?;
                self.config.gemini_vad_silence_duration_ms = parsed.clamp(
                    MIN_GEMINI_VAD_SILENCE_DURATION_MS,
                    MAX_GEMINI_VAD_SILENCE_DURATION_MS,
                );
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
            || self.config.elevenlabs_turn_eagerness != self.original.elevenlabs_turn_eagerness
            || self.config.elevenlabs_api_base_url != self.original.elevenlabs_api_base_url
            || self.config.openai_realtime_model != self.original.openai_realtime_model
            || self.config.openai_realtime_voice != self.original.openai_realtime_voice
            || self.config.gemini_live_model != self.original.gemini_live_model
            || self.config.gemini_live_voice != self.original.gemini_live_voice
            || self.config.gemini_language != self.original.gemini_language
            || self.config.gemini_thinking_level != self.original.gemini_thinking_level
            || self.config.gemini_vad_silence_duration_ms
                != self.original.gemini_vad_silence_duration_ms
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
    RefreshOptions,
    Save(AppConfig, String),
}

fn section_start_indices(fields: &[SettingsField]) -> Vec<usize> {
    let mut starts = Vec::new();
    let mut prev: Option<SettingsSection> = None;
    for (idx, &field) in fields.iter().enumerate() {
        let section = field.section();
        if prev != Some(section) {
            starts.push(idx);
            prev = Some(section);
        }
    }
    starts
}

pub fn handle_settings_key_event(state: &mut SettingsState, key: KeyEvent) -> SettingsKeyOutcome {
    if let Some(picker) = state.option_picker.clone() {
        let field = picker.field;
        let opts = state.options_for(field).unwrap_or_default();
        let is_strict = field.is_strict_option();
        let max_idx = picker_max_index(field, opts.len());
        match (key.code, key.modifiers) {
            (KeyCode::Esc, _) => {
                state.option_picker = None;
                state.error = None;
                return SettingsKeyOutcome::Continue;
            }
            (KeyCode::Up, _) | (KeyCode::Char('k'), KeyModifiers::NONE) => {
                if let Some(p) = state.option_picker.as_mut()
                    && p.selected > 0
                {
                    p.selected -= 1;
                }
                return SettingsKeyOutcome::Continue;
            }
            (KeyCode::Down, _) | (KeyCode::Char('j'), KeyModifiers::NONE) => {
                if let Some(p) = state.option_picker.as_mut()
                    && p.selected < max_idx
                {
                    p.selected += 1;
                }
                return SettingsKeyOutcome::Continue;
            }
            (KeyCode::PageUp, _) => {
                if let Some(p) = state.option_picker.as_mut() {
                    p.selected = p.selected.saturating_sub(OPTION_JUMP_STEP as usize);
                }
                return SettingsKeyOutcome::Continue;
            }
            (KeyCode::PageDown, _) => {
                if let Some(p) = state.option_picker.as_mut() {
                    p.selected = p
                        .selected
                        .saturating_add(OPTION_JUMP_STEP as usize)
                        .min(max_idx);
                }
                return SettingsKeyOutcome::Continue;
            }
            (KeyCode::Char('e'), KeyModifiers::NONE) | (KeyCode::Char('i'), KeyModifiers::NONE) => {
                if !is_strict {
                    state.option_picker = None;
                    state.error = None;
                    state.editing = Some(state.field_raw_value(field));
                }
                return SettingsKeyOutcome::Continue;
            }
            (KeyCode::Enter, KeyModifiers::NONE) | (KeyCode::Char(' '), KeyModifiers::NONE) => {
                let selected = picker.selected;
                state.option_picker = None;
                state.error = None;
                if let Some(choice) = opts.get(selected) {
                    if let Err(err) = state.apply_field_value(field, choice.value.as_ref()) {
                        state.error = Some(err);
                    }
                } else if !is_strict {
                    state.editing = Some(state.field_raw_value(field));
                }
                return SettingsKeyOutcome::Continue;
            }
            (KeyCode::Char('s'), KeyModifiers::CONTROL) => {
                let selected = picker.selected;
                state.option_picker = None;
                state.error = None;
                if let Some(choice) = opts.get(selected)
                    && let Err(err) = state.apply_field_value(field, choice.value.as_ref())
                {
                    state.error = Some(err);
                    return SettingsKeyOutcome::Continue;
                }
                let notice = state.save_notice();
                return SettingsKeyOutcome::Save(state.config.clone(), notice);
            }
            _ => return SettingsKeyOutcome::Continue,
        }
    }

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
        (KeyCode::Tab, _) => {
            state.error = None;
            state.jump_next_section();
            SettingsKeyOutcome::Continue
        }
        (KeyCode::BackTab, _) => {
            state.error = None;
            state.jump_prev_section();
            SettingsKeyOutcome::Continue
        }
        (KeyCode::Left, KeyModifiers::SHIFT)
        | (KeyCode::Right, KeyModifiers::SHIFT)
        | (KeyCode::Char('H'), _)
        | (KeyCode::Char('L'), _) => {
            let field = state.selected_field();
            let forward = matches!(key.code, KeyCode::Right | KeyCode::Char('L'));
            state.error = None;
            if field.is_enum() {
                state.cycle_enum(field, forward);
            } else if field == SettingsField::VoiceSpeed {
                let delta = if forward {
                    VOICE_SPEED_LARGE_STEP
                } else {
                    -VOICE_SPEED_LARGE_STEP
                };
                state.step_voice_speed(delta);
            } else if field.has_options() {
                let delta = if forward {
                    OPTION_JUMP_STEP
                } else {
                    -OPTION_JUMP_STEP
                };
                state.cycle_option_by(field, delta);
            }
            SettingsKeyOutcome::Continue
        }
        (KeyCode::Left, _)
        | (KeyCode::Right, _)
        | (KeyCode::Char('h'), KeyModifiers::NONE)
        | (KeyCode::Char('l'), KeyModifiers::NONE) => {
            let field = state.selected_field();
            let forward = matches!(key.code, KeyCode::Right | KeyCode::Char('l'));
            state.error = None;
            if field.is_enum() {
                state.cycle_enum(field, forward);
            } else if field == SettingsField::VoiceSpeed {
                let delta = if forward {
                    VOICE_SPEED_STEP
                } else {
                    -VOICE_SPEED_STEP
                };
                state.step_voice_speed(delta);
            } else if field.has_options() {
                state.cycle_option_preset(field, forward);
            }
            SettingsKeyOutcome::Continue
        }
        (KeyCode::Char('r'), KeyModifiers::NONE) => {
            state.error = None;
            SettingsKeyOutcome::RefreshOptions
        }
        (KeyCode::Char('-'), KeyModifiers::NONE) => {
            if state.selected_field() == SettingsField::VoiceSpeed {
                state.error = None;
                state.step_voice_speed(-VOICE_SPEED_STEP);
            }
            SettingsKeyOutcome::Continue
        }
        (KeyCode::Char('+'), _) | (KeyCode::Char('='), KeyModifiers::NONE) => {
            if state.selected_field() == SettingsField::VoiceSpeed {
                state.error = None;
                state.step_voice_speed(VOICE_SPEED_STEP);
            }
            SettingsKeyOutcome::Continue
        }
        (KeyCode::Char(' '), KeyModifiers::NONE) => {
            let field = state.selected_field();
            state.error = None;
            if field.is_enum() {
                state.cycle_enum(field, true);
            } else if field.is_list() {
                state.open_vocab_editor();
            } else if field.has_options() {
                state.open_option_picker(field);
            } else {
                state.editing = Some(state.field_raw_value(field));
            }
            SettingsKeyOutcome::Continue
        }
        (KeyCode::Char('e'), KeyModifiers::NONE) | (KeyCode::Char('i'), KeyModifiers::NONE) => {
            let field = state.selected_field();
            state.error = None;
            if field.is_enum() {
                state.cycle_enum(field, true);
            } else if field.is_strict_option() {
                state.cycle_option_preset(field, true);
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
    let visible = state.visible_fields();
    let clamped_selected = state.selected_index.min(visible.len().saturating_sub(1));

    for (idx, &field) in visible.iter().enumerate() {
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

        let is_selected = idx == clamped_selected;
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

        let is_option_field = field.is_enum() || field.has_options();
        let mut spans = vec![Span::styled(
            format!("{prefix}{:<26} ", field.key()),
            key_style,
        )];
        if !is_editing && is_option_field && is_selected {
            spans.push(Span::styled("◀ ", Style::default().fg(Color::Cyan)));
            spans.push(Span::styled(raw_display, value_style));
            spans.push(Span::styled(" ▶", Style::default().fg(Color::Cyan)));
            if let Some(pos_label) = state.option_position_label(field) {
                spans.push(Span::styled(
                    format!(" {pos_label}"),
                    Style::default().fg(Color::DarkGray),
                ));
            }
        } else if !is_editing && is_option_field {
            spans.push(Span::styled(raw_display, value_style));
            spans.push(Span::styled(" ▾", Style::default().fg(Color::DarkGray)));
        } else {
            spans.push(Span::styled(raw_display, value_style));
        }
        if is_editing {
            spans.push(Span::styled("▌", Style::default().fg(Color::Cyan)));
        } else if is_selected && field.is_enum() {
            spans.push(Span::styled(
                "  (←/→/Space: cycle)",
                Style::default().fg(Color::DarkGray),
            ));
        } else if is_selected && field.is_strict_option() {
            spans.push(Span::styled(
                "  (←/→: cycle, Space: list)",
                Style::default().fg(Color::DarkGray),
            ));
        } else if is_selected && field == SettingsField::VoiceSpeed {
            spans.push(Span::styled(
                "  (←/→: ±0.05, Space: list, e: type)",
                Style::default().fg(Color::DarkGray),
            ));
        } else if is_selected && field.has_options() {
            spans.push(Span::styled(
                "  (←/→: cycle, Space: list, e: type)",
                Style::default().fg(Color::DarkGray),
            ));
        } else if is_selected && field.is_list() {
            spans.push(Span::styled(
                "  (Space/e: manage)",
                Style::default().fg(Color::DarkGray),
            ));
        } else if is_selected {
            spans.push(Span::styled(
                "  (Space/e: edit)",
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

    let title = if state.discovering {
        " Settings ↻ "
    } else {
        " Settings "
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::Cyan))
        .padding(Padding::horizontal(1))
        .title(Span::styled(
            title,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));

    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(lines).scroll((scroll_y, 0)).block(block), area);

    if let Some(editor) = &state.vocab_editor {
        render_vocab_editor(frame, area, editor);
    }
    if let Some(picker) = &state.option_picker {
        render_option_picker(frame, area, state, picker);
    }
}

fn render_option_picker(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &SettingsState,
    picker: &OptionPickerState,
) {
    let opts = state.options_for(picker.field).unwrap_or_default();
    let is_strict = picker.field.is_strict_option();
    let total_items = if opts.is_empty() && is_strict {
        0
    } else {
        picker_max_index(picker.field, opts.len()) + 1
    };
    let modal_w = area.width.saturating_sub(8).clamp(36, 72);
    let desired_h = (total_items as u16).saturating_add(4);
    let modal_h = area.height.saturating_sub(2).clamp(6, desired_h.max(6));
    let x = area.x + area.width.saturating_sub(modal_w) / 2;
    let y = area.y + area.height.saturating_sub(modal_h) / 2;
    let modal = Rect::new(x, y, modal_w, modal_h);

    let mut lines: Vec<Line<'_>> = Vec::with_capacity(total_items);
    for (idx, choice) in opts.iter().enumerate() {
        let is_selected = idx == picker.selected;
        let is_active = state.matches_option(picker.field, choice.value.as_ref());
        let prefix = if is_selected { "▸ " } else { "  " };
        let marker = if is_active { "● " } else { "  " };
        let marker_style = if is_active {
            Style::default().fg(Color::Green)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        let label_style = if is_selected {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else if is_active {
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        };
        lines.push(Line::from(vec![
            Span::styled(prefix, label_style),
            Span::styled(marker, marker_style),
            Span::styled(choice.label.as_ref().to_string(), label_style),
        ]));
    }

    if !is_strict {
        let custom_selected = picker.selected == opts.len();
        let custom_prefix = if custom_selected { "▸ " } else { "  " };
        let custom_style = if custom_selected {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC)
        };
        lines.push(Line::from(Span::styled(
            format!("{custom_prefix}  ✎ Custom value..."),
            custom_style,
        )));
    }

    let inner_height = modal.height.saturating_sub(2) as usize;
    let total_lines = lines.len();
    let max_scroll = total_lines.saturating_sub(inner_height);
    let scroll_y = picker
        .selected
        .saturating_add(1)
        .saturating_sub(inner_height)
        .min(max_scroll) as u16;

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::Yellow))
        .padding(Padding::horizontal(1))
        .title(Span::styled(
            format!(" Select {} ", picker.field.key()),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));

    frame.render_widget(Clear, modal);
    frame.render_widget(Paragraph::new(lines).scroll((scroll_y, 0)).block(block), modal);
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
