use std::collections::VecDeque;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use http::header::HeaderValue;
use hypersession_core::config::{
    DEFAULT_ELEVENLABS_TURN_EAGERNESS, normalize_elevenlabs_turn_eagerness,
};
use hypersession_core::{ToolSpec, VoiceProvider};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tracing::{debug, info, warn};

use crate::audio::REALTIME_SAMPLE_RATE;
use crate::model::{ModelEvent, RealtimeModel, RealtimeSession, SessionConfig, SessionUpdateSupport};
use crate::providers::{
    WsCloseInfo, WsIncoming, WsJsonStream, json_u64, parse_client_secret_response,
};
use crate::realtime::{ClientSecret, ProviderEndpointConfig, VoiceError};

pub const ELEVENLABS_ADAPTER_TOOL_TIMEOUT_SECS: u64 = 60;
/// Maximum session wall-clock duration supported by ElevenLabs Realtime (2 hours).
pub const ELEVENLABS_MAX_DURATION_SECONDS: u64 = 7_200;
const ELEVENLABS_SETUP_TIMEOUT: Duration = Duration::from_secs(15);

/// Structured token usage breakdown parsed from ElevenLabs Realtime `response.done` `usage` objects.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ElevenLabsUsageMetadata {
    pub input_tokens: u64,
    pub input_text_tokens: u64,
    pub input_audio_tokens: u64,
    pub input_cached_tokens: u64,
    pub output_tokens: u64,
    pub output_text_tokens: u64,
    pub output_audio_tokens: u64,
    pub total_tokens: u64,
}

impl ElevenLabsUsageMetadata {
    /// Adds another turn's token counts into this cumulative accumulator.
    pub fn add(&mut self, other: &Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.input_text_tokens = self.input_text_tokens.saturating_add(other.input_text_tokens);
        self.input_audio_tokens = self
            .input_audio_tokens
            .saturating_add(other.input_audio_tokens);
        self.input_cached_tokens = self
            .input_cached_tokens
            .saturating_add(other.input_cached_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.output_text_tokens = self
            .output_text_tokens
            .saturating_add(other.output_text_tokens);
        self.output_audio_tokens = self
            .output_audio_tokens
            .saturating_add(other.output_audio_tokens);
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);
    }
}

/// Parses an ElevenLabs Realtime `response.usage` JSON object into `ElevenLabsUsageMetadata`.
pub fn parse_elevenlabs_usage_metadata(usage: &Value) -> ElevenLabsUsageMetadata {
    let input_tokens = json_u64(usage, "input_tokens");
    let output_tokens = json_u64(usage, "output_tokens");
    let raw_total = json_u64(usage, "total_tokens");
    let total_tokens = if raw_total > 0 {
        raw_total
    } else {
        input_tokens.saturating_add(output_tokens)
    };
    let in_details = usage.get("input_token_details");
    let out_details = usage.get("output_token_details");
    ElevenLabsUsageMetadata {
        input_tokens,
        input_text_tokens: in_details.map_or(0, |d| json_u64(d, "text_tokens")),
        input_audio_tokens: in_details.map_or(0, |d| json_u64(d, "audio_tokens")),
        input_cached_tokens: in_details.map_or(0, |d| json_u64(d, "cached_tokens")),
        output_tokens,
        output_text_tokens: out_details.map_or(0, |d| json_u64(d, "text_tokens")),
        output_audio_tokens: out_details.map_or(0, |d| json_u64(d, "audio_tokens")),
        total_tokens,
    }
}

fn effective_turn_eagerness(cfg: &ProviderEndpointConfig) -> &'static str {
    normalize_elevenlabs_turn_eagerness(&cfg.elevenlabs_turn_eagerness)
        .unwrap_or(DEFAULT_ELEVENLABS_TURN_EAGERNESS)
}

/// Serializes provider-neutral `ToolSpec` definitions into ElevenLabs Realtime schemas,
/// adding `response_timeout_secs: 60` per tool.
pub fn serialize_elevenlabs_tools(tools: &[ToolSpec]) -> Vec<Value> {
    tools
        .iter()
        .map(|tool| {
            json!({
                "type": "function",
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.parameters,
                "response_timeout_secs": ELEVENLABS_ADAPTER_TOOL_TIMEOUT_SECS,
            })
        })
        .collect()
}

/// Builds the ElevenLabs `POST /v1/convai/realtime/client_secrets` request payload.
pub fn build_elevenlabs_client_secret_payload(
    cfg: &ProviderEndpointConfig,
    session_cfg: &SessionConfig,
) -> Value {
    let mut input = json!({
        "format": { "type": "audio/pcm", "rate": REALTIME_SAMPLE_RATE },
        "turn_detection": {
            "type": "semantic_vad",
            "eagerness": effective_turn_eagerness(cfg),
            "create_response": true,
            "interrupt_response": true
        }
    });
    if let Some(lang) = cfg
        .language
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        input["transcription"] = json!({ "language": lang });
    }
    json!({
        "session": {
            "type": "realtime",
            "model": cfg.model,
            "instructions": session_cfg.instructions,
            "output_modalities": ["audio"],
            "max_duration_seconds": ELEVENLABS_MAX_DURATION_SECONDS,
            "audio": {
                "input": input,
                "output": {
                    "format": { "type": "audio/pcm" },
                    "voice": cfg.voice
                }
            },
            "tools": serialize_elevenlabs_tools(&session_cfg.tools),
            "tool_choice": "auto"
        },
        "expires_after": { "anchor": "created_at", "seconds": 600 }
    })
}

/// Builds a minimal mid-session `session.update` WebSocket event updating only
/// mutable fields (`instructions`, `tools`, `tool_choice`).
pub fn build_elevenlabs_mid_session_update_event(session_cfg: &SessionConfig) -> Value {
    json!({
        "type": "session.update",
        "session": {
            "type": "realtime",
            "instructions": session_cfg.instructions,
            "tools": serialize_elevenlabs_tools(&session_cfg.tools),
            "tool_choice": "auto"
        }
    })
}

fn extract_elevenlabs_error_parts(err: &Value) -> (Option<&str>, Option<&str>, &str) {
    let err_type = err
        .get("type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let code = err
        .get("code")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let message = err
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown ElevenLabs realtime error");
    (err_type, code, message)
}

fn format_elevenlabs_error_parts(
    err_type: Option<&str>,
    code: Option<&str>,
    message: &str,
) -> String {
    match (err_type, code) {
        (Some(t), Some(c)) if t != c => format!("[{t}/{c}] {message}"),
        (Some(t), _) => format!("[{t}] {message}"),
        (None, Some(c)) => format!("[{c}] {message}"),
        (None, None) => message.to_string(),
    }
}

fn format_elevenlabs_error_obj(err: &Value) -> String {
    let (err_type, code, message) = extract_elevenlabs_error_parts(err);
    format_elevenlabs_error_parts(err_type, code, message)
}

fn format_elevenlabs_error(event: &Value) -> (Option<&str>, Option<&str>, String) {
    match event.get("error").filter(|v| v.is_object()) {
        Some(err) => {
            let (err_type, code, message) = extract_elevenlabs_error_parts(err);
            (
                err_type,
                code,
                format_elevenlabs_error_parts(err_type, code, message),
            )
        }
        None => (None, None, "unknown ElevenLabs realtime error".to_string()),
    }
}

fn format_elevenlabs_status_details(details: Option<&Value>) -> String {
    let Some(details) = details else {
        return "unknown failure".to_string();
    };
    if let Some(err) = details.get("error").filter(|v| v.is_object()) {
        return format_elevenlabs_error_obj(err);
    }
    if let Some(err_str) = details
        .get("error")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return err_str.to_string();
    }
    if let Some(reason) = details
        .get("reason")
        .or_else(|| details.get("message"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return reason.to_string();
    }
    "unknown failure".to_string()
}

/// Isolated `RealtimeModel` adapter for ElevenLabs Realtime API.
pub struct ElevenLabsRealtimeModel {
    http: reqwest::Client,
    cfg: std::sync::RwLock<ProviderEndpointConfig>,
    setup_timeout: Duration,
}

impl ElevenLabsRealtimeModel {
    pub fn new(mut cfg: ProviderEndpointConfig) -> Self {
        cfg.provider = VoiceProvider::Elevenlabs;
        Self {
            http: reqwest::Client::new(),
            cfg: std::sync::RwLock::new(cfg),
            setup_timeout: ELEVENLABS_SETUP_TIMEOUT,
        }
    }

    pub fn with_http_client(mut self, http: reqwest::Client) -> Self {
        self.http = http;
        self
    }

    pub fn with_setup_timeout(mut self, timeout: Duration) -> Self {
        self.setup_timeout = timeout;
        self
    }

    fn snapshot_cfg(&self) -> ProviderEndpointConfig {
        self.cfg
            .read()
            .expect("elevenlabs provider config lock poisoned")
            .clone()
    }

    async fn mint_client_secret(
        &self,
        cfg: &ProviderEndpointConfig,
        session_cfg: &SessionConfig,
    ) -> Result<ClientSecret, VoiceError> {
        let api_key = cfg
            .api_key
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or(VoiceError::MissingApiKey(VoiceProvider::Elevenlabs.as_str()))?;
        let url = cfg.client_secrets_url();
        let body = build_elevenlabs_client_secret_payload(cfg, session_cfg);
        let resp = self
            .http
            .post(&url)
            .header("xi-api-key", api_key)
            .json(&body)
            .send()
            .await?;
        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            return Err(VoiceError::ClientSecretHttp {
                status: status.as_u16(),
                body: text,
            });
        }
        parse_client_secret_response(&text)
    }
}

#[async_trait]
impl RealtimeModel for ElevenLabsRealtimeModel {
    fn provider(&self) -> VoiceProvider {
        VoiceProvider::Elevenlabs
    }

    fn has_api_key(&self) -> bool {
        self.snapshot_cfg()
            .api_key
            .as_deref()
            .is_some_and(|s| !s.is_empty())
    }

    fn update_support(&self) -> SessionUpdateSupport {
        SessionUpdateSupport::InPlace
    }

    fn apply_settings_entries(
        &self,
        entries: &std::collections::HashMap<String, Option<String>>,
    ) {
        self.cfg
            .write()
            .expect("elevenlabs provider config lock poisoned")
            .apply_settings_entries(entries);
    }

    async fn connect(
        &self,
        config: &SessionConfig,
        resumed: bool,
    ) -> Result<Box<dyn RealtimeSession>, VoiceError> {
        let cfg = self.snapshot_cfg();
        let token = self.mint_client_secret(&cfg, config).await?.value;
        let ws_url = cfg.websocket_url();
        let mut request = ws_url
            .as_str()
            .into_client_request()
            .map_err(|e| VoiceError::InvalidUrl(ws_url.clone(), e.to_string()))?;
        let subproto = format!("realtime, openai-insecure-api-key.{token}");
        let val = HeaderValue::from_str(&subproto)
            .map_err(|e| VoiceError::WebSocket(format!("invalid subprotocol header: {e}")))?;
        request.headers_mut().insert("Sec-WebSocket-Protocol", val);

        info!(provider = "elevenlabs", ws_url = %ws_url, "connecting ElevenLabs Realtime WebSocket");
        let mut ws = WsJsonStream::connect(request).await?;

        let setup_res = tokio::time::timeout(self.setup_timeout, async {
            loop {
                match ws.recv_json().await? {
                    WsIncoming::Json(frame) => {
                        let event_type = frame.get("type").and_then(Value::as_str).unwrap_or("");
                        if event_type == "session.created" {
                            return Ok(());
                        }
                        if event_type == "error" {
                            let (err_type, err_code, message) = format_elevenlabs_error(&frame);
                            warn!(
                                provider = "elevenlabs",
                                error_code = err_code.unwrap_or(""),
                                error_type = err_type.unwrap_or(""),
                                %frame,
                                "realtime error frame before session.created"
                            );
                            return Err(VoiceError::Protocol(format!(
                                "ElevenLabs Realtime handshake error: {message}"
                            )));
                        }
                        debug!(
                            provider = "elevenlabs",
                            event_type,
                            "ignoring pre-session.created frame"
                        );
                    }
                    WsIncoming::Closed(close) => {
                        return Err(VoiceError::WebSocket(format!(
                            "ElevenLabs Realtime closed before session.created: {}",
                            WsCloseInfo::format_reason(close.as_ref())
                        )));
                    }
                }
            }
        })
        .await
        .map_err(|_| {
            VoiceError::Protocol("timed out waiting for ElevenLabs session.created".into())
        })?;
        setup_res?;
        info!(
            provider = "elevenlabs",
            "ElevenLabs Realtime WebSocket connected; session.created received"
        );

        let mut pending = VecDeque::new();
        pending.push_back(ModelEvent::Connected {
            provider: VoiceProvider::Elevenlabs,
            resumed,
        });

        Ok(Box::new(ElevenLabsRealtimeSession {
            ws: Some(ws),
            pending,
            assistant_transcript_buf: String::new(),
            assistant_transcript_flushed_on_barge_in: false,
            cumulative_usage: ElevenLabsUsageMetadata::default(),
            usage_turns: 0,
            usage_summary_logged: false,
        }))
    }
}

/// Active ElevenLabs Realtime session emitting normalized `ModelEvent`s.
pub struct ElevenLabsRealtimeSession {
    ws: Option<WsJsonStream>,
    pending: VecDeque<ModelEvent>,
    assistant_transcript_buf: String,
    assistant_transcript_flushed_on_barge_in: bool,
    cumulative_usage: ElevenLabsUsageMetadata,
    usage_turns: u64,
    usage_summary_logged: bool,
}

impl ElevenLabsRealtimeSession {
    fn log_usage_summary(&mut self, reason: &str) {
        if self.usage_summary_logged || self.usage_turns == 0 {
            return;
        }
        self.usage_summary_logged = true;
        let total = &self.cumulative_usage;
        info!(
            provider = "elevenlabs",
            reason,
            turns = self.usage_turns,
            input_tokens = total.input_tokens,
            input_text_tokens = total.input_text_tokens,
            input_audio_tokens = total.input_audio_tokens,
            input_cached_tokens = total.input_cached_tokens,
            output_tokens = total.output_tokens,
            output_text_tokens = total.output_text_tokens,
            output_audio_tokens = total.output_audio_tokens,
            total_tokens = total.total_tokens,
            "elevenlabs realtime session usage summary"
        );
    }

    fn flush_assistant_transcript(&mut self, out: &mut Vec<ModelEvent>) -> bool {
        let transcript = self.assistant_transcript_buf.trim().to_string();
        self.assistant_transcript_buf.clear();
        if !transcript.is_empty() {
            out.push(ModelEvent::AssistantTranscriptCompleted { transcript });
            true
        } else {
            false
        }
    }

    fn normalize_event(&mut self, event: &Value) -> Vec<ModelEvent> {
        let mut out = Vec::new();
        let event_type = event.get("type").and_then(Value::as_str).unwrap_or("");
        if event_type != "response.output_audio.delta" && event_type != "response.audio.delta" {
            debug!(provider = "elevenlabs", event_type, "realtime server event");
        }

        match event_type {
            "input_audio_buffer.speech_started" => {
                if self.flush_assistant_transcript(&mut out) {
                    self.assistant_transcript_flushed_on_barge_in = true;
                }
                out.push(ModelEvent::SpeechStarted);
            }
            "input_audio_buffer.speech_stopped" => out.push(ModelEvent::SpeechStopped),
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
                out.push(ModelEvent::UserTranscriptDelta { item_id, delta });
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
                out.push(ModelEvent::UserTranscriptCompleted {
                    item_id,
                    transcript,
                });
            }
            "response.created" => {
                self.assistant_transcript_flushed_on_barge_in = false;
                out.push(ModelEvent::AssistantResponseStarted);
            }
            "output_audio_buffer.started" => out.push(ModelEvent::AssistantAudioBufferStarted),
            "output_audio_buffer.stopped" | "output_audio_buffer.cleared" => {
                out.push(ModelEvent::AssistantAudioBufferStopped);
            }
            "response.output_audio.delta" | "response.audio.delta" => {
                if let Some(b64) = event.get("delta").and_then(Value::as_str)
                    && let Ok(pcm16_24k) = BASE64.decode(b64)
                {
                    out.push(ModelEvent::AssistantAudioDelta { pcm16_24k });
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
                if !delta.is_empty() {
                    self.assistant_transcript_buf.push_str(&delta);
                }
                out.push(ModelEvent::AssistantTranscriptDelta { delta });
            }
            "response.output_audio_transcript.done"
            | "response.audio_transcript.done"
            | "response.output_text.done"
            | "response.text.done" => {
                if self.assistant_transcript_flushed_on_barge_in {
                    self.assistant_transcript_buf.clear();
                } else {
                    let raw = event
                        .get("transcript")
                        .or_else(|| event.get("text"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let transcript = if raw.trim().is_empty()
                        && !self.assistant_transcript_buf.trim().is_empty()
                    {
                        self.assistant_transcript_buf.trim().to_string()
                    } else {
                        raw.to_string()
                    };
                    self.assistant_transcript_buf.clear();
                    out.push(ModelEvent::AssistantTranscriptCompleted { transcript });
                }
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
                    Some(Value::String(s)) => serde_json::from_str(s).unwrap_or_else(|_| json!({})),
                    Some(other) => other.clone(),
                    None => json!({}),
                };
                out.push(ModelEvent::ToolCallRequested {
                    call_id,
                    name,
                    arguments,
                });
            }
            "response.done" => {
                self.flush_assistant_transcript(&mut out);
                self.assistant_transcript_flushed_on_barge_in = false;
                let response = event.get("response");
                if let Some(usage) = response
                    .and_then(|r| r.get("usage"))
                    .filter(|u| u.is_object())
                {
                    let parsed = parse_elevenlabs_usage_metadata(usage);
                    if parsed.input_tokens > 0
                        || parsed.output_tokens > 0
                        || parsed.total_tokens > 0
                    {
                        self.cumulative_usage.add(&parsed);
                        self.usage_turns = self.usage_turns.saturating_add(1);
                        let total = &self.cumulative_usage;
                        info!(
                            provider = "elevenlabs",
                            turn = self.usage_turns,
                            input_tokens = parsed.input_tokens,
                            input_text_tokens = parsed.input_text_tokens,
                            input_audio_tokens = parsed.input_audio_tokens,
                            input_cached_tokens = parsed.input_cached_tokens,
                            output_tokens = parsed.output_tokens,
                            output_text_tokens = parsed.output_text_tokens,
                            output_audio_tokens = parsed.output_audio_tokens,
                            total_tokens = parsed.total_tokens,
                            cumulative_input_tokens = total.input_tokens,
                            cumulative_input_audio_tokens = total.input_audio_tokens,
                            cumulative_input_cached_tokens = total.input_cached_tokens,
                            cumulative_output_tokens = total.output_tokens,
                            cumulative_output_audio_tokens = total.output_audio_tokens,
                            cumulative_total_tokens = total.total_tokens,
                            "elevenlabs realtime turn usage"
                        );
                        let used_tokens = if parsed.input_tokens > 0 || parsed.output_tokens > 0 {
                            parsed.input_tokens.saturating_add(parsed.output_tokens)
                        } else {
                            parsed.total_tokens
                        };
                        out.push(ModelEvent::UsageUpdated {
                            used_tokens,
                            limit_tokens: None,
                            prompt_tokens: parsed.input_tokens,
                            response_tokens: parsed.output_tokens,
                            total_tokens: parsed.total_tokens,
                        });
                    }
                }
                let response_id = response
                    .and_then(|r| r.get("id"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let status = response.and_then(|r| r.get("status")).and_then(Value::as_str);
                if status == Some("failed") {
                    let detail = format_elevenlabs_status_details(
                        response.and_then(|r| r.get("status_details")),
                    );
                    warn!(
                        provider = "elevenlabs",
                        response_id = response_id.as_deref().unwrap_or(""),
                        detail = %detail,
                        "elevenlabs realtime response failed"
                    );
                    out.push(ModelEvent::Error {
                        message: format!("response failed: {detail}"),
                    });
                }
                let has_function_call = response
                    .and_then(|r| r.get("output"))
                    .and_then(Value::as_array)
                    .is_some_and(|items| {
                        items.iter().any(|item| {
                            item.get("type").and_then(Value::as_str) == Some("function_call")
                        })
                    });
                if !has_function_call && status != Some("failed") {
                    out.push(ModelEvent::TurnBoundary {
                        provider: VoiceProvider::Elevenlabs,
                        response_id,
                    });
                }
            }
            "error" => {
                let (err_type, err_code, message) = format_elevenlabs_error(event);
                warn!(
                    provider = "elevenlabs",
                    error_code = err_code.unwrap_or(""),
                    error_type = err_type.unwrap_or(""),
                    %event,
                    "realtime server error frame"
                );
                out.push(ModelEvent::Error { message });
            }
            _ => {}
        }

        out
    }
}

#[async_trait]
impl RealtimeSession for ElevenLabsRealtimeSession {
    fn provider(&self) -> VoiceProvider {
        VoiceProvider::Elevenlabs
    }

    fn update_support(&self) -> SessionUpdateSupport {
        SessionUpdateSupport::InPlace
    }

    async fn send_audio_pcm16(&mut self, pcm16_le: &[u8]) -> Result<(), VoiceError> {
        let ws = self.ws.as_mut().ok_or(VoiceError::NotConnected)?;
        ws.send_json(&json!({
            "type": "input_audio_buffer.append",
            "audio": BASE64.encode(pcm16_le),
        }))
        .await
    }

    async fn send_silent_context(&mut self, text: &str) -> Result<(), VoiceError> {
        let ws = self.ws.as_mut().ok_or(VoiceError::NotConnected)?;
        ws.send_json(&json!({
            "type": "conversation.item.create",
            "item": {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": text }]
            }
        }))
        .await
    }

    async fn send_user_text_and_respond(&mut self, text: &str) -> Result<(), VoiceError> {
        self.send_silent_context(text).await?;
        let ws = self.ws.as_mut().ok_or(VoiceError::NotConnected)?;
        ws.send_json(&json!({ "type": "response.create" })).await
    }

    async fn send_tool_output(
        &mut self,
        call_id: &str,
        _tool_name: &str,
        output: &Value,
    ) -> Result<(), VoiceError> {
        let ws = self.ws.as_mut().ok_or(VoiceError::NotConnected)?;
        let output_str = match output {
            Value::String(s) => s.clone(),
            other => serde_json::to_string(other)?,
        };
        ws.send_json(&json!({
            "type": "conversation.item.create",
            "item": {
                "type": "function_call_output",
                "call_id": call_id,
                "output": output_str
            }
        }))
        .await?;
        ws.send_json(&json!({ "type": "response.create" })).await
    }

    async fn update_session(&mut self, config: &SessionConfig) -> Result<(), VoiceError> {
        let ws = self.ws.as_mut().ok_or(VoiceError::NotConnected)?;
        let update = build_elevenlabs_mid_session_update_event(config);
        ws.send_json(&update).await
    }

    async fn update_tools(&mut self, tools: &[ToolSpec]) -> Result<(), VoiceError> {
        let ws = self.ws.as_mut().ok_or(VoiceError::NotConnected)?;
        ws.send_json(&json!({
            "type": "session.update",
            "session": {
                "type": "realtime",
                "tools": serialize_elevenlabs_tools(tools),
                "tool_choice": "auto"
            }
        }))
        .await
    }

    async fn next_event(&mut self) -> Result<Option<ModelEvent>, VoiceError> {
        loop {
            if let Some(ev) = self.pending.pop_front() {
                return Ok(Some(ev));
            }
            let Some(ws) = self.ws.as_mut() else {
                return Ok(None);
            };
            match ws.recv_json().await? {
                WsIncoming::Json(frame) => {
                    for ev in self.normalize_event(&frame) {
                        self.pending.push_back(ev);
                    }
                }
                WsIncoming::Closed(close) => {
                    self.ws = None;
                    self.log_usage_summary("disconnected");
                    return Ok(Some(ModelEvent::Disconnected {
                        provider: VoiceProvider::Elevenlabs,
                        reason: WsCloseInfo::format_reason(close.as_ref()),
                    }));
                }
            }
        }
    }

    async fn close(&mut self) -> Result<(), VoiceError> {
        if let Some(mut ws) = self.ws.take() {
            let _ = ws.close().await;
            self.log_usage_summary("closed");
        }
        Ok(())
    }
}
