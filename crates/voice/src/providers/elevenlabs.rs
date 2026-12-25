use std::collections::VecDeque;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use http::header::HeaderValue;
use hypersession_core::{ToolSpec, VoiceProvider};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tracing::{debug, info, warn};

use crate::audio::REALTIME_SAMPLE_RATE;
use crate::model::{ModelEvent, RealtimeModel, RealtimeSession, SessionConfig, SessionUpdateSupport};
use crate::providers::{WsJsonStream, parse_client_secret_response};
use crate::realtime::{ClientSecret, ProviderEndpointConfig, VoiceError};

pub const ELEVENLABS_ADAPTER_TOOL_TIMEOUT_SECS: u64 = 60;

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
            "instructions": session_cfg.instructions,
            "output_modalities": ["audio"],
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

/// Builds the ElevenLabs Realtime `session.update` WebSocket event.
pub fn build_elevenlabs_session_update_event(
    cfg: &ProviderEndpointConfig,
    session_cfg: &SessionConfig,
) -> Value {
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
            "instructions": session_cfg.instructions,
            "output_modalities": ["audio"],
            "audio": {
                "input": input,
                "output": {
                    "format": { "type": "audio/pcm", "rate": REALTIME_SAMPLE_RATE },
                    "voice": cfg.voice
                }
            },
            "tools": serialize_elevenlabs_tools(&session_cfg.tools),
            "tool_choice": "auto"
        }
    })
}

/// Isolated `RealtimeModel` adapter for ElevenLabs Realtime API.
pub struct ElevenLabsRealtimeModel {
    http: reqwest::Client,
    cfg: std::sync::RwLock<ProviderEndpointConfig>,
}

impl ElevenLabsRealtimeModel {
    pub fn new(mut cfg: ProviderEndpointConfig) -> Self {
        cfg.provider = VoiceProvider::Elevenlabs;
        Self {
            http: reqwest::Client::new(),
            cfg: std::sync::RwLock::new(cfg),
        }
    }

    pub fn with_http_client(mut self, http: reqwest::Client) -> Self {
        self.http = http;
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
        let update = build_elevenlabs_session_update_event(&cfg, config);
        ws.send_json(&update).await?;
        info!(provider = "elevenlabs", "ElevenLabs Realtime WebSocket connected; session.update sent");

        let mut pending = VecDeque::new();
        pending.push_back(ModelEvent::Connected {
            provider: VoiceProvider::Elevenlabs,
            resumed,
        });

        Ok(Box::new(ElevenLabsRealtimeSession {
            cfg,
            ws: Some(ws),
            pending,
        }))
    }
}

/// Active ElevenLabs Realtime session emitting normalized `ModelEvent`s.
pub struct ElevenLabsRealtimeSession {
    cfg: ProviderEndpointConfig,
    ws: Option<WsJsonStream>,
    pending: VecDeque<ModelEvent>,
}

impl ElevenLabsRealtimeSession {
    fn normalize_event(event: &Value) -> Vec<ModelEvent> {
        let mut out = Vec::new();
        let event_type = event.get("type").and_then(Value::as_str).unwrap_or("");
        if event_type != "response.output_audio.delta" && event_type != "response.audio.delta" {
            debug!(provider = "elevenlabs", event_type, "realtime server event");
        }
        if event_type == "error" {
            warn!(provider = "elevenlabs", %event, "realtime server error frame");
        }

        match event_type {
            "input_audio_buffer.speech_started" => out.push(ModelEvent::SpeechStarted),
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
            "response.created" => out.push(ModelEvent::AssistantResponseStarted),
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
                out.push(ModelEvent::AssistantTranscriptDelta { delta });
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
                out.push(ModelEvent::AssistantTranscriptCompleted { transcript });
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
                let response = event.get("response");
                if let Some(usage) = response.and_then(|r| r.get("usage")) {
                    let prompt_tokens = usage
                        .get("input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let response_tokens = usage
                        .get("output_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let total_tokens = usage
                        .get("total_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(prompt_tokens.saturating_add(response_tokens));
                    let used_tokens = total_tokens.max(prompt_tokens.saturating_add(response_tokens));
                    out.push(ModelEvent::UsageUpdated {
                        used_tokens,
                        limit_tokens: None,
                        prompt_tokens,
                        response_tokens,
                        total_tokens,
                    });
                }
                let response_id = response
                    .and_then(|r| r.get("id"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let has_function_call = response
                    .and_then(|r| r.get("output"))
                    .and_then(Value::as_array)
                    .is_some_and(|items| {
                        items.iter().any(|item| {
                            item.get("type").and_then(Value::as_str) == Some("function_call")
                        })
                    });
                if !has_function_call {
                    out.push(ModelEvent::TurnBoundary {
                        provider: VoiceProvider::Elevenlabs,
                        response_id,
                    });
                }
            }
            "error" => {
                let message = event
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown ElevenLabs realtime error")
                    .to_string();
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
        let update = build_elevenlabs_session_update_event(&self.cfg, config);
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
                Some(frame) => {
                    for ev in Self::normalize_event(&frame) {
                        self.pending.push_back(ev);
                    }
                }
                None => {
                    self.ws = None;
                    return Ok(Some(ModelEvent::Disconnected {
                        provider: VoiceProvider::Elevenlabs,
                        reason: "closed by server".into(),
                    }));
                }
            }
        }
    }

    async fn close(&mut self) -> Result<(), VoiceError> {
        if let Some(mut ws) = self.ws.take() {
            let _ = ws.close().await;
        }
        Ok(())
    }
}
