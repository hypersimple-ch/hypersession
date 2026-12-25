use std::path::PathBuf;

use chrono::Utc;
use hypersession_core::{
    ContextUsage, CtlRequest, DaemonStatus, OrchestratorRole, StreamingMessage, SummarizerState,
    VoiceProvider, VoiceState,
};

/// Cohesive state container for conversational voice telemetry, PTT/mute/pause
/// controls, and in-flight streaming transcript messages.
///
/// Kept separate from `DaemonRuntime` so the runtime focuses on the Agent
/// control plane while delegating voice UI mutations here.
pub(crate) struct VoiceUiState {
    voice_enabled: bool,
    provider: VoiceProvider,
    muted: bool,
    ptt_active: bool,
    aec_enabled: bool,
    voice_state: VoiceState,
    context_usage: Option<ContextUsage>,
    streaming_messages: Vec<StreamingMessage>,
}

impl VoiceUiState {
    pub(crate) fn new(provider: VoiceProvider) -> Self {
        Self {
            voice_enabled: true,
            provider,
            muted: false,
            ptt_active: false,
            aec_enabled: true,
            voice_state: VoiceState::Standby,
            context_usage: None,
            streaming_messages: Vec::new(),
        }
    }

    pub(crate) fn set_voice_state(&mut self, voice_state: VoiceState) -> bool {
        if self.voice_state == voice_state {
            false
        } else {
            self.voice_state = voice_state;
            true
        }
    }

    pub(crate) fn set_aec_enabled(&mut self, enabled: bool) -> bool {
        if self.aec_enabled == enabled {
            false
        } else {
            self.aec_enabled = enabled;
            true
        }
    }

    pub(crate) fn set_context_usage(&mut self, usage: Option<ContextUsage>) -> bool {
        if self.context_usage == usage {
            false
        } else {
            self.context_usage = usage;
            true
        }
    }

    pub(crate) fn begin_streaming_message(
        &mut self,
        role: OrchestratorRole,
        item_id: Option<&str>,
    ) -> bool {
        if let Some(existing) = self.streaming_messages.iter_mut().find(|m| m.role == role) {
            if existing.text.is_empty() && existing.item_id.as_deref() == item_id {
                false
            } else {
                existing.item_id = item_id.map(str::to_string);
                existing.text.clear();
                existing.started_at = Utc::now().to_rfc3339();
                true
            }
        } else {
            self.streaming_messages.push(StreamingMessage {
                role,
                item_id: item_id.map(str::to_string),
                text: String::new(),
                started_at: Utc::now().to_rfc3339(),
            });
            true
        }
    }

    pub(crate) fn append_streaming_delta(
        &mut self,
        role: OrchestratorRole,
        item_id: Option<&str>,
        delta: &str,
    ) -> bool {
        if delta.is_empty() {
            return false;
        }
        if let Some(existing) = self.streaming_messages.iter_mut().find(|m| m.role == role) {
            if let (Some(existing_id), Some(incoming_id)) = (existing.item_id.as_deref(), item_id)
                && existing_id != incoming_id
            {
                existing.item_id = Some(incoming_id.to_string());
                existing.text.clear();
                existing.started_at = Utc::now().to_rfc3339();
            } else if existing.item_id.is_none() && item_id.is_some() {
                existing.item_id = item_id.map(str::to_string);
            }
            existing.text.push_str(delta);
        } else {
            self.streaming_messages.push(StreamingMessage {
                role,
                item_id: item_id.map(str::to_string),
                text: delta.to_string(),
                started_at: Utc::now().to_rfc3339(),
            });
        }
        true
    }

    pub(crate) fn finish_streaming_message(
        &mut self,
        role: OrchestratorRole,
        item_id: Option<&str>,
    ) {
        self.streaming_messages.retain(|m| {
            if m.role != role {
                return true;
            }
            if let (Some(existing_id), Some(finished_id)) = (m.item_id.as_deref(), item_id)
                && existing_id != finished_id
            {
                return true;
            }
            false
        });
    }

    pub(crate) fn clear_streaming_message(&mut self, role: OrchestratorRole) -> bool {
        let before = self.streaming_messages.len();
        self.streaming_messages.retain(|m| m.role != role);
        self.streaming_messages.len() != before
    }

    pub(crate) fn clear_empty_streaming_message(&mut self, role: OrchestratorRole) -> bool {
        let before = self.streaming_messages.len();
        self.streaming_messages
            .retain(|m| !(m.role == role && m.text.is_empty()));
        self.streaming_messages.len() != before
    }

    pub(crate) fn clear_all_streaming_messages(&mut self) -> bool {
        if self.streaming_messages.is_empty() {
            false
        } else {
            self.streaming_messages.clear();
            true
        }
    }

    pub(crate) fn streaming_messages(&self) -> Vec<StreamingMessage> {
        self.streaming_messages.clone()
    }

    /// Applies a synchronous voice UI `CtlRequest`, returning `(changed, message)`.
    /// Returns `None` for async Agent/desktop control requests handled by `DaemonRuntime`.
    pub(crate) fn apply_ctl(&mut self, req: &CtlRequest) -> Option<(bool, Option<String>)> {
        let result = match req {
            CtlRequest::Status => (false, Some("ok".to_string())),
            CtlRequest::Mute => {
                self.muted = true;
                (true, Some("muted".to_string()))
            }
            CtlRequest::Unmute => {
                self.muted = false;
                (true, Some("unmuted".to_string()))
            }
            CtlRequest::ToggleMute => {
                self.muted = !self.muted;
                let msg = if self.muted { "muted" } else { "unmuted" };
                (true, Some(msg.to_string()))
            }
            CtlRequest::PttDown => {
                self.ptt_active = true;
                if self.voice_enabled {
                    self.voice_state = VoiceState::Listening;
                }
                (true, Some("ptt_down".to_string()))
            }
            CtlRequest::PttUp => {
                self.ptt_active = false;
                if self.voice_enabled && self.voice_state == VoiceState::Listening {
                    self.voice_state = VoiceState::Standby;
                }
                (true, Some("ptt_up".to_string()))
            }
            CtlRequest::PttToggle => {
                self.ptt_active = !self.ptt_active;
                if self.voice_enabled {
                    self.voice_state = if self.ptt_active {
                        VoiceState::Listening
                    } else {
                        VoiceState::Standby
                    };
                }
                let msg = if self.ptt_active {
                    "ptt_down"
                } else {
                    "ptt_up"
                };
                (true, Some(msg.to_string()))
            }
            CtlRequest::ToggleVoice => {
                self.voice_enabled = !self.voice_enabled;
                if self.voice_enabled {
                    self.voice_state = VoiceState::Standby;
                } else {
                    self.ptt_active = false;
                    self.voice_state = VoiceState::Off;
                }
                let msg = if self.voice_enabled {
                    "voice_on"
                } else {
                    "voice_off"
                };
                (true, Some(msg.to_string()))
            }
            CtlRequest::TogglePause => {
                if self.voice_enabled {
                    self.voice_enabled = false;
                    self.muted = true;
                    self.ptt_active = false;
                    self.voice_state = VoiceState::Off;
                    (true, Some("paused".to_string()))
                } else {
                    self.voice_enabled = true;
                    self.muted = false;
                    self.voice_state = VoiceState::Standby;
                    (true, Some("resumed".to_string()))
                }
            }
            CtlRequest::SwitchProvider { provider } => {
                let next = provider.unwrap_or_else(|| self.provider.other());
                self.provider = next;
                (true, Some(format!("provider={}", next.as_str())))
            }
            CtlRequest::FocusTui
            | CtlRequest::ListStopped
            | CtlRequest::Restore { .. }
            | CtlRequest::AgentEvent { .. } => return None,
        };
        Some(result)
    }

    pub(crate) fn build_status(
        &self,
        socket_path: &PathBuf,
        summarizer_state: SummarizerState,
        focused_agent_id: Option<String>,
        agent_count: usize,
        attention_count: usize,
    ) -> DaemonStatus {
        DaemonStatus {
            pid: std::process::id(),
            socket_path: socket_path.clone(),
            voice_state: self.voice_state,
            voice_enabled: self.voice_enabled,
            provider: self.provider,
            muted: self.muted,
            ptt_active: self.ptt_active,
            aec_enabled: self.aec_enabled,
            summarizer_state,
            focused_agent_id,
            agent_count,
            attention_count,
            context_usage: self.context_usage.clone(),
        }
    }
}
