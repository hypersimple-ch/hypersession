use async_trait::async_trait;
use hypersession_core::{ToolSpec, VoiceProvider};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::realtime::VoiceError;

/// Provider-neutral configuration for opening or updating a `RealtimeSession`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionConfig {
    pub instructions: String,
    pub tools: Vec<ToolSpec>,
}

/// Reports whether a provider adapter can apply `update_session` over an open
/// connection or requires reconnecting with the new `SessionConfig`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionUpdateSupport {
    /// Provider applies instructions and tools live via an in-place message (e.g. `session.update`).
    InPlace,
    /// Provider binds instructions and tools at handshake; callers must reconnect to update.
    ReconnectRequired,
}

impl SessionUpdateSupport {
    pub fn supports_in_place(&self) -> bool {
        matches!(self, Self::InPlace)
    }
}

/// Normalized inbound event emitted by any `RealtimeSession` adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelEvent {
    Connected {
        provider: VoiceProvider,
        resumed: bool,
    },
    Disconnected {
        provider: VoiceProvider,
        reason: String,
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
    AssistantResponseStarted,
    AssistantAudioDelta {
        pcm16_24k: Vec<u8>,
    },
    AssistantAudioBufferStarted,
    AssistantAudioBufferStopped,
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
    ToolCallCancelled {
        ids: Vec<String>,
    },
    /// Emitted when the model completes a spoken response with no pending tool call.
    TurnBoundary {
        provider: VoiceProvider,
        response_id: Option<String>,
    },
    /// Emitted when the provider reports token / context window usage.
    UsageUpdated {
        used_tokens: u64,
        limit_tokens: Option<u64>,
        prompt_tokens: u64,
        response_tokens: u64,
        total_tokens: u64,
    },
    Error {
        message: String,
    },
}

/// Provider-agnostic factory that opens a `RealtimeSession` from a `SessionConfig`.
#[async_trait]
pub trait RealtimeModel: Send + Sync {
    fn provider(&self) -> VoiceProvider;
    fn has_api_key(&self) -> bool;
    fn update_support(&self) -> SessionUpdateSupport;
    fn apply_settings_entries(
        &self,
        _entries: &std::collections::HashMap<String, Option<String>>,
    ) {
    }
    async fn connect(
        &self,
        config: &SessionConfig,
        resumed: bool,
    ) -> Result<Box<dyn RealtimeSession>, VoiceError>;
}

/// Active conversational model session speaking normalized audio, text, tools, and events.
#[async_trait]
pub trait RealtimeSession: Send {
    fn provider(&self) -> VoiceProvider;
    fn update_support(&self) -> SessionUpdateSupport;
    async fn send_audio_pcm16(&mut self, pcm16_le: &[u8]) -> Result<(), VoiceError>;
    async fn send_silent_context(&mut self, text: &str) -> Result<(), VoiceError>;
    async fn send_user_text_and_respond(&mut self, text: &str) -> Result<(), VoiceError>;
    async fn send_tool_output(
        &mut self,
        call_id: &str,
        tool_name: &str,
        output: &Value,
    ) -> Result<(), VoiceError>;
    async fn update_session(&mut self, config: &SessionConfig) -> Result<(), VoiceError>;
    async fn update_tools(&mut self, _tools: &[ToolSpec]) -> Result<(), VoiceError> {
        Err(VoiceError::UnsupportedSessionUpdate(
            self.provider().as_str(),
        ))
    }
    async fn next_event(&mut self) -> Result<Option<ModelEvent>, VoiceError>;
    async fn close(&mut self) -> Result<(), VoiceError>;
}
