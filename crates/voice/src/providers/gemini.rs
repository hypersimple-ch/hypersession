use std::collections::VecDeque;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use hypersession_core::{ToolSpec, VoiceProvider};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tracing::{debug, info, warn};

use crate::audio::REALTIME_SAMPLE_RATE;
use crate::model::{ModelEvent, RealtimeModel, RealtimeSession, SessionConfig, SessionUpdateSupport};
use crate::providers::WsJsonStream;
use crate::realtime::{ProviderEndpointConfig, VoiceError};

const GEMINI_SETUP_TIMEOUT: Duration = Duration::from_secs(15);

/// Serializes provider-neutral `ToolSpec` definitions into Gemini Live
/// `[{ "functionDeclarations": [...] }]`, omitting empty `properties`/`required`.
pub fn serialize_gemini_tools(tools: &[ToolSpec]) -> Vec<Value> {
    if tools.is_empty() {
        return Vec::new();
    }
    let declarations: Vec<Value> = tools
        .iter()
        .map(|tool| {
            let mut decl = serde_json::Map::new();
            decl.insert("name".to_string(), json!(tool.name));
            decl.insert("description".to_string(), json!(tool.description));
            if let Some(params) = tool.parameters.as_object() {
                let has_props = params
                    .get("properties")
                    .and_then(Value::as_object)
                    .is_some_and(|p| !p.is_empty());
                if has_props {
                    let mut cleaned = params.clone();
                    if cleaned
                        .get("required")
                        .and_then(Value::as_array)
                        .is_some_and(Vec::is_empty)
                    {
                        cleaned.remove("required");
                    }
                    decl.insert("parameters".to_string(), Value::Object(cleaned));
                }
            }
            Value::Object(decl)
        })
        .collect();

    vec![json!({ "functionDeclarations": declarations })]
}

/// Builds the Gemini Live `setup` handshake message.
pub fn build_gemini_setup_event(
    cfg: &ProviderEndpointConfig,
    session_cfg: &SessionConfig,
) -> Value {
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
    let input_audio_transcription = if cfg.custom_vocabulary.is_empty() {
        json!({})
    } else {
        json!({
            "customVocabulary": cfg.custom_vocabulary
        })
    };
    let mut setup = json!({
        "model": model,
        "generationConfig": gen_config,
        "systemInstruction": {
            "parts": [{ "text": session_cfg.instructions }]
        },
        "inputAudioTranscription": input_audio_transcription,
        "outputAudioTranscription": {},
        "realtimeInputConfig": {
            "activityHandling": "START_OF_ACTIVITY_INTERRUPTS"
        }
    });
    let tools = serialize_gemini_tools(&session_cfg.tools);
    if !tools.is_empty() {
        setup["tools"] = Value::Array(tools);
    }
    json!({ "setup": setup })
}

/// Isolated `RealtimeModel` adapter for Gemini Live API.
/// Reports `SessionUpdateSupport::ReconnectRequired` because Gemini binds
/// system instructions and tool declarations at WebSocket setup handshake.
pub struct GeminiLiveModel {
    cfg: std::sync::RwLock<ProviderEndpointConfig>,
}

impl GeminiLiveModel {
    pub fn new(mut cfg: ProviderEndpointConfig) -> Self {
        cfg.provider = VoiceProvider::Gemini;
        Self {
            cfg: std::sync::RwLock::new(cfg),
        }
    }

    fn snapshot_cfg(&self) -> ProviderEndpointConfig {
        self.cfg
            .read()
            .expect("gemini provider config lock poisoned")
            .clone()
    }
}

#[async_trait]
impl RealtimeModel for GeminiLiveModel {
    fn provider(&self) -> VoiceProvider {
        VoiceProvider::Gemini
    }

    fn has_api_key(&self) -> bool {
        self.snapshot_cfg()
            .api_key
            .as_deref()
            .is_some_and(|s| !s.is_empty())
    }

    fn update_support(&self) -> SessionUpdateSupport {
        SessionUpdateSupport::ReconnectRequired
    }

    fn apply_settings_entries(
        &self,
        entries: &std::collections::HashMap<String, Option<String>>,
    ) {
        self.cfg
            .write()
            .expect("gemini provider config lock poisoned")
            .apply_settings_entries(entries);
    }

    async fn connect(
        &self,
        config: &SessionConfig,
        resumed: bool,
    ) -> Result<Box<dyn RealtimeSession>, VoiceError> {
        let cfg = self.snapshot_cfg();
        let token = cfg
            .api_key
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or(VoiceError::MissingApiKey(VoiceProvider::Gemini.as_str()))?;

        let mut ws_url = cfg.websocket_url();
        if !ws_url.contains("key=") {
            let sep = if ws_url.contains('?') { '&' } else { '?' };
            ws_url = format!("{ws_url}{sep}key={token}");
        }
        let request = ws_url
            .as_str()
            .into_client_request()
            .map_err(|e| VoiceError::InvalidUrl(ws_url.clone(), e.to_string()))?;

        let redacted_url = ws_url.split("key=").next().unwrap_or(&ws_url).to_string() + "key=***";
        info!(provider = "gemini", ws_url = %redacted_url, "connecting Gemini Live WebSocket");
        let mut ws = WsJsonStream::connect(request).await?;

        let setup = build_gemini_setup_event(&cfg, config);
        ws.send_json(&setup).await?;

        let setup_res = tokio::time::timeout(GEMINI_SETUP_TIMEOUT, async {
            loop {
                match ws.recv_json().await? {
                    Some(frame) if frame.get("setupComplete").is_some() => return Ok(()),
                    Some(frame) => {
                        debug!(provider = "gemini", %frame, "ignoring pre-setupComplete frame");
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
        info!(provider = "gemini", "Gemini Live WebSocket connected; setupComplete received");

        let mut pending = VecDeque::new();
        pending.push_back(ModelEvent::Connected {
            provider: VoiceProvider::Gemini,
            resumed,
        });

        Ok(Box::new(GeminiLiveSession {
            ws: Some(ws),
            pending,
            user_transcript_buf: String::new(),
            assistant_transcript_buf: String::new(),
            in_flight_tool_calls: 0,
        }))
    }
}

/// Active Gemini Live session emitting normalized `ModelEvent`s.
pub struct GeminiLiveSession {
    ws: Option<WsJsonStream>,
    pending: VecDeque<ModelEvent>,
    user_transcript_buf: String,
    assistant_transcript_buf: String,
    in_flight_tool_calls: usize,
}

impl GeminiLiveSession {
    fn flush_user_transcript(&mut self, out: &mut Vec<ModelEvent>) {
        let transcript = self.user_transcript_buf.trim().to_string();
        self.user_transcript_buf.clear();
        if !transcript.is_empty() {
            out.push(ModelEvent::UserTranscriptCompleted {
                item_id: None,
                transcript,
            });
        }
    }

    fn flush_assistant_transcript(&mut self, out: &mut Vec<ModelEvent>) {
        let transcript = self.assistant_transcript_buf.trim().to_string();
        self.assistant_transcript_buf.clear();
        if !transcript.is_empty() {
            out.push(ModelEvent::AssistantTranscriptCompleted { transcript });
        }
    }

    fn normalize_event(&mut self, event: &Value) -> Vec<ModelEvent> {
        let mut out = Vec::new();

        if let Some(go_away) = event.get("goAway") {
            warn!(provider = "gemini", %go_away, "gemini live server sent goAway");
        }

        if let Some(va) = event.get("voiceActivity") {
            match va.get("type").and_then(Value::as_str).unwrap_or("") {
                "ACTIVITY_START" => out.push(ModelEvent::SpeechStarted),
                "ACTIVITY_END" => out.push(ModelEvent::SpeechStopped),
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
                self.user_transcript_buf.push_str(text);
                out.push(ModelEvent::UserTranscriptDelta {
                    item_id: None,
                    delta: text.to_string(),
                });
            }

            if sc.get("interrupted").and_then(Value::as_bool) == Some(true) {
                self.flush_assistant_transcript(&mut out);
                out.push(ModelEvent::SpeechStarted);
            }

            if let Some(parts) = sc
                .get("modelTurn")
                .and_then(|mt| mt.get("parts"))
                .and_then(Value::as_array)
            {
                self.flush_user_transcript(&mut out);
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
                            out.push(ModelEvent::AssistantAudioDelta { pcm16_24k });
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
                self.assistant_transcript_buf.push_str(text);
                out.push(ModelEvent::AssistantTranscriptDelta {
                    delta: text.to_string(),
                });
            }

            if sc.get("turnComplete").and_then(Value::as_bool) == Some(true) {
                self.flush_user_transcript(&mut out);
                self.flush_assistant_transcript(&mut out);
                let in_progress = sc.get("interactionStatus").and_then(Value::as_str)
                    == Some("IN_PROGRESS");
                if !in_progress && self.in_flight_tool_calls == 0 {
                    out.push(ModelEvent::TurnBoundary {
                        provider: VoiceProvider::Gemini,
                        response_id: None,
                    });
                }
            }
        }

        if let Some(calls) = event
            .get("toolCall")
            .and_then(|tc| tc.get("functionCalls"))
            .and_then(Value::as_array)
        {
            self.flush_user_transcript(&mut out);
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
                self.in_flight_tool_calls += 1;
                out.push(ModelEvent::ToolCallRequested {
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
            let cancelled: Vec<String> = ids
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
            self.in_flight_tool_calls = self.in_flight_tool_calls.saturating_sub(cancelled.len());
            out.push(ModelEvent::ToolCallCancelled { ids: cancelled });
        }

        out
    }
}

#[async_trait]
impl RealtimeSession for GeminiLiveSession {
    fn provider(&self) -> VoiceProvider {
        VoiceProvider::Gemini
    }

    fn update_support(&self) -> SessionUpdateSupport {
        SessionUpdateSupport::ReconnectRequired
    }

    async fn send_audio_pcm16(&mut self, pcm16_le: &[u8]) -> Result<(), VoiceError> {
        let ws = self.ws.as_mut().ok_or(VoiceError::NotConnected)?;
        ws.send_json(&json!({
            "realtimeInput": {
                "audio": {
                    "data": BASE64.encode(pcm16_le),
                    "mimeType": format!("audio/pcm;rate={REALTIME_SAMPLE_RATE}")
                }
            }
        }))
        .await
    }

    async fn send_silent_context(&mut self, text: &str) -> Result<(), VoiceError> {
        let ws = self.ws.as_mut().ok_or(VoiceError::NotConnected)?;
        ws.send_json(&json!({
            "clientContent": {
                "turns": [{
                    "role": "user",
                    "parts": [{ "text": text }]
                }],
                "turnComplete": false
            }
        }))
        .await
    }

    async fn send_user_text_and_respond(&mut self, text: &str) -> Result<(), VoiceError> {
        let ws = self.ws.as_mut().ok_or(VoiceError::NotConnected)?;
        ws.send_json(&json!({
            "clientContent": {
                "turns": [{
                    "role": "user",
                    "parts": [{ "text": text }]
                }],
                "turnComplete": true
            }
        }))
        .await
    }

    async fn send_tool_output(
        &mut self,
        call_id: &str,
        tool_name: &str,
        output: &Value,
    ) -> Result<(), VoiceError> {
        self.in_flight_tool_calls = self.in_flight_tool_calls.saturating_sub(1);
        let ws = self.ws.as_mut().ok_or(VoiceError::NotConnected)?;
        let response_obj = match output {
            Value::Object(_) => output.clone(),
            other => json!({ "result": other }),
        };
        ws.send_json(&json!({
            "toolResponse": {
                "functionResponses": [{
                    "id": call_id,
                    "name": tool_name,
                    "response": response_obj
                }]
            }
        }))
        .await
    }

    async fn update_session(&mut self, _config: &SessionConfig) -> Result<(), VoiceError> {
        Err(VoiceError::UnsupportedSessionUpdate(
            VoiceProvider::Gemini.as_str(),
        ))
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
                    for ev in self.normalize_event(&frame) {
                        self.pending.push_back(ev);
                    }
                }
                None => {
                    self.ws = None;
                    return Ok(Some(ModelEvent::Disconnected {
                        provider: VoiceProvider::Gemini,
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
