use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{AgentCli, PromptClarificationMode, VoiceProvider};

pub const DEFAULT_VOICE_SPEED: f32 = 1.15;
pub const MIN_VOICE_SPEED: f32 = 0.25;
pub const MAX_VOICE_SPEED: f32 = 1.5;
pub const DEFAULT_VOICE_IDLE_SLEEP_MS: u64 = 15_000;
pub const DEFAULT_ELEVENLABS_REALTIME_MODEL: &str = "eleven_realtime_v1_max";
pub const DEFAULT_ELEVENLABS_REALTIME_VOICE: &str = "brian";
pub const DEFAULT_ELEVENLABS_TURN_EAGERNESS: &str = "low";
pub const DEFAULT_ELEVENLABS_API_BASE_URL: &str = "https://api.elevenlabs.io";
pub const DEFAULT_OPENAI_REALTIME_MODEL: &str = "gpt-realtime";
pub const DEFAULT_OPENAI_REALTIME_VOICE: &str = "marin";
pub const DEFAULT_GEMINI_LIVE_MODEL: &str = "gemini-live-1";
pub const DEFAULT_GEMINI_LIVE_VOICE: &str = "Kore";
pub const DEFAULT_GEMINI_THINKING_LEVEL: &str = "low";
pub const DEFAULT_GEMINI_VAD_SILENCE_DURATION_MS: u32 = 1_000;
pub const MIN_GEMINI_VAD_SILENCE_DURATION_MS: u32 = 100;
pub const MAX_GEMINI_VAD_SILENCE_DURATION_MS: u32 = 10_000;
pub const DEFAULT_GEMINI_COMPRESSION_TRIGGER_TOKENS: u64 = 24_000;
pub const DEFAULT_GEMINI_COMPRESSION_TARGET_TOKENS: u64 = 12_000;
pub const DEFAULT_GEMINI_API_BASE_URL: &str = "https://generativelanguage.googleapis.com";
pub const DEFAULT_SUMMARIZER_API_URL: &str =
    "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions";
pub const DEFAULT_SUMMARIZER_MODEL: &str = "gemini-3.5-flash-lite";
pub const OPENAI_FALLBACK_SUMMARIZER_API_URL: &str = "https://api.openai.com/v1/chat/completions";
pub const OPENAI_FALLBACK_SUMMARIZER_MODEL: &str = "gpt-4.1-mini";
pub const DEFAULT_AGENT_CLI: AgentCli = AgentCli::Omp;
pub const DEFAULT_PROMPT_CLARIFICATION_MODE: PromptClarificationMode = PromptClarificationMode::Live;
pub const DEFAULT_TUI_FOCUS_SHORTCUT: &str = "super+section";

/// Parsed, validated, and canonically formatted keyboard shortcut chord.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcutSpec {
    pub modifiers: Vec<String>,
    pub key: String,
}

impl ShortcutSpec {
    /// Canonical lowercase `+`-joined format (e.g. `"super+section"`, `"ctrl+shift+h"`, `"home"`).
    pub fn canonical(&self) -> String {
        if self.modifiers.is_empty() {
            self.key.clone()
        } else {
            format!("{}+{}", self.modifiers.join("+"), self.key)
        }
    }

    /// Kitty `map` key chord (identical to canonical form).
    pub fn kitty_chord(&self) -> String {
        self.canonical()
    }

    /// Hyprland `(mods, key)` pair suitable for `bind("<mods>", "<key>", ...)`.
    pub fn hyprland_mods_and_key(&self) -> (String, String) {
        let mods = self
            .modifiers
            .iter()
            .map(|m| m.to_ascii_uppercase())
            .collect::<Vec<_>>()
            .join(" ");
        let key = if self.key.len() == 1 && self.key.as_bytes()[0].is_ascii_alphabetic() {
            self.key.to_ascii_uppercase()
        } else {
            match self.key.as_str() {
                "home" => "Home".to_string(),
                "tab" => "Tab".to_string(),
                "escape" => "Escape".to_string(),
                "space" => "Space".to_string(),
                other => other.to_string(),
            }
        };
        (mods, key)
    }

    /// Sway/i3 `bindsym` key chord (e.g. `"$mod+section"`, `"$mod+Shift+h"`).
    pub fn sway_chord(&self) -> String {
        let mut parts: Vec<String> = self
            .modifiers
            .iter()
            .map(|m| match m.as_str() {
                "super" => "$mod".to_string(),
                "ctrl" => "Ctrl".to_string(),
                "alt" => "Mod1".to_string(),
                "shift" => "Shift".to_string(),
                other => other.to_string(),
            })
            .collect();
        parts.push(self.key.clone());
        parts.join("+")
    }
}

fn is_forbidden_shortcut_char(c: char) -> bool {
    c.is_control() || matches!(c, '"' | '\'' | '`' | ';' | '\\')
}

/// Parses and validates a keyboard shortcut string such as `"super+section"`,
/// `"super+§"`, `"SUPER + Shift + H"`, or `"home"`.
pub fn parse_shortcut(raw: &str) -> Result<ShortcutSpec, String> {
    if raw.chars().any(is_forbidden_shortcut_char) {
        return Err(format!("shortcut contains invalid characters: '{raw}'"));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("shortcut cannot be empty".to_string());
    }

    let tokens: Vec<&str> = trimmed.split('+').map(str::trim).collect();
    if tokens.is_empty() || tokens.iter().any(|t| t.is_empty()) {
        return Err(format!("invalid shortcut syntax: '{trimmed}'"));
    }
    if tokens.iter().any(|t| t.chars().any(char::is_whitespace)) {
        return Err(format!("shortcut token cannot contain whitespace: '{trimmed}'"));
    }

    let key_token = tokens[tokens.len() - 1];
    let mut has_super = false;
    let mut has_ctrl = false;
    let mut has_alt = false;
    let mut has_shift = false;

    for mod_tok in &tokens[..tokens.len() - 1] {
        match mod_tok.to_ascii_lowercase().as_str() {
            "super" | "meta" | "mod" => has_super = true,
            "ctrl" | "control" => has_ctrl = true,
            "alt" => has_alt = true,
            "shift" => has_shift = true,
            other => {
                return Err(format!("unknown shortcut modifier '{other}' in '{trimmed}'"));
            }
        }
    }

    let key_lower = key_token.to_lowercase();
    let key = match key_lower.as_str() {
        "§" | "section" => "section".to_string(),
        "super" | "meta" | "mod" | "ctrl" | "control" | "alt" | "shift" => {
            return Err(format!("shortcut must include a non-modifier key: '{trimmed}'"));
        }
        other => other.to_string(),
    };

    let mut modifiers = Vec::new();
    if has_super {
        modifiers.push("super".to_string());
    }
    if has_ctrl {
        modifiers.push("ctrl".to_string());
    }
    if has_alt {
        modifiers.push("alt".to_string());
    }
    if has_shift {
        modifiers.push("shift".to_string());
    }

    Ok(ShortcutSpec { modifiers, key })
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("invalid VOICE_PROVIDER value '{0}' (expected 'elevenlabs', 'openai', or 'gemini')")]
    InvalidVoiceProvider(String),
    #[error("invalid DEFAULT_AGENT_CLI value '{0}' (expected 'omp' or 'agy')")]
    InvalidAgentCli(String),
    #[error("invalid PROMPT_CLARIFICATION_MODE value '{0}' (expected 'live' or 'supervisor')")]
    InvalidPromptClarificationMode(String),
    #[error(
        "invalid ELEVENLABS_TURN_EAGERNESS value '{0}' (expected 'low', 'medium', or 'high')"
    )]
    InvalidElevenlabsTurnEagerness(String),
    #[error("invalid TUI_FOCUS_SHORTCUT value: {0}")]
    InvalidShortcut(String),
    #[error("invalid numeric value for {key}: '{value}'")]
    InvalidNumber { key: &'static str, value: String },
    #[error("failed to read dotenv file {path}: {source}")]
    DotenvRead {
        path: PathBuf,
        source: dotenvy::Error,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppConfig {
    pub db_path: PathBuf,
    pub socket_path: PathBuf,
    pub chrome_bin: Option<PathBuf>,
    pub chrome_socket_path: PathBuf,
    pub voice_provider: VoiceProvider,
    pub voice_speed: f32,
    pub voice_idle_sleep_ms: u64,
    pub elevenlabs_api_key: Option<String>,
    pub elevenlabs_realtime_model: String,
    pub elevenlabs_realtime_voice: String,
    pub elevenlabs_language: Option<String>,
    pub elevenlabs_turn_eagerness: String,
    pub elevenlabs_api_base_url: String,
    pub openai_api_key: Option<String>,
    pub openai_realtime_model: String,
    pub openai_realtime_voice: String,
    pub gemini_api_key: Option<String>,
    pub gemini_live_model: String,
    pub gemini_live_voice: String,
    pub gemini_language: Option<String>,
    pub gemini_thinking_level: Option<String>,
    pub gemini_vad_silence_duration_ms: u32,
    pub gemini_custom_vocabulary: Vec<String>,
    pub gemini_compression_trigger_tokens: u64,
    pub gemini_compression_target_tokens: u64,
    pub gemini_api_base_url: String,
    pub summarizer_api_url: String,
    pub summarizer_api_key: Option<String>,
    pub summarizer_model: String,
    pub prompt_clarification_mode: PromptClarificationMode,
    pub project_roots: Vec<PathBuf>,
    pub default_agent_cli: AgentCli,
    pub default_agent_model: Option<String>,
    pub tui_focus_shortcut: String,
}

/// Return `$XDG_CONFIG_HOME/hypersession/.env` (fallback `~/.config/hypersession/.env`).
pub fn global_config_dotenv_path() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join("hypersession").join(".env"));
    }
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|h| PathBuf::from(h).join(".config").join("hypersession").join(".env"))
}

impl AppConfig {
    /// Load `.env` from the current directory (if present), then fallback to
    /// `$XDG_CONFIG_HOME/hypersession/.env` (or `~/.config/hypersession/.env`),
    /// without overriding existing process environment variables.
    pub fn load() -> Result<Self, ConfigError> {
        let _ = dotenvy::dotenv();
        if let Some(global) = global_config_dotenv_path() {
            let _ = dotenvy::from_path(global);
        }
        let env: HashMap<String, String> = std::env::vars().collect();
        Self::from_map(&env)
    }

    /// Load configuration from a specific `.env` file, letting `overrides` win.
    pub fn load_from_dotenv_with_overrides(
        dotenv_path: &Path,
        overrides: &HashMap<String, String>,
    ) -> Result<Self, ConfigError> {
        let mut merged = HashMap::new();
        if dotenv_path.exists() {
            let iter = dotenvy::from_path_iter(dotenv_path).map_err(|source| {
                ConfigError::DotenvRead {
                    path: dotenv_path.to_path_buf(),
                    source,
                }
            })?;
            for entry in iter {
                let (k, v) = entry.map_err(|source| ConfigError::DotenvRead {
                    path: dotenv_path.to_path_buf(),
                    source,
                })?;
                merged.insert(k, v);
            }
        }
        for (k, v) in overrides {
            merged.insert(k.clone(), v.clone());
        }
        Self::from_map(&merged)
    }

    pub fn from_map(env: &HashMap<String, String>) -> Result<Self, ConfigError> {
        let get = |key: &str| -> Option<String> {
            env.get(key)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };

        let db_path = get("DB_PATH")
            .map(|p| expand_tilde(&p))
            .unwrap_or_else(|| {
                default_db_path(
                    env.get("XDG_STATE_HOME").map(String::as_str),
                    env.get("HOME").map(String::as_str),
                )
            });

        let socket_path = get("HYPERSESSION_SOCKET")
            .map(|p| expand_tilde(&p))
            .unwrap_or_else(|| default_socket_path(env.get("XDG_RUNTIME_DIR").map(String::as_str)));

        let (chrome_bin, chrome_socket_path) = resolve_chrome_env(env);

        let elevenlabs_api_key = get("ELEVENLABS_API_KEY");
        let openai_api_key = get("OPENAI_API_KEY");
        let gemini_api_key = get("GEMINI_API_KEY").or_else(|| get("GOOGLE_API_KEY"));

        let voice_provider = match get("VOICE_PROVIDER") {
            Some(raw) => VoiceProvider::parse(&raw)
                .ok_or(ConfigError::InvalidVoiceProvider(raw))?,
            None => {
                if elevenlabs_api_key.is_some() {
                    VoiceProvider::Elevenlabs
                } else if openai_api_key.is_some() {
                    VoiceProvider::Openai
                } else if gemini_api_key.is_some() {
                    VoiceProvider::Gemini
                } else {
                    VoiceProvider::Elevenlabs
                }
            }
        };

        let voice_speed = match get("VOICE_SPEED") {
            Some(raw) => raw
                .parse::<f32>()
                .map_err(|_| ConfigError::InvalidNumber {
                    key: "VOICE_SPEED",
                    value: raw,
                })?
                .clamp(MIN_VOICE_SPEED, MAX_VOICE_SPEED),
            None => DEFAULT_VOICE_SPEED,
        };

        let voice_idle_sleep_ms = match get("VOICE_IDLE_SLEEP_MS") {
            Some(raw) => raw
                .parse::<u64>()
                .map_err(|_| ConfigError::InvalidNumber {
                    key: "VOICE_IDLE_SLEEP_MS",
                    value: raw,
                })?,
            None => DEFAULT_VOICE_IDLE_SLEEP_MS,
        };

        let (summarizer_api_url, summarizer_api_key, summarizer_model) =
            resolve_summarizer_config_fields(
                get("SUMMARIZER_API_URL").as_deref(),
                get("SUMMARIZER_MODEL").as_deref(),
                get("OPENAI_SUMMARIZER_MODEL").as_deref(),
                get("SUMMARIZER_API_KEY").as_deref(),
                gemini_api_key.as_deref(),
                openai_api_key.as_deref(),
            );

        let prompt_clarification_mode = match get("PROMPT_CLARIFICATION_MODE") {
            Some(raw) => PromptClarificationMode::parse(&raw)
                .ok_or(ConfigError::InvalidPromptClarificationMode(raw))?,
            None => DEFAULT_PROMPT_CLARIFICATION_MODE,
        };

        let project_roots = match get("PROJECT_ROOTS") {
            Some(raw) => parse_project_roots(&raw),
            None => vec![expand_tilde("~/Codes")],
        };

        let default_agent_cli = match get("DEFAULT_AGENT_CLI") {
            Some(raw) => {
                let normalized = raw.to_ascii_lowercase();
                AgentCli::parse(&normalized).ok_or(ConfigError::InvalidAgentCli(raw))?
            }
            None => DEFAULT_AGENT_CLI,
        };
        let default_agent_model = get("DEFAULT_AGENT_MODEL");
        let tui_focus_shortcut = match get("TUI_FOCUS_SHORTCUT") {
            Some(raw) => parse_shortcut(&raw)
                .map_err(ConfigError::InvalidShortcut)?
                .canonical(),
            None => DEFAULT_TUI_FOCUS_SHORTCUT.to_string(),
        };
        let elevenlabs_turn_eagerness = match get("ELEVENLABS_TURN_EAGERNESS") {
            Some(raw) => normalize_elevenlabs_turn_eagerness(&raw)
                .ok_or(ConfigError::InvalidElevenlabsTurnEagerness(raw))?
                .to_string(),
            None => DEFAULT_ELEVENLABS_TURN_EAGERNESS.to_string(),
        };
        let gemini_custom_vocabulary = get("GEMINI_CUSTOM_VOCABULARY")
            .map(|raw| parse_custom_vocabulary(&raw))
            .unwrap_or_default();
        let gemini_thinking_level = match env.get("GEMINI_THINKING_LEVEL") {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                }
            }
            None => Some(DEFAULT_GEMINI_THINKING_LEVEL.to_string()),
        };
        let gemini_vad_silence_duration_ms = match get("GEMINI_VAD_SILENCE_DURATION_MS") {
            Some(raw) => raw
                .parse::<u32>()
                .map_err(|_| ConfigError::InvalidNumber {
                    key: "GEMINI_VAD_SILENCE_DURATION_MS",
                    value: raw,
                })?
                .clamp(
                    MIN_GEMINI_VAD_SILENCE_DURATION_MS,
                    MAX_GEMINI_VAD_SILENCE_DURATION_MS,
                ),
            None => DEFAULT_GEMINI_VAD_SILENCE_DURATION_MS,
        };
        let gemini_compression_trigger_tokens = match get("GEMINI_COMPRESSION_TRIGGER_TOKENS") {
            Some(raw) => parse_u64("GEMINI_COMPRESSION_TRIGGER_TOKENS", raw)?,
            None => DEFAULT_GEMINI_COMPRESSION_TRIGGER_TOKENS,
        };
        let gemini_compression_target_tokens = match get("GEMINI_COMPRESSION_TARGET_TOKENS") {
            Some(raw) => parse_u64("GEMINI_COMPRESSION_TARGET_TOKENS", raw)?,
            None => DEFAULT_GEMINI_COMPRESSION_TARGET_TOKENS,
        };

        Ok(Self {
            db_path,
            socket_path,
            chrome_bin,
            chrome_socket_path,
            voice_provider,
            voice_speed,
            voice_idle_sleep_ms,
            elevenlabs_api_key,
            elevenlabs_realtime_model: get("ELEVENLABS_REALTIME_MODEL")
                .unwrap_or_else(|| DEFAULT_ELEVENLABS_REALTIME_MODEL.to_string()),
            elevenlabs_realtime_voice: get("ELEVENLABS_REALTIME_VOICE")
                .unwrap_or_else(|| DEFAULT_ELEVENLABS_REALTIME_VOICE.to_string()),
            elevenlabs_language: get("ELEVENLABS_LANGUAGE"),
            elevenlabs_turn_eagerness,
            elevenlabs_api_base_url: get("ELEVENLABS_API_BASE_URL")
                .unwrap_or_else(|| DEFAULT_ELEVENLABS_API_BASE_URL.to_string()),
            openai_api_key,
            openai_realtime_model: get("OPENAI_REALTIME_MODEL")
                .unwrap_or_else(|| DEFAULT_OPENAI_REALTIME_MODEL.to_string()),
            openai_realtime_voice: get("OPENAI_REALTIME_VOICE")
                .unwrap_or_else(|| DEFAULT_OPENAI_REALTIME_VOICE.to_string()),
            gemini_api_key,
            gemini_live_model: get("GEMINI_LIVE_MODEL")
                .unwrap_or_else(|| DEFAULT_GEMINI_LIVE_MODEL.to_string()),
            gemini_live_voice: get("GEMINI_LIVE_VOICE")
                .unwrap_or_else(|| DEFAULT_GEMINI_LIVE_VOICE.to_string()),
            gemini_language: get("GEMINI_LANGUAGE"),
            gemini_thinking_level,
            gemini_vad_silence_duration_ms,
            gemini_custom_vocabulary,
            gemini_compression_trigger_tokens,
            gemini_compression_target_tokens,
            gemini_api_base_url: get("GEMINI_API_BASE_URL")
                .unwrap_or_else(|| DEFAULT_GEMINI_API_BASE_URL.to_string()),
            summarizer_api_url,
            summarizer_api_key,
            summarizer_model,
            prompt_clarification_mode,
            project_roots,
            default_agent_cli,
            default_agent_model,
            tui_focus_shortcut,
        })
    }

    pub fn defaults(db_path: PathBuf, socket_path: PathBuf) -> Self {
        let chrome_socket_path = match socket_path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => {
                parent.join("hypersession-chrome.sock")
            }
            _ => default_chrome_socket_path(None),
        };
        Self {
            db_path,
            socket_path,
            chrome_bin: None,
            chrome_socket_path,
            voice_provider: VoiceProvider::Elevenlabs,
            voice_speed: DEFAULT_VOICE_SPEED,
            voice_idle_sleep_ms: DEFAULT_VOICE_IDLE_SLEEP_MS,
            elevenlabs_api_key: None,
            elevenlabs_realtime_model: DEFAULT_ELEVENLABS_REALTIME_MODEL.to_string(),
            elevenlabs_realtime_voice: DEFAULT_ELEVENLABS_REALTIME_VOICE.to_string(),
            elevenlabs_language: None,
            elevenlabs_turn_eagerness: DEFAULT_ELEVENLABS_TURN_EAGERNESS.to_string(),
            elevenlabs_api_base_url: DEFAULT_ELEVENLABS_API_BASE_URL.to_string(),
            openai_api_key: None,
            openai_realtime_model: DEFAULT_OPENAI_REALTIME_MODEL.to_string(),
            openai_realtime_voice: DEFAULT_OPENAI_REALTIME_VOICE.to_string(),
            gemini_api_key: None,
            gemini_live_model: DEFAULT_GEMINI_LIVE_MODEL.to_string(),
            gemini_live_voice: DEFAULT_GEMINI_LIVE_VOICE.to_string(),
            gemini_language: None,
            gemini_thinking_level: Some(DEFAULT_GEMINI_THINKING_LEVEL.to_string()),
            gemini_vad_silence_duration_ms: DEFAULT_GEMINI_VAD_SILENCE_DURATION_MS,
            gemini_custom_vocabulary: Vec::new(),
            gemini_compression_trigger_tokens: DEFAULT_GEMINI_COMPRESSION_TRIGGER_TOKENS,
            gemini_compression_target_tokens: DEFAULT_GEMINI_COMPRESSION_TARGET_TOKENS,
            gemini_api_base_url: DEFAULT_GEMINI_API_BASE_URL.to_string(),
            summarizer_api_url: DEFAULT_SUMMARIZER_API_URL.to_string(),
            summarizer_api_key: None,
            summarizer_model: DEFAULT_SUMMARIZER_MODEL.to_string(),
            prompt_clarification_mode: DEFAULT_PROMPT_CLARIFICATION_MODE,
            project_roots: vec![expand_tilde("~/Codes")],
            default_agent_cli: DEFAULT_AGENT_CLI,
            default_agent_model: None,
            tui_focus_shortcut: DEFAULT_TUI_FOCUS_SHORTCUT.to_string(),
        }
    }

    /// Serializes all persisted configuration fields (excluding runtime bootstrap paths
    /// `db_path` and `socket_path`) as SQLite `settings` key/value pairs.
    pub fn settings_entries(&self) -> Vec<(&'static str, Option<String>)> {
        let project_roots_joined = self
            .project_roots
            .iter()
            .map(|p| p.to_string_lossy())
            .collect::<Vec<_>>()
            .join(",");
        let gemini_custom_vocab_joined = self.gemini_custom_vocabulary.join(",");
        let clean = |v: &Option<String>| {
            v.as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        vec![
            (
                "voice_provider",
                Some(self.voice_provider.as_str().to_string()),
            ),
            ("voice_speed", Some(self.voice_speed.to_string())),
            (
                "voice_idle_sleep_ms",
                Some(self.voice_idle_sleep_ms.to_string()),
            ),
            ("elevenlabs_api_key", clean(&self.elevenlabs_api_key)),
            (
                "elevenlabs_realtime_model",
                Some(self.elevenlabs_realtime_model.clone()),
            ),
            (
                "elevenlabs_realtime_voice",
                Some(self.elevenlabs_realtime_voice.clone()),
            ),
            ("elevenlabs_language", clean(&self.elevenlabs_language)),
            (
                "elevenlabs_turn_eagerness",
                Some(self.elevenlabs_turn_eagerness.clone()),
            ),
            (
                "elevenlabs_api_base_url",
                Some(self.elevenlabs_api_base_url.clone()),
            ),
            ("openai_api_key", clean(&self.openai_api_key)),
            (
                "openai_realtime_model",
                Some(self.openai_realtime_model.clone()),
            ),
            (
                "openai_realtime_voice",
                Some(self.openai_realtime_voice.clone()),
            ),
            ("gemini_api_key", clean(&self.gemini_api_key)),
            ("gemini_live_model", Some(self.gemini_live_model.clone())),
            ("gemini_live_voice", Some(self.gemini_live_voice.clone())),
            ("gemini_language", clean(&self.gemini_language)),
            ("gemini_thinking_level", clean(&self.gemini_thinking_level)),
            (
                "gemini_vad_silence_duration_ms",
                Some(self.gemini_vad_silence_duration_ms.to_string()),
            ),
            (
                "gemini_custom_vocabulary",
                Some(gemini_custom_vocab_joined),
            ),
            (
                "gemini_compression_trigger_tokens",
                Some(self.gemini_compression_trigger_tokens.to_string()),
            ),
            (
                "gemini_compression_target_tokens",
                Some(self.gemini_compression_target_tokens.to_string()),
            ),
            (
                "gemini_api_base_url",
                Some(self.gemini_api_base_url.clone()),
            ),
            ("summarizer_api_url", Some(self.summarizer_api_url.clone())),
            ("summarizer_api_key", clean(&self.summarizer_api_key)),
            ("summarizer_model", Some(self.summarizer_model.clone())),
            (
                "prompt_clarification_mode",
                Some(self.prompt_clarification_mode.as_str().to_string()),
            ),
            ("project_roots", Some(project_roots_joined)),
            (
                "default_agent_cli",
                Some(self.default_agent_cli.as_str().to_string()),
            ),
            ("default_agent_model", clean(&self.default_agent_model)),
            ("tui_focus_shortcut", Some(self.tui_focus_shortcut.clone())),
        ]
    }

    /// Reconstructs `AppConfig` strictly from persisted SQLite `settings` entries,
    /// falling back to struct defaults only for individual keys absent from the table.
    pub fn from_settings_entries(
        db_path: PathBuf,
        socket_path: PathBuf,
        entries: &HashMap<String, Option<String>>,
    ) -> Result<Self, ConfigError> {
        let mut cfg = Self::defaults(db_path, socket_path);
        let opt = |key: &str| -> Option<String> {
            entries
                .get(key)
                .and_then(|v| v.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };

        if let Some(raw) = opt("voice_provider") {
            cfg.voice_provider =
                VoiceProvider::parse(&raw).ok_or(ConfigError::InvalidVoiceProvider(raw))?;
        }
        if let Some(raw) = opt("voice_speed") {
            cfg.voice_speed = raw
                .parse::<f32>()
                .map_err(|_| ConfigError::InvalidNumber {
                    key: "VOICE_SPEED",
                    value: raw,
                })?
                .clamp(MIN_VOICE_SPEED, MAX_VOICE_SPEED);
        }
        if let Some(raw) = opt("voice_idle_sleep_ms") {
            cfg.voice_idle_sleep_ms = raw.parse::<u64>().map_err(|_| ConfigError::InvalidNumber {
                key: "VOICE_IDLE_SLEEP_MS",
                value: raw,
            })?;
        }
        if entries.contains_key("elevenlabs_api_key") {
            cfg.elevenlabs_api_key = opt("elevenlabs_api_key");
        }
        if let Some(v) = opt("elevenlabs_realtime_model") {
            cfg.elevenlabs_realtime_model = v;
        }
        if let Some(v) = opt("elevenlabs_realtime_voice") {
            cfg.elevenlabs_realtime_voice = v;
        }
        if entries.contains_key("elevenlabs_language") {
            cfg.elevenlabs_language = opt("elevenlabs_language");
        }
        if let Some(raw) = opt("elevenlabs_turn_eagerness") {
            cfg.elevenlabs_turn_eagerness = normalize_elevenlabs_turn_eagerness(&raw)
                .ok_or(ConfigError::InvalidElevenlabsTurnEagerness(raw))?
                .to_string();
        }
        if let Some(v) = opt("elevenlabs_api_base_url") {
            cfg.elevenlabs_api_base_url = v;
        }
        if entries.contains_key("openai_api_key") {
            cfg.openai_api_key = opt("openai_api_key");
        }
        if let Some(v) = opt("openai_realtime_model") {
            cfg.openai_realtime_model = v;
        }
        if let Some(v) = opt("openai_realtime_voice") {
            cfg.openai_realtime_voice = v;
        }
        if entries.contains_key("gemini_api_key") {
            cfg.gemini_api_key = opt("gemini_api_key");
        }
        if let Some(v) = opt("gemini_live_model") {
            cfg.gemini_live_model = v;
        }
        if let Some(v) = opt("gemini_live_voice") {
            cfg.gemini_live_voice = v;
        }
        if entries.contains_key("gemini_language") {
            cfg.gemini_language = opt("gemini_language");
        }
        if entries.contains_key("gemini_thinking_level") {
            cfg.gemini_thinking_level = opt("gemini_thinking_level");
        }
        if let Some(raw) = opt("gemini_vad_silence_duration_ms") {
            cfg.gemini_vad_silence_duration_ms = raw
                .parse::<u32>()
                .map_err(|_| ConfigError::InvalidNumber {
                    key: "GEMINI_VAD_SILENCE_DURATION_MS",
                    value: raw,
                })?
                .clamp(
                    MIN_GEMINI_VAD_SILENCE_DURATION_MS,
                    MAX_GEMINI_VAD_SILENCE_DURATION_MS,
                );
        }
        if let Some(raw_opt) = entries.get("gemini_custom_vocabulary") {
            cfg.gemini_custom_vocabulary = raw_opt
                .as_deref()
                .map(parse_custom_vocabulary)
                .unwrap_or_default();
        }
        if let Some(raw) = opt("gemini_compression_trigger_tokens") {
            cfg.gemini_compression_trigger_tokens =
                parse_u64("GEMINI_COMPRESSION_TRIGGER_TOKENS", raw)?;
        }
        if let Some(raw) = opt("gemini_compression_target_tokens") {
            cfg.gemini_compression_target_tokens =
                parse_u64("GEMINI_COMPRESSION_TARGET_TOKENS", raw)?;
        }
        if let Some(v) = opt("gemini_api_base_url") {
            cfg.gemini_api_base_url = v;
        }
        let explicit_summarizer_url = opt("summarizer_api_url");
        let explicit_summarizer_model = opt("summarizer_model");
        let explicit_summarizer_key = opt("summarizer_api_key");
        let (resolved_url, resolved_key, resolved_model) = resolve_summarizer_config_fields(
            explicit_summarizer_url.as_deref(),
            explicit_summarizer_model.as_deref(),
            None,
            explicit_summarizer_key.as_deref(),
            cfg.gemini_api_key.as_deref(),
            cfg.openai_api_key.as_deref(),
        );
        cfg.summarizer_api_url = resolved_url;
        cfg.summarizer_model = resolved_model;
        if entries.contains_key("summarizer_api_key") {
            cfg.summarizer_api_key = explicit_summarizer_key;
        } else {
            cfg.summarizer_api_key = resolved_key;
        }
        if let Some(raw) = opt("prompt_clarification_mode") {
            cfg.prompt_clarification_mode = PromptClarificationMode::parse(&raw)
                .ok_or(ConfigError::InvalidPromptClarificationMode(raw))?;
        }
        if let Some(raw_opt) = entries.get("project_roots") {
            cfg.project_roots = raw_opt
                .as_deref()
                .map(parse_project_roots)
                .unwrap_or_default();
        }
        if let Some(raw) = opt("default_agent_cli") {
            let normalized = raw.to_ascii_lowercase();
            cfg.default_agent_cli =
                AgentCli::parse(&normalized).ok_or(ConfigError::InvalidAgentCli(raw))?;
        }
        if entries.contains_key("default_agent_model") {
            cfg.default_agent_model = opt("default_agent_model");
        }
        if let Some(raw) = opt("tui_focus_shortcut") {
            cfg.tui_focus_shortcut = parse_shortcut(&raw)
                .map_err(ConfigError::InvalidShortcut)?
                .canonical();
        }

        Ok(cfg)
    }

    /// Returns the effective `(api_url, api_key, model)` tuple for the live
    /// `TurnSummarizer`, resolving `gemini_api_key` for Gemini endpoints,
    /// `openai_api_key` for OpenAI endpoints, and `None` for custom endpoints
    /// when `summarizer_api_key` is omitted.
    pub fn effective_summarizer_config(&self) -> (String, Option<String>, String) {
        let url = self.summarizer_api_url.trim();
        let url = if url.is_empty() {
            DEFAULT_SUMMARIZER_API_URL
        } else {
            url
        };
        let model = self.summarizer_model.trim();
        let model = if model.is_empty() {
            DEFAULT_SUMMARIZER_MODEL
        } else {
            model
        };
        let key = resolve_summarizer_key(
            url,
            self.summarizer_api_key.as_deref(),
            self.gemini_api_key.as_deref(),
            self.openai_api_key.as_deref(),
        );
        (url.to_string(), key, model.to_string())
    }

    /// Bootstraps configuration from SQLite `store`.
    ///
    /// If the SQLite `settings` table already contains rows, reads strictly from SQLite
    /// and ignores `legacy_dotenv_paths` and `process_env`.
    /// If the `settings` table is empty, imports values one time from `legacy_dotenv_paths`
    /// (earlier paths take precedence over later paths) and `process_env` (highest
    /// precedence), persists them into SQLite, and returns the resulting `AppConfig`.
    ///
    /// `db_path` and `socket_path` always come from the runtime arguments (never overridden
    /// by `DB_PATH` or `HYPERSESSION_SOCKET` in legacy `.env` files or env vars).
    pub fn bootstrap_from_store(
        store: &crate::Store,
        db_path: PathBuf,
        socket_path: PathBuf,
        legacy_dotenv_paths: &[PathBuf],
        process_env: &HashMap<String, String>,
    ) -> Result<Self, crate::StoreError> {
        if let Some(mut cfg) = store.load_settings(&db_path, &socket_path)? {
            let (chrome_bin, chrome_socket_path) = resolve_chrome_env(process_env);
            cfg.chrome_bin = chrome_bin;
            cfg.chrome_socket_path = chrome_socket_path;
            return Ok(cfg);
        }

        let mut merged = HashMap::new();
        for dotenv_path in legacy_dotenv_paths.iter().rev() {
            if !dotenv_path.exists() {
                continue;
            }
            if let Ok(iter) = dotenvy::from_path_iter(dotenv_path) {
                for (k, v) in iter.flatten() {
                    merged.insert(k, v);
                }
            }
        }
        for (k, v) in process_env {
            merged.insert(k.clone(), v.clone());
        }

        let mut cfg = Self::from_map(&merged)?;
        cfg.db_path = db_path;
        cfg.socket_path = socket_path;
        store.save_settings(&cfg)?;
        Ok(cfg)
    }
}

/// Returns candidate legacy `.env` paths in descending precedence order:
/// working directory `.env`, then `$XDG_CONFIG_HOME/hypersession/.env`.
pub fn legacy_dotenv_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        paths.push(cwd.join(".env"));
    }
    if let Some(global) = global_config_dotenv_path() {
        paths.push(global);
    }
    paths
}

/// Parses a comma-separated list of project root paths, expanding `~`.
pub fn parse_project_roots(raw: &str) -> Vec<PathBuf> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(expand_tilde)
        .collect()
}

/// Normalizes and validates an ElevenLabs Realtime semantic VAD `turn_detection.eagerness`
/// value (`"low"`, `"medium"`, or `"high"`, case-insensitive).
pub fn normalize_elevenlabs_turn_eagerness(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "low" => Some("low"),
        "medium" => Some("medium"),
        "high" => Some("high"),
        _ => None,
    }
}

/// Parses a comma- or newline-separated list of Gemini `customVocabulary` terms,
/// trimming whitespace, dropping empty entries, and deduplicating while preserving order.
pub fn parse_custom_vocabulary(raw: &str) -> Vec<String> {
    let mut terms = Vec::new();
    for part in raw.split([',', '\n']) {
        let term = part.trim();
        if !term.is_empty() && !terms.iter().any(|existing: &String| existing == term) {
            terms.push(term.to_string());
        }
    }
    terms
}

/// Resolves the default SQLite database path:
/// `$XDG_STATE_HOME/hypersession/hypersession.db`, falling back to
/// `$HOME/.local/state/hypersession/hypersession.db` (or `dirs::home_dir()`).
pub fn default_db_path(xdg_state_home: Option<&str>, home: Option<&str>) -> PathBuf {
    if let Some(dir) = xdg_state_home.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(dir)
            .join("hypersession")
            .join("hypersession.db");
    }
    let home_dir = home
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."));
    home_dir
        .join(".local")
        .join("state")
        .join("hypersession")
        .join("hypersession.db")
}

/// Derives the TUI log file path alongside the SQLite database file
/// (`<db_dir>/hypersession.log`, falling back to `hypersession.log`).
pub fn log_path_for_db(db_path: &Path) -> PathBuf {
    match db_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join("hypersession.log"),
        _ => PathBuf::from("hypersession.log"),
    }
}

/// Resolves the default Unix control socket path:
/// `$XDG_RUNTIME_DIR/hypersession.sock`, falling back to `/tmp/hypersession-$UID.sock`.
pub fn default_socket_path(xdg_runtime_dir: Option<&str>) -> PathBuf {
    if let Some(dir) = xdg_runtime_dir.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(dir).join("hypersession.sock");
    }
    let uid = unsafe { libc::geteuid() };
    PathBuf::from(format!("/tmp/hypersession-{uid}.sock"))
}

fn resolve_chrome_env(env: &HashMap<String, String>) -> (Option<PathBuf>, PathBuf) {
    let get = |key: &str| -> Option<String> {
        env.get(key)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let chrome_bin = get("CHROME_BIN").map(|p| expand_tilde(&p));
    let chrome_socket_path = get("HYPERSESSION_CHROME_SOCKET")
        .map(|p| expand_tilde(&p))
        .unwrap_or_else(|| {
            default_chrome_socket_path(env.get("XDG_RUNTIME_DIR").map(String::as_str))
        });
    (chrome_bin, chrome_socket_path)
}

/// Resolves the default Chrome bridge Unix socket path:
/// `$XDG_RUNTIME_DIR/hypersession-chrome.sock`, falling back to
/// `/tmp/hypersession-chrome-$UID.sock`.
pub fn default_chrome_socket_path(xdg_runtime_dir: Option<&str>) -> PathBuf {
    if let Some(dir) = xdg_runtime_dir.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(dir).join("hypersession-chrome.sock");
    }
    let uid = unsafe { libc::geteuid() };
    PathBuf::from(format!("/tmp/hypersession-chrome-{uid}.sock"))
}

pub fn expand_tilde(path: &str) -> PathBuf {
    if path == "~" {
        return dirs::home_dir().unwrap_or_else(|| PathBuf::from(path));
    }
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(path)
}

fn parse_u64(key: &'static str, raw: String) -> Result<u64, ConfigError> {
    raw.parse::<u64>()
        .map_err(|_| ConfigError::InvalidNumber { key, value: raw })
}

pub(crate) fn endpoint_host(url: &str) -> Option<&str> {
    let after_scheme = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(authority);
    let host = host.split(':').next().unwrap_or("");
    if host.is_empty() { None } else { Some(host) }
}

pub(crate) fn resolve_summarizer_config_fields(
    explicit_url: Option<&str>,
    explicit_model: Option<&str>,
    legacy_openai_model: Option<&str>,
    explicit_key: Option<&str>,
    gemini_api_key: Option<&str>,
    openai_api_key: Option<&str>,
) -> (String, Option<String>, String) {
    fn clean(v: Option<&str>) -> Option<&str> {
        v.map(str::trim).filter(|s| !s.is_empty())
    }
    let explicit_url = clean(explicit_url);
    let explicit_model = clean(explicit_model);
    let legacy_openai_model = clean(legacy_openai_model);
    let explicit_key = clean(explicit_key);
    let gemini_api_key = clean(gemini_api_key);
    let openai_api_key = clean(openai_api_key);

    let use_openai_fallback = explicit_url.is_none()
        && explicit_model.is_none()
        && explicit_key.is_none()
        && gemini_api_key.is_none()
        && openai_api_key.is_some();

    let (api_url, model) = if use_openai_fallback {
        (
            OPENAI_FALLBACK_SUMMARIZER_API_URL.to_string(),
            legacy_openai_model
                .unwrap_or(OPENAI_FALLBACK_SUMMARIZER_MODEL)
                .to_string(),
        )
    } else {
        let url = explicit_url.unwrap_or(DEFAULT_SUMMARIZER_API_URL);
        let is_openai_endpoint =
            endpoint_host(url).is_some_and(|h| h.eq_ignore_ascii_case("api.openai.com"));
        let model = explicit_model
            .or(if is_openai_endpoint {
                legacy_openai_model
            } else {
                None
            })
            .unwrap_or(DEFAULT_SUMMARIZER_MODEL);
        (url.to_string(), model.to_string())
    };

    let api_key = resolve_summarizer_key(&api_url, explicit_key, gemini_api_key, openai_api_key);
    (api_url, api_key, model)
}

fn resolve_summarizer_key(
    api_url: &str,
    explicit_key: Option<&str>,
    gemini_api_key: Option<&str>,
    openai_api_key: Option<&str>,
) -> Option<String> {
    let clean = |v: Option<&str>| {
        v.map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    if let Some(key) = clean(explicit_key) {
        return Some(key);
    }
    let host = endpoint_host(api_url)?;
    if host.eq_ignore_ascii_case("generativelanguage.googleapis.com") {
        clean(gemini_api_key)
    } else if host.eq_ignore_ascii_case("api.openai.com") {
        clean(openai_api_key)
    } else {
        None
    }
}
