use hypersession_core::config::{
    DEFAULT_ELEVENLABS_TURN_EAGERNESS, DEFAULT_GEMINI_VAD_SILENCE_DURATION_MS,
    MAX_GEMINI_VAD_SILENCE_DURATION_MS, MAX_VOICE_SPEED, MIN_GEMINI_VAD_SILENCE_DURATION_MS,
    MIN_VOICE_SPEED, normalize_elevenlabs_turn_eagerness,
};
use hypersession_core::{AppConfig, VoiceProvider};
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const DEFAULT_OPENAI_API_BASE_URL: &str = "https://api.openai.com";
pub const DEFAULT_ELEVENLABS_API_BASE_URL: &str = "https://api.elevenlabs.io";
pub const DEFAULT_GEMINI_API_BASE_URL: &str = "https://generativelanguage.googleapis.com";

#[derive(Debug, Error)]
pub enum VoiceError {
    #[error("missing API key for voice provider '{0}'")]
    MissingApiKey(&'static str),
    #[error("client secret minting failed ({status}): {body}")]
    ClientSecretHttp { status: u16, body: String },
    #[error("invalid client secret response: {0}")]
    InvalidClientSecretResponse(String),
    #[error("HTTP request error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("WebSocket error: {0}")]
    WebSocket(String),
    #[error("invalid WebSocket URL '{0}': {1}")]
    InvalidUrl(String, String),
    #[error("not connected to Realtime WebSocket")]
    NotConnected,
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("voice provider '{0}' does not support in-place session updates")]
    UnsupportedSessionUpdate(&'static str),
}

#[derive(Debug, Clone)]
pub struct ProviderEndpointConfig {
    pub provider: VoiceProvider,
    pub api_key: Option<String>,
    /// Optional API base URL override (e.g. `http://127.0.0.1:PORT` for tests or EU residency).
    pub api_base_url: String,
    /// Optional explicit WebSocket URL override (e.g. `ws://127.0.0.1:PORT/ws` for tests).
    pub ws_url_override: Option<String>,
    pub model: String,
    pub voice: String,
    pub language: Option<String>,
    /// Semantic VAD turn-taking eagerness for ElevenLabs Realtime (`low`, `medium`, `high`).
    pub elevenlabs_turn_eagerness: String,
    pub speed: f32,
    /// Optional thinking level for Gemini Live (`minimal`, `low`, `medium`, `high`).
    pub thinking_level: Option<String>,
    /// Gemini Live automatic activity detection end-of-speech silence duration in milliseconds.
    pub vad_silence_duration_ms: u32,
    /// Optional custom vocabulary hints for Gemini Live `inputAudioTranscription`.
    pub custom_vocabulary: Vec<String>,
    /// Gemini Live sliding window compression trigger token threshold (`0` disables compression).
    pub compression_trigger_tokens: u64,
    /// Gemini Live sliding window compression target token count (clamped to `<= trigger_tokens`).
    pub compression_target_tokens: u64,
    /// When true for OpenAI, connect directly using `Authorization: Bearer <api_key>`
    /// instead of minting an ephemeral client secret first.
    pub openai_direct_bearer: bool,
}

impl ProviderEndpointConfig {
    pub fn from_app_config(cfg: &AppConfig, provider: VoiceProvider) -> Self {
        match provider {
            VoiceProvider::Elevenlabs => Self {
                provider,
                api_key: cfg.elevenlabs_api_key.clone(),
                api_base_url: cfg.elevenlabs_api_base_url.clone(),
                ws_url_override: None,
                model: cfg.elevenlabs_realtime_model.clone(),
                voice: cfg.elevenlabs_realtime_voice.clone(),
                language: cfg.elevenlabs_language.clone(),
                elevenlabs_turn_eagerness: normalize_elevenlabs_turn_eagerness(
                    &cfg.elevenlabs_turn_eagerness,
                )
                .unwrap_or(DEFAULT_ELEVENLABS_TURN_EAGERNESS)
                .to_string(),
                speed: cfg.voice_speed.clamp(MIN_VOICE_SPEED, MAX_VOICE_SPEED),
                thinking_level: None,
                vad_silence_duration_ms: DEFAULT_GEMINI_VAD_SILENCE_DURATION_MS,
                custom_vocabulary: Vec::new(),
                compression_trigger_tokens: 0,
                compression_target_tokens: 0,
                openai_direct_bearer: false,
            },
            VoiceProvider::Openai => Self {
                provider,
                api_key: cfg.openai_api_key.clone(),
                api_base_url: DEFAULT_OPENAI_API_BASE_URL.to_string(),
                ws_url_override: None,
                model: cfg.openai_realtime_model.clone(),
                voice: cfg.openai_realtime_voice.clone(),
                language: None,
                elevenlabs_turn_eagerness: DEFAULT_ELEVENLABS_TURN_EAGERNESS.to_string(),
                speed: cfg.voice_speed.clamp(MIN_VOICE_SPEED, MAX_VOICE_SPEED),
                thinking_level: None,
                vad_silence_duration_ms: DEFAULT_GEMINI_VAD_SILENCE_DURATION_MS,
                custom_vocabulary: Vec::new(),
                compression_trigger_tokens: 0,
                compression_target_tokens: 0,
                openai_direct_bearer: false,
            },
            VoiceProvider::Gemini => Self {
                provider,
                api_key: cfg.gemini_api_key.clone(),
                api_base_url: cfg.gemini_api_base_url.clone(),
                ws_url_override: None,
                model: cfg.gemini_live_model.clone(),
                voice: cfg.gemini_live_voice.clone(),
                language: cfg.gemini_language.clone(),
                elevenlabs_turn_eagerness: DEFAULT_ELEVENLABS_TURN_EAGERNESS.to_string(),
                speed: cfg.voice_speed.clamp(MIN_VOICE_SPEED, MAX_VOICE_SPEED),
                thinking_level: cfg.gemini_thinking_level.clone(),
                vad_silence_duration_ms: cfg.gemini_vad_silence_duration_ms.clamp(
                    MIN_GEMINI_VAD_SILENCE_DURATION_MS,
                    MAX_GEMINI_VAD_SILENCE_DURATION_MS,
                ),
                custom_vocabulary: cfg.gemini_custom_vocabulary.clone(),
                compression_trigger_tokens: cfg.gemini_compression_trigger_tokens,
                compression_target_tokens: cfg.gemini_compression_target_tokens,
                openai_direct_bearer: false,
            },
        }
    }

    /// Applies raw SQLite `settings` entries for this provider in place,
    /// preserving runtime/test overrides (`ws_url_override`, `openai_direct_bearer`).
    pub fn apply_settings_entries(
        &mut self,
        entries: &std::collections::HashMap<String, Option<String>>,
    ) {
        if entries.is_empty() {
            return;
        }
        let get = |key: &str| -> Option<String> {
            entries
                .get(key)
                .and_then(|v| v.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        if let Some(raw) = get("voice_speed")
            && let Ok(speed) = raw.parse::<f32>()
        {
            self.speed = speed.clamp(MIN_VOICE_SPEED, MAX_VOICE_SPEED);
        }
        match self.provider {
            VoiceProvider::Elevenlabs => {
                if entries.contains_key("elevenlabs_api_key") {
                    self.api_key = get("elevenlabs_api_key");
                }
                if let Some(v) = get("elevenlabs_realtime_model") {
                    self.model = v;
                }
                if let Some(v) = get("elevenlabs_realtime_voice") {
                    self.voice = v;
                }
                if entries.contains_key("elevenlabs_language") {
                    self.language = get("elevenlabs_language");
                }
                if let Some(raw) = get("elevenlabs_turn_eagerness") {
                    match normalize_elevenlabs_turn_eagerness(&raw) {
                        Some(eagerness) => self.elevenlabs_turn_eagerness = eagerness.to_string(),
                        None => tracing::warn!(
                            key = "elevenlabs_turn_eagerness",
                            value = %raw,
                            "ignoring invalid ElevenLabs turn eagerness setting"
                        ),
                    }
                }
                if let Some(v) = get("elevenlabs_api_base_url") {
                    self.api_base_url = v;
                }
            }
            VoiceProvider::Openai => {
                if entries.contains_key("openai_api_key") {
                    self.api_key = get("openai_api_key");
                }
                if let Some(v) = get("openai_realtime_model") {
                    self.model = v;
                }
                if let Some(v) = get("openai_realtime_voice") {
                    self.voice = v;
                }
            }
            VoiceProvider::Gemini => {
                if entries.contains_key("gemini_api_key") {
                    self.api_key = get("gemini_api_key");
                }
                if let Some(v) = get("gemini_live_model") {
                    self.model = v;
                }
                if let Some(v) = get("gemini_live_voice") {
                    self.voice = v;
                }
                if entries.contains_key("gemini_language") {
                    self.language = get("gemini_language");
                }
                if entries.contains_key("gemini_thinking_level") {
                    self.thinking_level = get("gemini_thinking_level");
                }
                if let Some(raw) = get("gemini_vad_silence_duration_ms") {
                    match raw.parse::<u32>() {
                        Ok(ms) => {
                            self.vad_silence_duration_ms = ms.clamp(
                                MIN_GEMINI_VAD_SILENCE_DURATION_MS,
                                MAX_GEMINI_VAD_SILENCE_DURATION_MS,
                            );
                        }
                        Err(err) => tracing::warn!(
                            key = "gemini_vad_silence_duration_ms",
                            value = %raw,
                            %err,
                            "ignoring invalid VAD silence duration setting"
                        ),
                    }
                }
                if let Some(raw_opt) = entries.get("gemini_custom_vocabulary") {
                    self.custom_vocabulary = raw_opt
                        .as_deref()
                        .map(hypersession_core::config::parse_custom_vocabulary)
                        .unwrap_or_default();
                }
                if let Some(raw) = get("gemini_compression_trigger_tokens") {
                    match raw.parse::<u64>() {
                        Ok(tokens) => self.compression_trigger_tokens = tokens,
                        Err(err) => tracing::warn!(
                            key = "gemini_compression_trigger_tokens",
                            value = %raw,
                            %err,
                            "ignoring invalid compression threshold setting"
                        ),
                    }
                }
                if let Some(raw) = get("gemini_compression_target_tokens") {
                    match raw.parse::<u64>() {
                        Ok(tokens) => self.compression_target_tokens = tokens,
                        Err(err) => tracing::warn!(
                            key = "gemini_compression_target_tokens",
                            value = %raw,
                            %err,
                            "ignoring invalid compression threshold setting"
                        ),
                    }
                }
                if let Some(v) = get("gemini_api_base_url") {
                    self.api_base_url = v;
                }
            }
        }
    }

    pub fn client_secrets_url(&self) -> String {
        let base = self.api_base_url.trim_end_matches('/');
        match self.provider {
            VoiceProvider::Elevenlabs => format!("{base}/v1/convai/realtime/client_secrets"),
            VoiceProvider::Openai => format!("{base}/v1/realtime/client_secrets"),
            VoiceProvider::Gemini => format!("{base}/v1beta/auth_tokens"),
        }
    }

    pub fn websocket_url(&self) -> String {
        if let Some(override_url) = &self.ws_url_override {
            return override_url.clone();
        }
        let base = self.api_base_url.trim_end_matches('/');
        let ws_base = if let Some(rest) = base.strip_prefix("https://") {
            format!("wss://{rest}")
        } else if let Some(rest) = base.strip_prefix("http://") {
            format!("ws://{rest}")
        } else {
            base.to_string()
        };
        match self.provider {
            VoiceProvider::Elevenlabs => format!("{ws_base}/v1/convai/realtime"),
            VoiceProvider::Openai => {
                format!("{ws_base}/v1/realtime?model={}", self.model)
            }
            VoiceProvider::Gemini => {
                format!(
                    "{ws_base}/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent"
                )
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientSecret {
    pub value: String,
    pub expires_at: Option<u64>,
}
