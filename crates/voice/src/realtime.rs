use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use http::header::{AUTHORIZATION, HeaderValue};
use hypersession_core::config::{MAX_VOICE_SPEED, MIN_VOICE_SPEED};
use hypersession_core::{
    AppConfig, OrchestratorMessage, OrchestratorRole, Store, VoiceProvider, VoiceState,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::audio::{PlaybackRingBuffer, REALTIME_SAMPLE_RATE};
use crate::prompt::{
    DEFAULT_HISTORY_CHAR_BUDGET, OrchestratorPromptContext, build_orchestrator_instructions,
    elevenlabs_orchestrator_tools, format_conversation_history, gemini_orchestrator_tools,
    orchestrator_tools,
};
use crate::standby::{IdleActivityTracker, StandbyQueues, WakeReason};

pub const DEFAULT_OPENAI_API_BASE_URL: &str = "https://api.openai.com";
pub const DEFAULT_ELEVENLABS_API_BASE_URL: &str = "https://api.elevenlabs.io";
pub const DEFAULT_GEMINI_API_BASE_URL: &str = "https://generativelanguage.googleapis.com";
const GEMINI_SETUP_TIMEOUT: Duration = Duration::from_secs(15);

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
    #[error("store error: {0}")]
    Store(#[from] hypersession_core::StoreError),
    #[error("protocol error: {0}")]
    Protocol(String),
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
    pub speed: f32,
    /// Optional thinking level for Gemini Live (`minimal`, `low`, `medium`, `high`).
    pub thinking_level: Option<String>,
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
                speed: cfg.voice_speed.clamp(MIN_VOICE_SPEED, MAX_VOICE_SPEED),
                thinking_level: None,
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
                speed: cfg.voice_speed.clamp(MIN_VOICE_SPEED, MAX_VOICE_SPEED),
                thinking_level: None,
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
                speed: cfg.voice_speed.clamp(MIN_VOICE_SPEED, MAX_VOICE_SPEED),
                thinking_level: cfg.gemini_thinking_level.clone(),
                openai_direct_bearer: false,
            },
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

/// Builds the JSON request body for `POST .../client_secrets`.
pub fn build_client_secret_payload(cfg: &ProviderEndpointConfig, instructions: &str) -> Value {
    match cfg.provider {
        VoiceProvider::Elevenlabs => {
            let mut input = json!({
                "format": { "type": "audio/pcm", "rate": REALTIME_SAMPLE_RATE },
                "turn_detection": {
                    "type": "semantic_vad",
                    "eagerness": "medium",
                    "create_response": true,
                    "interrupt_response": true
                }
            });
            if let Some(lang) = cfg.language.as_deref().filter(|s| !s.is_empty()) {
                input["transcription"] = json!({ "language": lang });
            }
            json!({
                "session": {
                    "type": "realtime",
                    "model": cfg.model,
                    "instructions": instructions,
                    "output_modalities": ["audio"],
                    "audio": {
                        "input": input,
                        "output": {
                            "format": { "type": "audio/pcm" },
                            "voice": cfg.voice
                        }
                    },
                    "tools": elevenlabs_orchestrator_tools(),
                    "tool_choice": "auto"
                },
                "expires_after": { "anchor": "created_at", "seconds": 600 }
            })
        }
        VoiceProvider::Openai => {
            json!({
                "session": {
                    "type": "realtime",
                    "model": cfg.model,
                    "instructions": instructions,
                    "audio": {
                        "input": {
                            "transcription": { "model": "gpt-4o-mini-transcribe" },
                            "turn_detection": { "type": "semantic_vad" }
                        },
                        "output": {
                            "voice": cfg.voice,
                            "speed": cfg.speed.clamp(MIN_VOICE_SPEED, MAX_VOICE_SPEED)
                        }
                    },
                    "tools": orchestrator_tools(),
                    "tool_choice": "auto"
                }
            })
        }
        VoiceProvider::Gemini => json!({}),
    }
}

/// Builds the post-connect `session.update` (or Gemini Live `setup`) event sent over the
/// Realtime WebSocket with Orchestrator instructions and all 13 tool schemas.
pub fn build_session_update_event(cfg: &ProviderEndpointConfig, instructions: &str) -> Value {
    match cfg.provider {
        VoiceProvider::Elevenlabs => {
            let mut input = json!({
                "format": { "type": "audio/pcm", "rate": REALTIME_SAMPLE_RATE },
                "turn_detection": {
                    "type": "semantic_vad",
                    "eagerness": "medium",
                    "create_response": true,
                    "interrupt_response": true
                }
            });
            if let Some(lang) = cfg.language.as_deref().filter(|s| !s.is_empty()) {
                input["transcription"] = json!({ "language": lang });
            }
            json!({
                "type": "session.update",
                "session": {
                    "type": "realtime",
                    "model": cfg.model,
                    "instructions": instructions,
                    "output_modalities": ["audio"],
                    "audio": {
                        "input": input,
                        "output": {
                            "format": { "type": "audio/pcm", "rate": REALTIME_SAMPLE_RATE },
                            "voice": cfg.voice
                        }
                    },
                    "tools": elevenlabs_orchestrator_tools(),
                    "tool_choice": "auto"
                }
            })
        }
        VoiceProvider::Openai => {
            json!({
                "type": "session.update",
                "session": {
                    "type": "realtime",
                    "model": cfg.model,
                    "instructions": instructions,
                    "output_modalities": ["audio"],
                    "audio": {
                        "input": {
                            "format": { "type": "audio/pcm", "rate": REALTIME_SAMPLE_RATE },
                            "transcription": { "model": "gpt-4o-mini-transcribe" },
                            "turn_detection": {
                                "type": "semantic_vad",
                                "create_response": true,
                                "interrupt_response": true
                            }
                        },
                        "output": {
                            "format": { "type": "audio/pcm", "rate": REALTIME_SAMPLE_RATE },
                            "voice": cfg.voice,
                            "speed": cfg.speed.clamp(MIN_VOICE_SPEED, MAX_VOICE_SPEED)
                        }
                    },
                    "tools": orchestrator_tools(),
                    "tool_choice": "auto"
                }
            })
        }
        VoiceProvider::Gemini => {
            let model = if cfg.model.starts_with("models/") {
                cfg.model.clone()
            } else {
                format!("models/{}", cfg.model)
            };
            let mut speech_config = json!({
                "voiceConfig": {
                    "prebuiltVoiceConfig": {
                        "voiceName": cfg.voice
                    }
                }
            });
            if let Some(lang) = cfg.language.as_deref().filter(|s| !s.is_empty()) {
                speech_config["languageCode"] = json!(lang);
            }
            let mut gen_config = json!({
                "responseModalities": ["AUDIO"],
                "speechConfig": speech_config,
            });
            if let Some(level) = cfg.thinking_level.as_deref().filter(|s| !s.is_empty()) {
                gen_config["thinkingConfig"] = json!({
                    "thinkingLevel": level.to_ascii_uppercase()
                });
            }
            json!({
                "setup": {
                    "model": model,
                    "generationConfig": gen_config,
                    "systemInstruction": {
                        "parts": [{ "text": instructions }]
                    },
                    "tools": gemini_orchestrator_tools(),
                    "inputAudioTranscription": {},
                    "outputAudioTranscription": {},
                    "realtimeInputConfig": {
                        "activityHandling": "START_OF_ACTIVITY_INTERRUPTS"
                    }
                }
            })
        }
    }
}

/// Mints an ephemeral Realtime client secret over HTTPS/HTTP.
pub async fn mint_client_secret(
    http: &reqwest::Client,
    cfg: &ProviderEndpointConfig,
    instructions: &str,
) -> Result<ClientSecret, VoiceError> {
    let api_key = cfg
        .api_key
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or(VoiceError::MissingApiKey(cfg.provider.as_str()))?;

    let url = cfg.client_secrets_url();
    let body = build_client_secret_payload(cfg, instructions);

    let req = match cfg.provider {
        VoiceProvider::Elevenlabs => http.post(&url).header("xi-api-key", api_key).json(&body),
        VoiceProvider::Openai => http.post(&url).bearer_auth(api_key).json(&body),
        VoiceProvider::Gemini => http
            .post(&url)
            .header("x-goog-api-key", api_key)
            .json(&body),
    };

    let resp = req.send().await?;
    let status = resp.status();
    let text = resp.text().await?;
    if !status.is_success() {
        return Err(VoiceError::ClientSecretHttp {
            status: status.as_u16(),
            body: text,
        });
    }

    let payload: Value = serde_json::from_str(&text)
        .map_err(|e| VoiceError::InvalidClientSecretResponse(e.to_string()))?;

    let value = payload
        .get("value")
        .and_then(Value::as_str)
        .or_else(|| {
            payload
                .get("client_secret")
                .and_then(|cs| cs.get("value"))
                .and_then(Value::as_str)
        })
        .map(str::to_string)
        .ok_or_else(|| {
            VoiceError::InvalidClientSecretResponse("missing 'value' or 'client_secret.value'".into())
        })?;

    let expires_at = payload
        .get("expires_at")
        .and_then(Value::as_u64)
        .or_else(|| {
            payload
                .get("client_secret")
                .and_then(|cs| cs.get("expires_at"))
                .and_then(Value::as_u64)
        });

    Ok(ClientSecret { value, expires_at })
}

/// High-level events emitted by `RealtimeSession` for the daemon/TUI/tool executor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RealtimeEvent {
    Connected {
        provider: VoiceProvider,
        resumed: bool,
    },
    Disconnected {
        provider: VoiceProvider,
        reason: String,
    },
    Slept {
        provider: VoiceProvider,
    },
    SpeechStarted,
    SpeechStopped,
    UserTranscriptDelta {
        item_id: Option<String>,
        delta: String,
    },
    UserTranscriptCompleted {
        item_id: Option<String>,
        transcript: String,
    },
    AssistantAudioDelta {
        pcm16_24k: Vec<u8>,
    },
    AssistantTranscriptDelta {
        delta: String,
    },
    AssistantTranscriptCompleted {
        transcript: String,
    },
    ToolCallRequested {
        call_id: String,
        name: String,
        arguments: Value,
    },
    /// Emitted on `response.done` when no output item has `type == "function_call"`.
    TurnBoundary {
        provider: VoiceProvider,
        response_id: Option<String>,
    },
    Error {
        message: String,
    },
}

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;
type WsWriter = SplitSink<WsStream, Message>;
type WsReader = SplitStream<WsStream>;

/// Active WebSocket connection to ElevenLabs Realtime, OpenAI Realtime, or Gemini Live.
pub struct RealtimeConnection {
    pub provider: VoiceProvider,
    writer: WsWriter,
    reader: WsReader,
}

impl RealtimeConnection {
    /// Connects to the provider's Realtime WebSocket, minting an ephemeral client secret
    /// for ElevenLabs/OpenAI (unless `cfg.openai_direct_bearer` is true) or authenticating
    /// with `?key=` for Gemini Live. Sends the initial `session.update` / `setup` message
    /// immediately (and awaits `setupComplete` for Gemini Live).
    pub async fn connect(
        http: &reqwest::Client,
        cfg: &ProviderEndpointConfig,
        instructions: &str,
    ) -> Result<Self, VoiceError> {
        let token = if cfg.provider == VoiceProvider::Gemini
            || (cfg.provider == VoiceProvider::Openai && cfg.openai_direct_bearer)
        {
            cfg.api_key
                .as_deref()
                .filter(|s| !s.is_empty())
                .ok_or(VoiceError::MissingApiKey(cfg.provider.as_str()))?
                .to_string()
        } else {
            mint_client_secret(http, cfg, instructions).await?.value
        };

        let mut ws_url = cfg.websocket_url();
        if cfg.provider == VoiceProvider::Gemini && !ws_url.contains("key=") {
            let sep = if ws_url.contains('?') { '&' } else { '?' };
            ws_url = format!("{ws_url}{sep}key={token}");
        }
        let mut request = ws_url
            .as_str()
            .into_client_request()
            .map_err(|e| VoiceError::InvalidUrl(ws_url.clone(), e.to_string()))?;

        match cfg.provider {
            VoiceProvider::Elevenlabs => {
                let subproto = format!("realtime, openai-insecure-api-key.{token}");
                let val = HeaderValue::from_str(&subproto)
                    .map_err(|e| VoiceError::WebSocket(format!("invalid subprotocol header: {e}")))?;
                request.headers_mut().insert("Sec-WebSocket-Protocol", val);
            }
            VoiceProvider::Openai => {
                let auth = format!("Bearer {token}");
                let val = HeaderValue::from_str(&auth)
                    .map_err(|e| VoiceError::WebSocket(format!("invalid Authorization header: {e}")))?;
                request.headers_mut().insert(AUTHORIZATION, val);
            }
            VoiceProvider::Gemini => {}
        }

        let redacted_url = if cfg.provider == VoiceProvider::Gemini {
            ws_url.split("key=").next().unwrap_or(&ws_url).to_string() + "key=***"
        } else {
            ws_url.clone()
        };
        info!(provider = cfg.provider.as_str(), ws_url = %redacted_url, "connecting Realtime WebSocket");
        let (stream, _resp) = connect_async(request)
            .await
            .map_err(|e| VoiceError::WebSocket(e.to_string()))?;

        let (writer, reader) = stream.split();
        let mut conn = Self {
            provider: cfg.provider,
            writer,
            reader,
        };

        let update = build_session_update_event(cfg, instructions);
        conn.send_json(&update).await?;

        if cfg.provider == VoiceProvider::Gemini {
            let setup_res = tokio::time::timeout(GEMINI_SETUP_TIMEOUT, async {
                loop {
                    match conn.recv_json().await? {
                        Some(frame) if frame.get("setupComplete").is_some() => return Ok(()),
                        Some(frame) => {
                            debug!(%frame, "ignoring pre-setupComplete Gemini frame");
                        }
                        None => {
                            return Err(VoiceError::WebSocket(
                                "Gemini Live closed before setupComplete".into(),
                            ));
                        }
                    }
                }
            })
            .await
            .map_err(|_| VoiceError::Protocol("timed out waiting for Gemini setupComplete".into()))?;
            setup_res?;
            info!(provider = cfg.provider.as_str(), "Gemini Live WebSocket connected; setupComplete received");
        } else {
            info!(provider = cfg.provider.as_str(), "Realtime WebSocket connected; session.update sent");
        }

        Ok(conn)
    }

    pub async fn send_json(&mut self, value: &Value) -> Result<(), VoiceError> {
        let text = serde_json::to_string(value)?;
        self.writer
            .send(Message::Text(text.into()))
            .await
            .map_err(|e| VoiceError::WebSocket(e.to_string()))
    }

    /// Streams a base64-encoded PCM16 24kHz mono mic audio chunk.
    pub async fn send_audio_pcm16(&mut self, pcm16_le: &[u8]) -> Result<(), VoiceError> {
        let payload = match self.provider {
            VoiceProvider::Gemini => json!({
                "realtimeInput": {
                    "audio": {
                        "data": BASE64.encode(pcm16_le),
                        "mimeType": format!("audio/pcm;rate={REALTIME_SAMPLE_RATE}")
                    }
                }
            }),
            VoiceProvider::Elevenlabs | VoiceProvider::Openai => json!({
                "type": "input_audio_buffer.append",
                "audio": BASE64.encode(pcm16_le)
            }),
        };
        self.send_json(&payload).await
    }

    /// Injects text context silently without triggering a spoken response.
    pub async fn send_silent_context(&mut self, text: &str) -> Result<(), VoiceError> {
        let payload = match self.provider {
            VoiceProvider::Gemini => json!({
                "clientContent": {
                    "turns": [{
                        "role": "user",
                        "parts": [{ "text": text }]
                    }],
                    "turnComplete": false
                }
            }),
            VoiceProvider::Elevenlabs | VoiceProvider::Openai => json!({
                "type": "conversation.item.create",
                "item": {
                    "type": "message",
                    "role": "user",
                    "content": [{ "type": "input_text", "text": text }]
                }
            }),
        };
        self.send_json(&payload).await
    }

    /// Sends a user text message and immediately triggers a model response.
    pub async fn send_user_text_and_respond(&mut self, text: &str) -> Result<(), VoiceError> {
        match self.provider {
            VoiceProvider::Gemini => {
                let payload = json!({
                    "clientContent": {
                        "turns": [{
                            "role": "user",
                            "parts": [{ "text": text }]
                        }],
                        "turnComplete": true
                    }
                });
                self.send_json(&payload).await
            }
            VoiceProvider::Elevenlabs | VoiceProvider::Openai => {
                self.send_silent_context(text).await?;
                self.send_json(&json!({ "type": "response.create" })).await
            }
        }
    }

    /// Returns a tool execution result and triggers continuation.
    pub async fn send_tool_output(
        &mut self,
        call_id: &str,
        tool_name: &str,
        output: &Value,
    ) -> Result<(), VoiceError> {
        match self.provider {
            VoiceProvider::Gemini => {
                let response_obj = match output {
                    Value::Object(_) => output.clone(),
                    other => json!({ "result": other }),
                };
                let payload = json!({
                    "toolResponse": {
                        "functionResponses": [{
                            "id": call_id,
                            "name": tool_name,
                            "response": response_obj
                        }]
                    }
                });
                self.send_json(&payload).await
            }
            VoiceProvider::Elevenlabs | VoiceProvider::Openai => {
                let output_str = match output {
                    Value::String(s) => s.clone(),
                    other => serde_json::to_string(other)?,
                };
                let payload = json!({
                    "type": "conversation.item.create",
                    "item": {
                        "type": "function_call_output",
                        "call_id": call_id,
                        "output": output_str
                    }
                });
                self.send_json(&payload).await?;
                self.send_json(&json!({ "type": "response.create" })).await
            }
        }
    }

    pub async fn close(&mut self) {
        let _ = self.writer.send(Message::Close(None)).await;
    }

    /// Reads the next text or binary JSON frame from the WebSocket (skipping pings/pongs).
    /// Returns `Ok(None)` when the server closes the connection.
    pub async fn recv_json(&mut self) -> Result<Option<Value>, VoiceError> {
        loop {
            match self.reader.next().await {
                Some(Ok(Message::Text(text))) => {
                    let val: Value = serde_json::from_str(&text)?;
                    return Ok(Some(val));
                }
                Some(Ok(Message::Binary(bytes))) => {
                    let val: Value = serde_json::from_slice(&bytes)?;
                    return Ok(Some(val));
                }
                Some(Ok(Message::Ping(data))) => {
                    let _ = self.writer.send(Message::Pong(data)).await;
                }
                Some(Ok(Message::Close(_))) | None => return Ok(None),
                Some(Ok(_)) => continue,
                Some(Err(e)) => return Err(VoiceError::WebSocket(e.to_string())),
            }
        }
    }
}

/// Manages a Realtime voice session with:
/// - provider switching (`Elevenlabs` / `Openai` / `Gemini`)
/// - barge-in immediate playback ring flush on `speech_started` / Gemini `interrupted`
/// - Turn Boundary detection (`response.done` / Gemini `turnComplete` without tool calls)
/// - silent context injection without triggering a spoken response
/// - idle standby sleep after `idle_sleep_ms` and seamless resume with SQLite history
pub struct RealtimeVoiceEngine {
    http: reqwest::Client,
    active_provider: VoiceProvider,
    elevenlabs_cfg: ProviderEndpointConfig,
    openai_cfg: ProviderEndpointConfig,
    gemini_cfg: ProviderEndpointConfig,
    idle_sleep_ms: u64,
    conn: Option<RealtimeConnection>,
    state: VoiceState,
    activity: IdleActivityTracker,
    last_activity_at: Instant,
    queues: StandbyQueues,
    playback_ring: Option<Arc<PlaybackRingBuffer>>,
    store: Option<Arc<Store>>,
    gemini_user_transcript_buf: String,
    gemini_assistant_transcript_buf: String,
    event_tx: mpsc::UnboundedSender<RealtimeEvent>,
    event_rx: Option<mpsc::UnboundedReceiver<RealtimeEvent>>,
}

impl RealtimeVoiceEngine {
    pub fn new(
        active_provider: VoiceProvider,
        elevenlabs_cfg: ProviderEndpointConfig,
        openai_cfg: ProviderEndpointConfig,
        gemini_cfg: ProviderEndpointConfig,
        idle_sleep_ms: u64,
    ) -> Self {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        Self {
            http: reqwest::Client::new(),
            active_provider,
            elevenlabs_cfg,
            openai_cfg,
            gemini_cfg,
            idle_sleep_ms,
            conn: None,
            state: VoiceState::Standby,
            activity: IdleActivityTracker::default(),
            last_activity_at: Instant::now(),
            queues: StandbyQueues::default(),
            playback_ring: None,
            store: None,
            gemini_user_transcript_buf: String::new(),
            gemini_assistant_transcript_buf: String::new(),
            event_tx,
            event_rx: Some(event_rx),
        }
    }

    pub fn with_playback_ring(mut self, ring: Arc<PlaybackRingBuffer>) -> Self {
        self.playback_ring = Some(ring);
        self
    }

    pub fn with_store(mut self, store: Arc<Store>) -> Self {
        self.store = Some(store);
        self
    }

    pub fn take_event_receiver(&mut self) -> Option<mpsc::UnboundedReceiver<RealtimeEvent>> {
        self.event_rx.take()
    }

    pub fn state(&self) -> VoiceState {
        self.state
    }

    pub fn active_provider(&self) -> VoiceProvider {
        self.active_provider
    }

    pub fn is_connected(&self) -> bool {
        self.conn.is_some()
    }

    pub fn activity(&self) -> &IdleActivityTracker {
        &self.activity
    }

    pub fn standby_queues_mut(&mut self) -> &mut StandbyQueues {
        &mut self.queues
    }

    fn current_cfg(&self) -> &ProviderEndpointConfig {
        match self.active_provider {
            VoiceProvider::Elevenlabs => &self.elevenlabs_cfg,
            VoiceProvider::Openai => &self.openai_cfg,
            VoiceProvider::Gemini => &self.gemini_cfg,
        }
    }

    pub fn build_instructions(&self, resumed_from_sleep: bool) -> String {
        let (workers, focus, attention, history_text) = if let Some(store) = &self.store {
            let workers = store.list_workers(false).unwrap_or_default();
            let focus = store.get_focus().ok().flatten();
            let attention = store.list_attention().unwrap_or_default();
            let history_text = if resumed_from_sleep {
                let messages = store
                    .list_orchestrator_messages(40)
                    .unwrap_or_default();
                format_conversation_history(&messages, DEFAULT_HISTORY_CHAR_BUDGET)
            } else {
                None
            };
            (workers, focus, attention, history_text)
        } else {
            (Vec::new(), None, Vec::new(), None)
        };

        let ctx = OrchestratorPromptContext {
            attention_queue: attention,
            history_text,
            resumed_from_sleep,
        };
        build_orchestrator_instructions(&workers, focus.as_deref(), &ctx)
    }

    /// Refreshes provider endpoint configs, API keys, and idle sleep timeout from the
    /// attached SQLite `Store` without disrupting an active WebSocket session.
    /// Returns `true` if settings were loaded from SQLite.
    pub fn refresh_config_from_store(&mut self) -> bool {
        let Some(store) = &self.store else {
            return false;
        };
        let Ok(entries) = store.load_settings_entries() else {
            return false;
        };
        if entries.is_empty() {
            return false;
        }
        let get = |key: &str| -> Option<String> {
            entries
                .get(key)
                .and_then(|v| v.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        if let Some(raw) = get("voice_idle_sleep_ms")
            && let Ok(ms) = raw.parse::<u64>()
        {
            self.idle_sleep_ms = ms;
        }
        if let Some(raw) = get("voice_speed")
            && let Ok(speed) = raw.parse::<f32>()
        {
            let clamped = speed.clamp(MIN_VOICE_SPEED, MAX_VOICE_SPEED);
            self.elevenlabs_cfg.speed = clamped;
            self.openai_cfg.speed = clamped;
            self.gemini_cfg.speed = clamped;
        }
        if entries.contains_key("elevenlabs_api_key") {
            self.elevenlabs_cfg.api_key = get("elevenlabs_api_key");
        }
        if let Some(v) = get("elevenlabs_realtime_model") {
            self.elevenlabs_cfg.model = v;
        }
        if let Some(v) = get("elevenlabs_realtime_voice") {
            self.elevenlabs_cfg.voice = v;
        }
        if entries.contains_key("elevenlabs_language") {
            self.elevenlabs_cfg.language = get("elevenlabs_language");
        }
        if let Some(v) = get("elevenlabs_api_base_url") {
            self.elevenlabs_cfg.api_base_url = v;
        }
        if entries.contains_key("openai_api_key") {
            self.openai_cfg.api_key = get("openai_api_key");
        }
        if let Some(v) = get("openai_realtime_model") {
            self.openai_cfg.model = v;
        }
        if let Some(v) = get("openai_realtime_voice") {
            self.openai_cfg.voice = v;
        }
        if entries.contains_key("gemini_api_key") {
            self.gemini_cfg.api_key = get("gemini_api_key");
        }
        if let Some(v) = get("gemini_live_model") {
            self.gemini_cfg.model = v;
        }
        if let Some(v) = get("gemini_live_voice") {
            self.gemini_cfg.voice = v;
        }
        if entries.contains_key("gemini_language") {
            self.gemini_cfg.language = get("gemini_language");
        }
        if entries.contains_key("gemini_thinking_level") {
            self.gemini_cfg.thinking_level = get("gemini_thinking_level");
        }
        if let Some(v) = get("gemini_api_base_url") {
            self.gemini_cfg.api_base_url = v;
        }
        true
    }

    /// Opens the WebSocket connection (minting ephemeral secret unless OpenAI direct bearer),
    /// sends `session.update`, and flushes any queued wake audio / silent syncs / texts / turn boundary prompt.
    pub async fn connect(&mut self, resumed_from_sleep: bool) -> Result<String, VoiceError> {
        self.refresh_config_from_store();
        let instructions = self.build_instructions(resumed_from_sleep);
        let cfg = self.current_cfg().clone();
        let mut conn = RealtimeConnection::connect(&self.http, &cfg, &instructions).await?;

        self.activity.reset();
        self.gemini_user_transcript_buf.clear();
        self.gemini_assistant_transcript_buf.clear();
        self.last_activity_at = Instant::now();
        self.state = VoiceState::Listening;

        // Flush queued buffers in exact legacy order.
        for frame in self.queues.wake_audio.drain_all() {
            conn.send_audio_pcm16(&frame).await?;
        }
        while let Some(ctx_text) = self.queues.pending_silent_syncs.pop_front() {
            conn.send_silent_context(&ctx_text).await?;
        }
        while let Some(user_text) = self.queues.pending_text_messages.pop_front() {
            conn.send_user_text_and_respond(&user_text).await?;
        }
        if let Some(prompt) = self.queues.pending_turn_boundary_prompt.take() {
            conn.send_user_text_and_respond(&prompt).await?;
        }

        self.conn = Some(conn);
        let _ = self.event_tx.send(RealtimeEvent::Connected {
            provider: self.active_provider,
            resumed: resumed_from_sleep,
        });
        Ok(instructions)
    }

    /// Enters idle standby sleep by closing the WebSocket while keeping local
    /// history (in SQLite) and pre-roll buffers intact.
    pub async fn sleep(&mut self) {
        if let Some(mut conn) = self.conn.take() {
            conn.close().await;
        }
        self.activity.reset();
        self.gemini_user_transcript_buf.clear();
        self.gemini_assistant_transcript_buf.clear();
        self.state = VoiceState::Standby;
        let _ = self.event_tx.send(RealtimeEvent::Slept {
            provider: self.active_provider,
        });
    }

    /// Checks whether the idle standby timeout has elapsed; if so, calls `sleep()`.
    /// Returns `true` if the session transitioned into sleep.
    pub async fn maybe_sleep_if_idle(&mut self) -> bool {
        if self.conn.is_none() || self.idle_sleep_ms == 0 {
            return false;
        }
        let elapsed_ms = self.last_activity_at.elapsed().as_millis() as u64;
        if let Some(delay_ms) = self.activity.next_sleep_delay_ms(0, self.idle_sleep_ms)
            && elapsed_ms >= delay_ms
        {
            self.sleep().await;
            return true;
        }
        false
    }

    /// Wakes from standby (for PTT, unmute speech, pending Attention Queue item, etc.),
    /// seeding wake audio from pre-roll and re-injecting recent SQLite conversation history.
    pub async fn wake(&mut self, _reason: WakeReason) -> Result<String, VoiceError> {
        self.queues.seed_wake_audio_from_pre_roll();
        self.connect(true).await
    }

    /// Switches provider (`Elevenlabs` <-> `Openai`). If currently connected, disconnects
    /// the old provider and reconnects the new provider with recent SQLite context.
    pub async fn switch_provider(
        &mut self,
        next: VoiceProvider,
    ) -> Result<bool, VoiceError> {
        if next == self.active_provider {
            return Ok(false);
        }
        let was_connected = self.conn.is_some();
        if let Some(mut conn) = self.conn.take() {
            conn.close().await;
        }
        self.activity.reset();
        self.active_provider = next;
        if was_connected {
            self.connect(true).await?;
        } else {
            self.state = VoiceState::Standby;
        }
        Ok(true)
    }

    pub async fn send_audio_pcm16(&mut self, pcm16_le: &[u8]) -> Result<(), VoiceError> {
        if let Some(conn) = &mut self.conn {
            conn.send_audio_pcm16(pcm16_le).await
        } else {
            self.queues.pre_roll.push(pcm16_le.to_vec());
            Ok(())
        }
    }

    pub async fn send_silent_context(&mut self, text: &str) -> Result<(), VoiceError> {
        self.record_history(OrchestratorRole::System, text, None, None);
        if let Some(conn) = &mut self.conn {
            conn.send_silent_context(text).await
        } else {
            self.queues.pending_silent_syncs.push_back(text.to_string());
            Ok(())
        }
    }

    /// Sends a user/system prompt that triggers a spoken response (`response.create`),
    /// waking from standby if disconnected or queueing for wake if not yet connected.
    pub async fn send_user_text_and_respond(&mut self, text: &str) -> Result<(), VoiceError> {
        self.last_activity_at = Instant::now();
        if let Some(conn) = &mut self.conn {
            conn.send_user_text_and_respond(text).await
        } else {
            self.queues.pending_text_messages.push_back(text.to_string());
            Ok(())
        }
    }

    /// Sends a Turn Boundary announcement (`[TURN_BOUNDARY:AUTO_FOCUS]` or
    /// `[TURN_BOUNDARY:BRIEFING]`), waking from standby if disconnected.
    pub async fn send_turn_boundary_prompt(&mut self, prompt: &str) -> Result<(), VoiceError> {
        self.last_activity_at = Instant::now();
        if let Some(conn) = &mut self.conn {
            conn.send_user_text_and_respond(prompt).await
        } else {
            self.queues.pending_turn_boundary_prompt = Some(prompt.to_string());
            self.wake(WakeReason::PendingAttention).await?;
            Ok(())
        }
    }

    pub fn has_api_key(&self, provider: VoiceProvider) -> bool {
        match provider {
            VoiceProvider::Elevenlabs => self
                .elevenlabs_cfg
                .api_key
                .as_deref()
                .is_some_and(|s| !s.is_empty()),
            VoiceProvider::Openai => self
                .openai_cfg
                .api_key
                .as_deref()
                .is_some_and(|s| !s.is_empty()),
            VoiceProvider::Gemini => self
                .gemini_cfg
                .api_key
                .as_deref()
                .is_some_and(|s| !s.is_empty()),
        }
    }

    pub fn has_active_api_key(&self) -> bool {
        self.has_api_key(self.active_provider)
    }

    pub async fn send_tool_output(
        &mut self,
        call_id: &str,
        tool_name: &str,
        ok: bool,
        output: &Value,
    ) -> Result<(), VoiceError> {
        self.send_tool_output_with_log(call_id, tool_name, ok, output, true)
            .await
    }

    pub async fn send_tool_output_with_log(
        &mut self,
        call_id: &str,
        tool_name: &str,
        ok: bool,
        output: &Value,
        persist_log: bool,
    ) -> Result<(), VoiceError> {
        self.activity.in_flight_tool_calls = self.activity.in_flight_tool_calls.saturating_sub(1);
        self.last_activity_at = Instant::now();
        if persist_log {
            let summary = format!(
                "{tool_name}: {}",
                serde_json::to_string(output).unwrap_or_default()
            );
            self.record_history(OrchestratorRole::Tool, &summary, Some(tool_name), Some(ok));
        }
        let conn = self.conn.as_mut().ok_or(VoiceError::NotConnected)?;
        conn.send_tool_output(call_id, tool_name, output).await
    }

    /// Reads and processes the next server WebSocket event, updating state,
    /// flushing playback on barge-in, persisting transcripts to SQLite, and
    /// emitting `RealtimeEvent`s. Returns `Ok(None)` if not connected or closed.
    pub async fn poll_once(&mut self) -> Result<Option<Vec<RealtimeEvent>>, VoiceError> {
        let Some(conn) = &mut self.conn else {
            return Ok(None);
        };

        let frame = match conn.recv_json().await {
            Ok(Some(v)) => v,
            Ok(None) => {
                let provider = self.active_provider;
                self.conn = None;
                self.state = VoiceState::Standby;
                self.activity.reset();
                let ev = RealtimeEvent::Disconnected {
                    provider,
                    reason: "closed by server".into(),
                };
                let _ = self.event_tx.send(ev.clone());
                return Ok(Some(vec![ev]));
            }
            Err(e) => return Err(e),
        };

        let events = self.handle_server_event(&frame);
        for ev in &events {
            let _ = self.event_tx.send(ev.clone());
        }
        Ok(Some(events))
    }

    pub fn handle_server_event(&mut self, event: &Value) -> Vec<RealtimeEvent> {
        if self.active_provider == VoiceProvider::Gemini {
            return self.handle_gemini_server_event(event);
        }
        let mut out = Vec::new();
        let event_type = event.get("type").and_then(Value::as_str).unwrap_or("");
        if event_type != "response.output_audio.delta" && event_type != "response.audio.delta" {
            debug!(event_type, "realtime server event");
        }
        if event_type == "error" {
            warn!(%event, "realtime server error frame");
        }
        self.last_activity_at = Instant::now();

        match event_type {
            "input_audio_buffer.speech_started" => {
                self.activity.user_speaking = true;
                self.activity.output_audio_playing = false;
                self.activity.playback_ends_at_ms = 0;
                self.state = VoiceState::Listening;
                if let Some(ring) = &self.playback_ring {
                    ring.flush();
                }
                out.push(RealtimeEvent::SpeechStarted);
            }
            "input_audio_buffer.speech_stopped" => {
                self.activity.user_speaking = false;
                out.push(RealtimeEvent::SpeechStopped);
            }
            "conversation.item.input_audio_transcription.delta"
            | "input_audio_transcription.delta" => {
                let delta = event
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let item_id = event
                    .get("item_id")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                out.push(RealtimeEvent::UserTranscriptDelta { item_id, delta });
            }
            "conversation.item.input_audio_transcription.completed"
            | "input_audio_transcription.completed" => {
                let transcript = event
                    .get("transcript")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let item_id = event
                    .get("item_id")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if !transcript.is_empty() {
                    self.record_history(OrchestratorRole::User, &transcript, None, None);
                }
                out.push(RealtimeEvent::UserTranscriptCompleted {
                    item_id,
                    transcript,
                });
            }
            "response.created" => {
                self.activity.assistant_responding = true;
                self.state = VoiceState::Speaking;
            }
            "output_audio_buffer.started" => {
                self.activity.output_audio_playing = true;
                self.state = VoiceState::Speaking;
            }
            "output_audio_buffer.stopped" | "output_audio_buffer.cleared" => {
                self.activity.output_audio_playing = false;
                if !self.activity.assistant_responding {
                    self.state = VoiceState::Listening;
                }
            }
            "response.output_audio.delta" | "response.audio.delta" => {
                if let Some(b64) = event.get("delta").and_then(Value::as_str)
                    && let Ok(pcm16_24k) = BASE64.decode(b64)
                {
                    self.activity.output_audio_playing = true;
                    self.state = VoiceState::Speaking;
                    out.push(RealtimeEvent::AssistantAudioDelta { pcm16_24k });
                }
            }
            "response.output_audio_transcript.delta"
            | "response.audio_transcript.delta"
            | "response.output_text.delta"
            | "response.text.delta" => {
                let delta = event
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                out.push(RealtimeEvent::AssistantTranscriptDelta { delta });
            }
            "response.output_audio_transcript.done"
            | "response.audio_transcript.done"
            | "response.output_text.done"
            | "response.text.done" => {
                let transcript = event
                    .get("transcript")
                    .or_else(|| event.get("text"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if !transcript.is_empty() {
                    self.record_history(OrchestratorRole::Assistant, &transcript, None, None);
                }
                out.push(RealtimeEvent::AssistantTranscriptCompleted { transcript });
            }
            "response.function_call_arguments.done" => {
                let call_id = event
                    .get("call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let name = event
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let arguments = match event.get("arguments") {
                    Some(Value::String(s)) => {
                        serde_json::from_str(s).unwrap_or_else(|_| json!({}))
                    }
                    Some(other) => other.clone(),
                    None => json!({}),
                };
                self.activity.in_flight_tool_calls += 1;
                out.push(RealtimeEvent::ToolCallRequested {
                    call_id,
                    name,
                    arguments,
                });
            }
            "response.done" => {
                self.activity.assistant_responding = false;
                self.state = VoiceState::Listening;
                let response = event.get("response");
                let response_id = response
                    .and_then(|r| r.get("id"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let has_function_call = response
                    .and_then(|r| r.get("output"))
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .any(|item| item.get("type").and_then(Value::as_str) == Some("function_call"))
                    })
                    .unwrap_or(false);
                if !has_function_call {
                    out.push(RealtimeEvent::TurnBoundary {
                        provider: self.active_provider,
                        response_id,
                    });
                }
            }
            "error" => {
                let message = event
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown realtime error")
                    .to_string();
                out.push(RealtimeEvent::Error { message });
            }
            _ => {}
        }

        out
    }

    fn flush_gemini_user_transcript(&mut self, out: &mut Vec<RealtimeEvent>) {
        let transcript = self.gemini_user_transcript_buf.trim().to_string();
        self.gemini_user_transcript_buf.clear();
        if !transcript.is_empty() {
            self.record_history(OrchestratorRole::User, &transcript, None, None);
            out.push(RealtimeEvent::UserTranscriptCompleted {
                item_id: None,
                transcript,
            });
        }
    }

    fn flush_gemini_assistant_transcript(&mut self, out: &mut Vec<RealtimeEvent>) {
        let transcript = self.gemini_assistant_transcript_buf.trim().to_string();
        self.gemini_assistant_transcript_buf.clear();
        if !transcript.is_empty() {
            self.record_history(OrchestratorRole::Assistant, &transcript, None, None);
            out.push(RealtimeEvent::AssistantTranscriptCompleted { transcript });
        }
    }

    fn handle_gemini_server_event(&mut self, event: &Value) -> Vec<RealtimeEvent> {
        let mut out = Vec::new();
        self.last_activity_at = Instant::now();

        if let Some(go_away) = event.get("goAway") {
            warn!(%go_away, "gemini live server sent goAway");
        }

        if let Some(va) = event.get("voiceActivity") {
            match va.get("type").and_then(Value::as_str).unwrap_or("") {
                "ACTIVITY_START" => {
                    self.activity.user_speaking = true;
                    self.activity.output_audio_playing = false;
                    self.activity.playback_ends_at_ms = 0;
                    self.state = VoiceState::Listening;
                    if let Some(ring) = &self.playback_ring {
                        ring.flush();
                    }
                    out.push(RealtimeEvent::SpeechStarted);
                }
                "ACTIVITY_END" => {
                    self.activity.user_speaking = false;
                    out.push(RealtimeEvent::SpeechStopped);
                }
                _ => {}
            }
        }

        if let Some(sc) = event.get("serverContent") {
            if let Some(text) = sc
                .get("inputTranscription")
                .and_then(|t| t.get("text"))
                .and_then(Value::as_str)
                && !text.is_empty()
            {
                self.gemini_user_transcript_buf.push_str(text);
                out.push(RealtimeEvent::UserTranscriptDelta {
                    item_id: None,
                    delta: text.to_string(),
                });
            }

            if sc.get("interrupted").and_then(Value::as_bool) == Some(true) {
                self.activity.output_audio_playing = false;
                self.activity.assistant_responding = false;
                self.activity.playback_ends_at_ms = 0;
                self.state = VoiceState::Listening;
                if let Some(ring) = &self.playback_ring {
                    ring.flush();
                }
                self.flush_gemini_assistant_transcript(&mut out);
                out.push(RealtimeEvent::SpeechStarted);
            }

            if let Some(parts) = sc
                .get("modelTurn")
                .and_then(|mt| mt.get("parts"))
                .and_then(Value::as_array)
            {
                self.flush_gemini_user_transcript(&mut out);
                for part in parts {
                    if let Some(inline) = part.get("inlineData") {
                        let is_pcm = inline
                            .get("mimeType")
                            .and_then(Value::as_str)
                            .is_none_or(|m| m.starts_with("audio/pcm"));
                        if is_pcm
                            && let Some(b64) = inline.get("data").and_then(Value::as_str)
                            && let Ok(pcm16_24k) = BASE64.decode(b64)
                        {
                            self.activity.assistant_responding = true;
                            self.activity.output_audio_playing = true;
                            self.state = VoiceState::Speaking;
                            out.push(RealtimeEvent::AssistantAudioDelta { pcm16_24k });
                        }
                    }
                }
            }

            if let Some(text) = sc
                .get("outputTranscription")
                .and_then(|t| t.get("text"))
                .and_then(Value::as_str)
                && !text.is_empty()
            {
                self.gemini_assistant_transcript_buf.push_str(text);
                out.push(RealtimeEvent::AssistantTranscriptDelta {
                    delta: text.to_string(),
                });
            }

            if sc.get("turnComplete").and_then(Value::as_bool) == Some(true) {
                self.flush_gemini_user_transcript(&mut out);
                self.flush_gemini_assistant_transcript(&mut out);
                let in_progress = sc.get("interactionStatus").and_then(Value::as_str)
                    == Some("IN_PROGRESS");
                if !in_progress {
                    self.activity.assistant_responding = false;
                    self.activity.output_audio_playing = false;
                    self.state = VoiceState::Listening;
                    if self.activity.in_flight_tool_calls == 0 {
                        out.push(RealtimeEvent::TurnBoundary {
                            provider: self.active_provider,
                            response_id: None,
                        });
                    }
                }
            }
        }

        if let Some(calls) = event
            .get("toolCall")
            .and_then(|tc| tc.get("functionCalls"))
            .and_then(Value::as_array)
        {
            self.flush_gemini_user_transcript(&mut out);
            for fc in calls {
                let call_id = fc
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let name = fc
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let arguments = fc.get("args").cloned().unwrap_or_else(|| json!({}));
                self.activity.in_flight_tool_calls += 1;
                out.push(RealtimeEvent::ToolCallRequested {
                    call_id,
                    name,
                    arguments,
                });
            }
        }

        if let Some(ids) = event
            .get("toolCallCancellation")
            .and_then(|tc| tc.get("ids"))
            .and_then(Value::as_array)
        {
            self.activity.in_flight_tool_calls =
                self.activity.in_flight_tool_calls.saturating_sub(ids.len());
        }

        out
    }

    pub fn idle_sleep_timeout(&self) -> Duration {
        Duration::from_millis(self.idle_sleep_ms)
    }

    fn record_history(
        &self,
        role: OrchestratorRole,
        text: &str,
        tool_name: Option<&str>,
        tool_ok: Option<bool>,
    ) {
        let Some(store) = &self.store else {
            return;
        };
        let now = chrono::Utc::now().to_rfc3339();
        let msg = OrchestratorMessage {
            id: Uuid::new_v4().to_string(),
            role,
            text: text.to_string(),
            tool_name: tool_name.map(str::to_string),
            tool_ok,
            provider: Some(self.active_provider),
            created_at: now.clone(),
            updated_at: now,
        };
        let _ = store.append_orchestrator_message(&msg);
    }
}
