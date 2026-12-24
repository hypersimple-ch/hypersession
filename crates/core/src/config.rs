use std::collections::HashMap;
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::VoiceProvider;

pub const DEFAULT_DB_PATH: &str = "./data/hypersession.db";
pub const DEFAULT_VOICE_SPEED: f32 = 1.15;
pub const MIN_VOICE_SPEED: f32 = 0.25;
pub const MAX_VOICE_SPEED: f32 = 1.5;
pub const DEFAULT_VOICE_IDLE_SLEEP_MS: u64 = 30_000;
pub const DEFAULT_ELEVENLABS_REALTIME_MODEL: &str = "eleven_realtime_v1_max";
pub const DEFAULT_ELEVENLABS_REALTIME_VOICE: &str = "brian";
pub const DEFAULT_ELEVENLABS_API_BASE_URL: &str = "https://api.elevenlabs.io";
pub const DEFAULT_OPENAI_REALTIME_MODEL: &str = "gpt-realtime";
pub const DEFAULT_OPENAI_REALTIME_VOICE: &str = "marin";
pub const DEFAULT_GEMINI_LIVE_MODEL: &str = "gemini-live-1";
pub const DEFAULT_GEMINI_LIVE_VOICE: &str = "Kore";
pub const DEFAULT_GEMINI_API_BASE_URL: &str = "https://generativelanguage.googleapis.com";
pub const DEFAULT_SUMMARIZER_API_URL: &str = "https://api.openai.com/v1/chat/completions";
pub const DEFAULT_SUMMARIZER_MODEL: &str = "gpt-4.1-mini";

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("invalid VOICE_PROVIDER value '{0}' (expected 'elevenlabs', 'openai', or 'gemini')")]
    InvalidVoiceProvider(String),
    #[error("invalid numeric value for {key}: '{value}'")]
    InvalidNumber { key: &'static str, value: String },
    #[error("failed to read dotenv file {path}: {source}")]
    DotenvRead {
        path: PathBuf,
        source: dotenvy::Error,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct AppConfig {
    pub db_path: PathBuf,
    pub socket_path: PathBuf,
    pub voice_provider: VoiceProvider,
    pub voice_speed: f32,
    pub voice_idle_sleep_ms: u64,
    pub elevenlabs_api_key: Option<String>,
    pub elevenlabs_realtime_model: String,
    pub elevenlabs_realtime_voice: String,
    pub elevenlabs_language: Option<String>,
    pub elevenlabs_api_base_url: String,
    pub openai_api_key: Option<String>,
    pub openai_realtime_model: String,
    pub openai_realtime_voice: String,
    pub gemini_api_key: Option<String>,
    pub gemini_live_model: String,
    pub gemini_live_voice: String,
    pub gemini_language: Option<String>,
    pub gemini_thinking_level: Option<String>,
    pub gemini_api_base_url: String,
    pub summarizer_api_url: String,
    pub summarizer_api_key: Option<String>,
    pub summarizer_model: String,
    pub project_roots: Vec<PathBuf>,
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
            .unwrap_or_else(|| PathBuf::from(DEFAULT_DB_PATH));

        let socket_path = get("HYPERSESSION_SOCKET")
            .map(|p| expand_tilde(&p))
            .unwrap_or_else(|| default_socket_path(env.get("XDG_RUNTIME_DIR").map(String::as_str)));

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

        let summarizer_api_key = get("SUMMARIZER_API_KEY").or_else(|| openai_api_key.clone());
        let summarizer_model = get("SUMMARIZER_MODEL")
            .or_else(|| get("OPENAI_SUMMARIZER_MODEL"))
            .unwrap_or_else(|| DEFAULT_SUMMARIZER_MODEL.to_string());

        let project_roots = match get("PROJECT_ROOTS") {
            Some(raw) => raw
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(expand_tilde)
                .collect(),
            None => vec![expand_tilde("~/Codes")],
        };

        Ok(Self {
            db_path,
            socket_path,
            voice_provider,
            voice_speed,
            voice_idle_sleep_ms,
            elevenlabs_api_key,
            elevenlabs_realtime_model: get("ELEVENLABS_REALTIME_MODEL")
                .unwrap_or_else(|| DEFAULT_ELEVENLABS_REALTIME_MODEL.to_string()),
            elevenlabs_realtime_voice: get("ELEVENLABS_REALTIME_VOICE")
                .unwrap_or_else(|| DEFAULT_ELEVENLABS_REALTIME_VOICE.to_string()),
            elevenlabs_language: get("ELEVENLABS_LANGUAGE"),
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
            gemini_thinking_level: get("GEMINI_THINKING_LEVEL"),
            gemini_api_base_url: get("GEMINI_API_BASE_URL")
                .unwrap_or_else(|| DEFAULT_GEMINI_API_BASE_URL.to_string()),
            summarizer_api_url: get("SUMMARIZER_API_URL")
                .unwrap_or_else(|| DEFAULT_SUMMARIZER_API_URL.to_string()),
            summarizer_api_key,
            summarizer_model,
            project_roots,
        })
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
