use std::collections::VecDeque;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use hypersession_core::config::{
    MAX_GEMINI_VAD_SILENCE_DURATION_MS, MIN_GEMINI_VAD_SILENCE_DURATION_MS,
};
use hypersession_core::{ToolSpec, VoiceProvider};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tracing::{debug, info, warn};

use crate::audio::REALTIME_SAMPLE_RATE;
use crate::model::{ModelEvent, RealtimeModel, RealtimeSession, SessionConfig, SessionUpdateSupport};
use crate::providers::{WsCloseInfo, WsIncoming, WsJsonStream, json_u64};
use crate::realtime::{ProviderEndpointConfig, VoiceError};

const GEMINI_SETUP_TIMEOUT: Duration = Duration::from_secs(15);
const GEMINI_DEFAULT_CONTEXT_WINDOW_TOKENS: u64 = 128_000;
const GEMINI_TOOL_USAGE_SPIKE_MIN_DELTA: u64 = 4_000;
const GEMINI_VAD_END_OF_SPEECH_SENSITIVITY: &str = "END_SENSITIVITY_LOW";

/// Structured token usage breakdown parsed from Gemini Live `usageMetadata` frames.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GeminiUsageMetadata {
    pub prompt_tokens: u64,
    pub prompt_text_tokens: u64,
    pub prompt_audio_tokens: u64,
    pub response_tokens: u64,
    pub response_text_tokens: u64,
    pub response_audio_tokens: u64,
    pub thoughts_tokens: u64,
    pub total_tokens: u64,
}

impl GeminiUsageMetadata {
    /// Adds another turn's token counts into this cumulative accumulator.
    pub fn add(&mut self, other: &Self) {
        self.prompt_tokens = self.prompt_tokens.saturating_add(other.prompt_tokens);
        self.prompt_text_tokens = self
            .prompt_text_tokens
            .saturating_add(other.prompt_text_tokens);
        self.prompt_audio_tokens = self
            .prompt_audio_tokens
            .saturating_add(other.prompt_audio_tokens);
        self.response_tokens = self.response_tokens.saturating_add(other.response_tokens);
        self.response_text_tokens = self
            .response_text_tokens
            .saturating_add(other.response_text_tokens);
        self.response_audio_tokens = self
            .response_audio_tokens
            .saturating_add(other.response_audio_tokens);
        self.thoughts_tokens = self.thoughts_tokens.saturating_add(other.thoughts_tokens);
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);
    }
}

fn accumulate_modality_details(value: &Value, key: &str, text_out: &mut u64, audio_out: &mut u64) {
    let Some(items) = value.get(key).and_then(Value::as_array) else {
        return;
    };
    for item in items {
        let count = json_u64(item, "tokenCount");
        match item.get("modality").and_then(Value::as_str) {
            Some(m) if m.eq_ignore_ascii_case("TEXT") => {
                *text_out = text_out.saturating_add(count);
            }
            Some(m) if m.eq_ignore_ascii_case("AUDIO") => {
                *audio_out = audio_out.saturating_add(count);
            }
            _ => {}
        }
    }
}

/// Parses a Gemini Live `usageMetadata` JSON object into a `GeminiUsageMetadata`.
/// Supports both numeric integers and numeric strings for token counts.
pub fn parse_gemini_usage_metadata(usage: &Value) -> GeminiUsageMetadata {
    let mut parsed = GeminiUsageMetadata {
        prompt_tokens: json_u64(usage, "promptTokenCount"),
        response_tokens: json_u64(usage, "responseTokenCount"),
        thoughts_tokens: json_u64(usage, "thoughtsTokenCount"),
        total_tokens: json_u64(usage, "totalTokenCount"),
        ..GeminiUsageMetadata::default()
    };
    accumulate_modality_details(
        usage,
        "promptTokensDetails",
        &mut parsed.prompt_text_tokens,
        &mut parsed.prompt_audio_tokens,
    );
    accumulate_modality_details(
        usage,
        "responseTokensDetails",
        &mut parsed.response_text_tokens,
        &mut parsed.response_audio_tokens,
    );
    parsed
}

fn is_non_minimal_thinking(thinking_level: Option<&str>) -> bool {
    thinking_level
        .map(str::trim)
        .is_some_and(|level| !level.is_empty() && !level.eq_ignore_ascii_case("minimal"))
}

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
    let silence_duration_ms = cfg.vad_silence_duration_ms.clamp(
        MIN_GEMINI_VAD_SILENCE_DURATION_MS,
        MAX_GEMINI_VAD_SILENCE_DURATION_MS,
    );
    let mut setup = json!({
        "model": model,
        "generationConfig": gen_config,
        "systemInstruction": {
            "parts": [{ "text": session_cfg.instructions }]
        },
        "inputAudioTranscription": input_audio_transcription,
        "outputAudioTranscription": {},
        "realtimeInputConfig": {
            "activityHandling": "START_OF_ACTIVITY_INTERRUPTS",
            "automaticActivityDetection": {
                "disabled": false,
                "endOfSpeechSensitivity": GEMINI_VAD_END_OF_SPEECH_SENSITIVITY,
                "silenceDurationMs": silence_duration_ms
            }
        }
    });
    if cfg.compression_trigger_tokens > 0 {
        let target_tokens = cfg
            .compression_target_tokens
            .min(cfg.compression_trigger_tokens);
        setup["contextWindowCompression"] = json!({
            "triggerTokens": cfg.compression_trigger_tokens,
            "slidingWindow": {
                "targetTokens": target_tokens
            }
        });
    }
    let tools = serialize_gemini_tools(&session_cfg.tools);
    if !tools.is_empty() {
        setup["tools"] = Value::Array(tools);
    }
    json!({ "setup": setup })
}

/// Isolated `RealtimeModel` adapter for Gemini Live API.
/// Reports `SessionUpdateSupport::InPlace` because Gemini Live supports
/// mid-session `contextUpdate` (sessions started with 0 tools and a non-minimal
/// `thinkingLevel` report `ReconnectRequired` on the active session).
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
        SessionUpdateSupport::InPlace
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
                    WsIncoming::Json(frame) if frame.get("setupComplete").is_some() => {
                        return Ok(());
                    }
                    WsIncoming::Json(frame) => {
                        debug!(provider = "gemini", %frame, "ignoring pre-setupComplete frame");
                    }
                    WsIncoming::Closed(close) => {
                        return Err(VoiceError::WebSocket(format!(
                            "Gemini Live closed before setupComplete: {}",
                            WsCloseInfo::format_reason(close.as_ref())
                        )));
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
            started_with_tools: !config.tools.is_empty(),
            non_minimal_thinking: is_non_minimal_thinking(cfg.thinking_level.as_deref()),
            context_limit_tokens: GEMINI_DEFAULT_CONTEXT_WINDOW_TOKENS,
            last_steady_prompt_tokens: None,
            pending_tool_response_usage: false,
            cumulative_usage: GeminiUsageMetadata::default(),
            usage_turns: 0,
            usage_summary_logged: false,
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
    started_with_tools: bool,
    non_minimal_thinking: bool,
    context_limit_tokens: u64,
    last_steady_prompt_tokens: Option<u64>,
    pending_tool_response_usage: bool,
    cumulative_usage: GeminiUsageMetadata,
    usage_turns: u64,
    usage_summary_logged: bool,
}

impl GeminiLiveSession {
    fn log_usage_summary(&mut self, reason: &str) {
        if self.usage_summary_logged || self.usage_turns == 0 {
            return;
        }
        self.usage_summary_logged = true;
        let total = &self.cumulative_usage;
        info!(
            provider = "gemini",
            reason,
            turns = self.usage_turns,
            prompt_tokens = total.prompt_tokens,
            prompt_text_tokens = total.prompt_text_tokens,
            prompt_audio_tokens = total.prompt_audio_tokens,
            response_tokens = total.response_tokens,
            response_text_tokens = total.response_text_tokens,
            response_audio_tokens = total.response_audio_tokens,
            thoughts_tokens = total.thoughts_tokens,
            total_tokens = total.total_tokens,
            "gemini live session usage summary"
        );
    }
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

        if let Some(usage) = event.get("usageMetadata") {
            let parsed = parse_gemini_usage_metadata(usage);
            self.cumulative_usage.add(&parsed);
            self.usage_turns = self.usage_turns.saturating_add(1);
            let total = &self.cumulative_usage;
            info!(
                provider = "gemini",
                turn = self.usage_turns,
                prompt_tokens = parsed.prompt_tokens,
                prompt_text_tokens = parsed.prompt_text_tokens,
                prompt_audio_tokens = parsed.prompt_audio_tokens,
                response_tokens = parsed.response_tokens,
                response_text_tokens = parsed.response_text_tokens,
                response_audio_tokens = parsed.response_audio_tokens,
                thoughts_tokens = parsed.thoughts_tokens,
                total_tokens = parsed.total_tokens,
                cumulative_prompt_tokens = total.prompt_tokens,
                cumulative_prompt_audio_tokens = total.prompt_audio_tokens,
                cumulative_response_tokens = total.response_tokens,
                cumulative_response_audio_tokens = total.response_audio_tokens,
                cumulative_thoughts_tokens = total.thoughts_tokens,
                cumulative_total_tokens = total.total_tokens,
                "gemini live turn usage"
            );
            let is_tool_prompt_spike = self.pending_tool_response_usage
                && self.last_steady_prompt_tokens.is_some_and(|prev| {
                    parsed.prompt_tokens > prev.saturating_mul(2)
                        && parsed.prompt_tokens.saturating_sub(prev)
                            >= GEMINI_TOOL_USAGE_SPIKE_MIN_DELTA
                });
            if is_tool_prompt_spike {
                self.pending_tool_response_usage = false;
                debug!(
                    provider = "gemini",
                    prompt_tokens = parsed.prompt_tokens,
                    last_steady_prompt_tokens = self.last_steady_prompt_tokens,
                    "suppressing Gemini Live tool-response prompt token spike from context meter"
                );
            } else {
                if parsed.prompt_tokens > 0 {
                    self.last_steady_prompt_tokens = Some(parsed.prompt_tokens);
                }
                let used_tokens = if parsed.prompt_tokens > 0 || parsed.response_tokens > 0 {
                    parsed.prompt_tokens.saturating_add(parsed.response_tokens)
                } else {
                    parsed.total_tokens
                };
                out.push(ModelEvent::UsageUpdated {
                    used_tokens,
                    limit_tokens: Some(self.context_limit_tokens),
                    prompt_tokens: parsed.prompt_tokens,
                    response_tokens: parsed.response_tokens,
                    total_tokens: parsed.total_tokens,
                });
            }
        }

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
                debug!(
                    provider = "gemini",
                    assistant_buf_len = self.assistant_transcript_buf.len(),
                    "gemini live interrupted"
                );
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
                let in_progress = sc.get("interactionStatus").and_then(Value::as_str)
                    == Some("IN_PROGRESS");
                debug!(
                    provider = "gemini",
                    in_progress,
                    in_flight_tool_calls = self.in_flight_tool_calls,
                    user_buf_len = self.user_transcript_buf.len(),
                    assistant_buf_len = self.assistant_transcript_buf.len(),
                    "gemini live turnComplete"
                );
                self.flush_user_transcript(&mut out);
                self.flush_assistant_transcript(&mut out);
                if !in_progress && self.in_flight_tool_calls == 0 {
                    self.pending_tool_response_usage = false;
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
                info!(
                    provider = "gemini",
                    call_id = %call_id,
                    tool = %name,
                    in_flight = self.in_flight_tool_calls,
                    "gemini live tool call received"
                );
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

impl GeminiLiveSession {
    fn check_tool_update_supported(&self, tools: &[ToolSpec]) -> Result<(), VoiceError> {
        if !self.started_with_tools && self.non_minimal_thinking && !tools.is_empty() {
            return Err(VoiceError::UnsupportedSessionUpdate(
                VoiceProvider::Gemini.as_str(),
            ));
        }
        Ok(())
    }
}

#[async_trait]
impl RealtimeSession for GeminiLiveSession {
    fn provider(&self) -> VoiceProvider {
        VoiceProvider::Gemini
    }

    fn update_support(&self) -> SessionUpdateSupport {
        if !self.started_with_tools && self.non_minimal_thinking {
            SessionUpdateSupport::ReconnectRequired
        } else {
            SessionUpdateSupport::InPlace
        }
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
        self.pending_tool_response_usage = true;
        debug!(
            provider = "gemini",
            call_id,
            tool = tool_name,
            "sending gemini live toolResponse"
        );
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

    async fn update_session(&mut self, config: &SessionConfig) -> Result<(), VoiceError> {
        self.check_tool_update_supported(&config.tools)?;
        let ws = self.ws.as_mut().ok_or(VoiceError::NotConnected)?;
        let tools = serialize_gemini_tools(&config.tools);
        ws.send_json(&json!({
            "contextUpdate": {
                "systemInstruction": {
                    "parts": [{ "text": config.instructions }]
                },
                "tools": { "tools": tools }
            }
        }))
        .await
    }

    async fn update_tools(&mut self, tools: &[ToolSpec]) -> Result<(), VoiceError> {
        self.check_tool_update_supported(tools)?;
        let ws = self.ws.as_mut().ok_or(VoiceError::NotConnected)?;
        let serialized = serialize_gemini_tools(tools);
        ws.send_json(&json!({
            "contextUpdate": {
                "tools": { "tools": serialized }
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
                        provider: VoiceProvider::Gemini,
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
