use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use chrono::Utc;
use hypersession_core::{
    AgentStatus, ContextUsage, OrchestratorMessage, OrchestratorRole, PromptClarificationMode,
    ToolSpec, VoiceProvider, VoiceState,
};
use hypersession_daemon::{DaemonRuntime, RuntimeEvent};
use hypersession_tools::{ToolProgressEvent, ToolRegistry};
use hypersession_voice::{
    AudioGates, AudioIo, AudioPipeline, FRAME_DURATION_MS, IdleActivityTracker,
    LocalSpeechDetector, ModelEvent, PlaybackRingBuffer, REALTIME_SAMPLE_RATE, RealtimeModel,
    RealtimeSession, StandbyQueues, VoiceError, WakeReason, compute_rms,
    open_default_audio_or_null, pcm16_le_to_f32,
};
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::tool_runner::{
    CompletedToolOutcome, ToolCompletion, ToolRunner, is_active_focus_switch,
};
use crate::transcript_buffer::TranscriptBuffer;
use crate::visual_focus::{AgentRef, VisualFocusFollower};
use crate::{PromptProfile, build_session_config_with_mode, compact_orchestrator_history};

const AUDIO_RING_CAPACITY: usize = 48_000 * 30;
const TOOL_PROGRESS_CAPACITY: usize = 128;
const HARNESS_EVENT_CAPACITY: usize = 128;
const AWAITING_TOOL_RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
pub struct HarnessConfig {
    pub initial_provider: VoiceProvider,
    pub idle_sleep_ms: u64,
    pub idle_check_interval: Duration,
    /// When true, connect immediately on start (when API key is present).
    pub auto_connect: bool,
    /// When true, run the 10ms `AudioPipeline` loop using `open_default_audio_or_null()`.
    pub enable_audio_io: bool,
}

impl Default for HarnessConfig {
    fn default() -> Self {
        Self {
            initial_provider: VoiceProvider::Openai,
            idle_sleep_ms: hypersession_voice::DEFAULT_IDLE_SLEEP_MS,
            idle_check_interval: Duration::from_millis(500),
            auto_connect: false,
            enable_audio_io: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HarnessEvent {
    Connected {
        provider: VoiceProvider,
        resumed: bool,
    },
    Slept {
        provider: VoiceProvider,
    },
    ToolProgress(ToolProgressEvent),
    ToolCompleted {
        call_id: String,
        name: String,
        ok: bool,
    },
    ToolCancelled {
        call_id: String,
        name: String,
    },
    SessionUpdated {
        provider: VoiceProvider,
        reconnected: bool,
        active_tools: usize,
    },
}

pub struct OrchestratorHarnessHandle {
    shutdown_tx: Option<watch::Sender<bool>>,
    task: Option<JoinHandle<()>>,
}

impl OrchestratorHarnessHandle {
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for OrchestratorHarnessHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
    }
}

/// Consolidated Orchestrator agent loop composing `DaemonRuntime`, `ToolRegistry`,
/// `RealtimeModel` adapters, `PromptProfile`, and `AudioIo`.
pub struct OrchestratorHarness {
    runtime: Arc<DaemonRuntime>,
    registry: Arc<ToolRegistry>,
    models: HashMap<VoiceProvider, Arc<dyn RealtimeModel>>,
    profile: Arc<dyn PromptProfile>,
    config: HarnessConfig,
    gates: Arc<AudioGates>,
    playback_ring: Arc<PlaybackRingBuffer>,
    speech_detector: LocalSpeechDetector,
    event_tx: broadcast::Sender<HarnessEvent>,
    provider: VoiceProvider,
    session: Option<Box<dyn RealtimeSession>>,
    activity: IdleActivityTracker,
    standby: StandbyQueues,
    started_at: Instant,
    last_activity_ms: u64,
    has_ever_connected: bool,
    last_voice_enabled: bool,
    last_runtime_provider: VoiceProvider,
    last_ptt: bool,
    last_focused_agent_id: Option<String>,
    pending_tools_sync: bool,
    last_synced_tools: Vec<ToolSpec>,
    pending_instructions_sync: bool,
    last_synced_instructions: String,
    session_resumed: bool,
    compacting: Arc<AtomicBool>,
    tool_runner: ToolRunner,
    awaiting_tool_response_since: Option<Instant>,
    transcript_buffer: TranscriptBuffer,
    visual_focus_follower: VisualFocusFollower,
}

impl OrchestratorHarness {
    pub fn new(
        runtime: Arc<DaemonRuntime>,
        registry: Arc<ToolRegistry>,
        models: HashMap<VoiceProvider, Arc<dyn RealtimeModel>>,
        profile: Arc<dyn PromptProfile>,
        config: HarnessConfig,
    ) -> Self {
        let initial_status = runtime.status();
        let last_focused_agent_id = runtime.store().get_focus().ok().flatten();
        let gates = Arc::new(AudioGates::new(initial_status.muted));
        gates.set_ptt_active(initial_status.ptt_active);
        let playback_ring = Arc::new(PlaybackRingBuffer::new(AUDIO_RING_CAPACITY));
        let (event_tx, _) = broadcast::channel(HARNESS_EVENT_CAPACITY);
        let provider = config.initial_provider;

        Self {
            runtime,
            registry,
            models,
            profile,
            config,
            gates,
            playback_ring,
            speech_detector: LocalSpeechDetector::default(),
            event_tx,
            provider,
            session: None,
            activity: IdleActivityTracker::default(),
            standby: StandbyQueues::default(),
            started_at: Instant::now(),
            last_activity_ms: 0,
            has_ever_connected: false,
            last_voice_enabled: initial_status.voice_enabled,
            last_runtime_provider: initial_status.provider,
            last_ptt: initial_status.ptt_active,
            last_focused_agent_id,
            pending_tools_sync: false,
            last_synced_tools: Vec::new(),
            pending_instructions_sync: false,
            last_synced_instructions: String::new(),
            session_resumed: false,
            compacting: Arc::new(AtomicBool::new(false)),
            tool_runner: ToolRunner::default(),
            awaiting_tool_response_since: None,
            transcript_buffer: TranscriptBuffer::default(),
            visual_focus_follower: VisualFocusFollower::default(),
        }
    }

    pub fn with_speech_detector(mut self, detector: LocalSpeechDetector) -> Self {
        self.speech_detector = detector;
        self
    }

    pub fn gates(&self) -> &Arc<AudioGates> {
        &self.gates
    }

    pub fn playback_ring(&self) -> &Arc<PlaybackRingBuffer> {
        &self.playback_ring
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<HarnessEvent> {
        self.event_tx.subscribe()
    }

    pub fn spawn(self) -> OrchestratorHarnessHandle {
        let (audio_io, aec_enabled) = if self.config.enable_audio_io {
            let (io, hw_ok) = open_default_audio_or_null();
            if !hw_ok {
                info!("audio hardware unavailable; continuing with NullAudioIo fallback");
            }
            (Some(io), hw_ok)
        } else {
            (None, false)
        };
        self.spawn_with_audio(audio_io, aec_enabled)
    }

    pub fn spawn_with_audio(
        mut self,
        audio_io: Option<Box<dyn AudioIo>>,
        aec_enabled: bool,
    ) -> OrchestratorHarnessHandle {
        self.runtime.set_aec_enabled(aec_enabled);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let task = tokio::spawn(async move {
            self.run_loop(audio_io, shutdown_rx).await;
        });
        OrchestratorHarnessHandle {
            shutdown_tx: Some(shutdown_tx),
            task: Some(task),
        }
    }

    fn now_ms(&self) -> u64 {
        self.started_at.elapsed().as_millis() as u64
    }

    fn mark_active(&mut self) {
        self.last_activity_ms = self.now_ms();
    }

    fn active_model(&self) -> Option<Arc<dyn RealtimeModel>> {
        self.models.get(&self.provider).cloned()
    }

    fn has_active_api_key(&self) -> bool {
        self.models
            .get(&self.provider)
            .is_some_and(|m| m.has_api_key())
    }

    fn sync_playback_ends_at(&mut self, now_ms: u64) {
        let buffered_ms = self.playback_ring.buffered_ms();
        if buffered_ms > 0 {
            let ring_end = now_ms.saturating_add(buffered_ms);
            self.activity.playback_ends_at_ms = self.activity.playback_ends_at_ms.max(ring_end);
        } else if !self.activity.output_audio_playing && self.activity.playback_ends_at_ms <= now_ms
        {
            self.activity.playback_ends_at_ms = 0;
        }
    }

    fn is_awaiting_tool_response(&mut self) -> bool {
        let Some(since) = self.awaiting_tool_response_since else {
            return false;
        };
        if since.elapsed() >= AWAITING_TOOL_RESPONSE_TIMEOUT {
            self.awaiting_tool_response_since = None;
            false
        } else {
            true
        }
    }

    fn is_voice_idle(&mut self) -> bool {
        let now = self.now_ms();
        self.sync_playback_ends_at(now);
        !self.activity.user_speaking
            && !self.activity.assistant_responding
            && !self.activity.output_audio_playing
            && self.tool_runner.is_empty()
            && !self.is_awaiting_tool_response()
            && self.activity.playback_ends_at_ms <= now
    }

    fn sync_voice_state_to_runtime(&self) {
        let next = if !self.last_voice_enabled {
            VoiceState::Off
        } else if self.session.is_none() {
            VoiceState::Standby
        } else if self.activity.assistant_responding || self.activity.output_audio_playing {
            VoiceState::Speaking
        } else {
            VoiceState::Listening
        };
        self.runtime.set_voice_state(next);
    }

    fn emit_event(&self, event: HarnessEvent) {
        let _ = self.event_tx.send(event);
    }

    /// Refreshes provider endpoint configs, API keys, and idle sleep timeout from the
    /// runtime's SQLite `Store` without disrupting an active session.
    pub fn refresh_voice_config_from_store(&mut self) -> bool {
        let Ok(entries) = self.runtime.store().load_settings_entries() else {
            return false;
        };
        if entries.is_empty() {
            return false;
        }
        if let Some(raw) = entries
            .get("voice_idle_sleep_ms")
            .and_then(|v| v.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && let Ok(ms) = raw.parse::<u64>()
        {
            self.config.idle_sleep_ms = ms;
        }
        if let Some(raw) = entries
            .get("prompt_clarification_mode")
            .and_then(|v| v.as_deref())
            .and_then(PromptClarificationMode::parse)
        {
            self.runtime.set_prompt_clarification_mode(raw);
        }
        for model in self.models.values() {
            model.apply_settings_entries(&entries);
        }
        self.runtime.summarizer().apply_settings_entries(&entries);
        true
    }

    async fn connect_session(&mut self, resumed: bool) -> Result<(), String> {
        self.refresh_voice_config_from_store();
        let model = self
            .active_model()
            .ok_or_else(|| format!("no RealtimeModel configured for {}", self.provider.as_str()))?;
        let cfg = build_session_config_with_mode(
            &*self.profile,
            self.runtime.store(),
            self.registry.active_specs(),
            resumed,
            self.runtime.prompt_clarification_mode(),
        );
        let session = model
            .connect(&cfg, resumed)
            .await
            .map_err(|err| err.to_string())?;
        self.last_synced_tools = cfg.tools;
        self.last_synced_instructions = cfg.instructions;
        self.pending_tools_sync = false;
        self.pending_instructions_sync = false;
        self.awaiting_tool_response_since = None;
        self.session_resumed = resumed;
        self.session = Some(session);
        self.has_ever_connected = true;
        self.mark_active();
        self.sync_voice_state_to_runtime();
        self.emit_event(HarnessEvent::Connected {
            provider: self.provider,
            resumed,
        });
        Ok(())
    }

    async fn wake(&mut self, _reason: WakeReason) {
        if self.session.is_some() {
            return;
        }
        self.refresh_voice_config_from_store();
        let resumed = self.has_ever_connected
            || !self
                .runtime
                .store()
                .list_orchestrator_messages(1)
                .unwrap_or_default()
                .is_empty();
        if let Err(err) = self.connect_session(resumed).await {
            warn!(%err, provider = self.provider.as_str(), "failed to wake RealtimeSession");
            self.runtime.set_voice_state(VoiceState::Error);
            return;
        }
        self.flush_standby_queues(resumed).await;
    }

    async fn flush_standby_queues(&mut self, _resumed: bool) {
        self.standby.seed_wake_audio_from_pre_roll();
        let wake_audio = self.standby.wake_audio.drain_all();
        // Pull-based loop: never replay synthetic silent context syncs or turn boundary prompts
        // on wake. `build_session_config` already reads live runtime state from SQLite.
        self.standby.pending_silent_syncs.clear();
        self.standby.pending_turn_boundary_prompt = None;
        let text_msgs: Vec<String> = self.standby.pending_text_messages.drain(..).collect();

        if let Some(session) = self.session.as_mut() {
            for chunk in wake_audio {
                if let Err(err) = session.send_audio_pcm16(&chunk).await {
                    debug!(%err, "failed to flush pre-roll wake audio");
                    break;
                }
            }
            for text in text_msgs {
                if let Err(err) = session.send_user_text_and_respond(&text).await {
                    debug!(%err, "failed to flush pending user text");
                }
            }
        }
    }

    fn cancel_pending_visual_switches(&mut self) {
        self.visual_focus_follower.cancel();
    }

    fn active_agents_for_visual_focus(&self) -> Vec<AgentRef> {
        self.runtime
            .store()
            .list_agents(false)
            .unwrap_or_default()
            .into_iter()
            .filter(|a| a.status != AgentStatus::Archived)
            .map(|a| AgentRef {
                id: a.id,
                name: a.name,
            })
            .collect()
    }

    async fn schedule_visual_switches(&mut self, agent_ids: Vec<String>) {
        if agent_ids.is_empty() {
            return;
        }
        let now_ms = self.now_ms();
        self.sync_playback_ends_at(now_ms);
        let delay_ms = self.activity.playback_ends_at_ms.saturating_sub(now_ms);
        self.visual_focus_follower
            .schedule_switches(agent_ids, delay_ms, tokio::time::Instant::now());
        self.flush_due_visual_switches().await;
    }

    async fn flush_due_visual_switches(&mut self) {
        let due = self
            .visual_focus_follower
            .drain_due_switches(tokio::time::Instant::now());
        for agent_id in due {
            if let Err(err) = self.runtime.present_agent_visual(&agent_id).await {
                debug!(
                    agent_id = %agent_id,
                    %err,
                    "visual-only agent presentation failed"
                );
            }
        }
    }

    async fn sleep(&mut self) {
        self.playback_ring.flush();
        self.cancel_all_in_flight_tools();
        self.cancel_pending_visual_switches();
        if let Some(mut session) = self.session.take() {
            let _ = session.close().await;
        }
        self.activity.reset();
        self.pending_tools_sync = false;
        self.pending_instructions_sync = false;
        self.last_synced_instructions.clear();
        self.session_resumed = false;
        self.standby.clear_audio();
        self.awaiting_tool_response_since = None;
        self.tool_runner.clear_last_dispatch();
        self.tool_runner.clear_clarification_rounds();
        self.transcript_buffer.clear();
        self.runtime.clear_all_streaming_messages();
        self.spawn_history_compaction();
        self.emit_event(HarnessEvent::Slept {
            provider: self.provider,
        });
        self.sync_voice_state_to_runtime();
    }

    fn spawn_history_compaction(&self) {
        if self
            .compacting
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let store = self.runtime.store().clone();
        let summarizer = self.runtime.summarizer().clone();
        let flag = self.compacting.clone();
        tokio::spawn(async move {
            match compact_orchestrator_history(&store, &summarizer).await {
                Ok(true) => debug!("compacted orchestrator conversation history on sleep"),
                Ok(false) => {}
                Err(err) => warn!(%err, "failed to compact orchestrator conversation history"),
            }
            flag.store(false, Ordering::Release);
        });
    }

    fn cancel_all_in_flight_tools(&mut self) {
        self.tool_runner.cancel_all();
        self.activity.in_flight_tool_calls = 0;
    }

    async fn maybe_sleep_if_idle(&mut self) -> bool {
        if self.session.is_none() || self.config.idle_sleep_ms == 0 {
            return false;
        }
        let now = self.now_ms();
        self.sync_playback_ends_at(now);
        self.activity.in_flight_tool_calls = self.tool_runner.in_flight_count();
        if self.activity.is_busy(now) {
            self.mark_active();
            return false;
        }
        if now.saturating_sub(self.last_activity_ms) >= self.config.idle_sleep_ms {
            self.sleep().await;
            return true;
        }
        false
    }

    async fn maybe_flush_pending_instructions_sync(&mut self) {
        if !self.pending_instructions_sync || self.session.is_none() || !self.is_voice_idle() {
            return;
        }
        self.pending_instructions_sync = false;
        let tools = self.registry.active_specs();
        let cfg = build_session_config_with_mode(
            &*self.profile,
            self.runtime.store(),
            tools.clone(),
            self.session_resumed,
            self.runtime.prompt_clarification_mode(),
        );
        if cfg.instructions == self.last_synced_instructions {
            return;
        }
        let active_tools = cfg.tools.len();
        let supports_in_place = self
            .session
            .as_ref()
            .is_some_and(|s| s.update_support().supports_in_place());

        if supports_in_place {
            if let Some(session) = self.session.as_mut() {
                match session.update_session(&cfg).await {
                    Ok(()) => {
                        self.last_synced_instructions = cfg.instructions;
                        self.last_synced_tools = cfg.tools;
                        self.emit_event(HarnessEvent::SessionUpdated {
                            provider: self.provider,
                            reconnected: false,
                            active_tools,
                        });
                        return;
                    }
                    Err(VoiceError::UnsupportedSessionUpdate(_)) => {
                        debug!("provider requires reconnect for silent instruction refresh");
                    }
                    Err(err) => {
                        warn!(%err, "failed to apply silent in-place instruction refresh");
                        return;
                    }
                }
            } else {
                return;
            }
        }

        self.refresh_voice_config_from_store();
        let reconnect_cfg = build_session_config_with_mode(
            &*self.profile,
            self.runtime.store(),
            tools,
            true,
            self.runtime.prompt_clarification_mode(),
        );
        self.cancel_all_in_flight_tools();
        if let Some(mut old) = self.session.take() {
            let _ = old.close().await;
        }
        if let Some(model) = self.active_model() {
            match model.connect(&reconnect_cfg, true).await {
                Ok(new_session) => {
                    self.last_synced_instructions = reconnect_cfg.instructions;
                    self.last_synced_tools = reconnect_cfg.tools;
                    self.session_resumed = true;
                    self.session = Some(new_session);
                    self.mark_active();
                    self.emit_event(HarnessEvent::SessionUpdated {
                        provider: self.provider,
                        reconnected: true,
                        active_tools,
                    });
                }
                Err(err) => {
                    warn!(%err, "failed to reconnect session for silent instruction refresh");
                    self.runtime.set_voice_state(VoiceState::Error);
                }
            }
        }
    }

    async fn maybe_flush_pending_tools_sync(&mut self) {
        if !self.pending_tools_sync || self.session.is_none() || !self.is_voice_idle() {
            return;
        }
        self.pending_tools_sync = false;
        let tools = self.registry.active_specs();
        if tools == self.last_synced_tools {
            return;
        }
        let active_tools = tools.len();
        let supports_in_place = self
            .session
            .as_ref()
            .is_some_and(|s| s.update_support().supports_in_place());

        if supports_in_place {
            if let Some(session) = self.session.as_mut() {
                match session.update_tools(&tools).await {
                    Ok(()) => {
                        self.last_synced_tools = tools;
                        self.emit_event(HarnessEvent::SessionUpdated {
                            provider: self.provider,
                            reconnected: false,
                            active_tools,
                        });
                        return;
                    }
                    Err(VoiceError::UnsupportedSessionUpdate(_)) => {
                        debug!("provider requires reconnect for current tool update");
                    }
                    Err(err) => {
                        warn!(%err, "failed to apply in-place tool registry update");
                        return;
                    }
                }
            } else {
                return;
            }
        }

        self.refresh_voice_config_from_store();
        let cfg = build_session_config_with_mode(
            &*self.profile,
            self.runtime.store(),
            tools.clone(),
            true,
            self.runtime.prompt_clarification_mode(),
        );
        self.cancel_all_in_flight_tools();
        if let Some(mut old) = self.session.take() {
            let _ = old.close().await;
        }
        if let Some(model) = self.active_model() {
            match model.connect(&cfg, true).await {
                Ok(new_session) => {
                    self.last_synced_tools = tools;
                    self.last_synced_instructions = cfg.instructions;
                    self.pending_instructions_sync = false;
                    self.session_resumed = true;
                    self.session = Some(new_session);
                    self.mark_active();
                    self.emit_event(HarnessEvent::SessionUpdated {
                        provider: self.provider,
                        reconnected: true,
                        active_tools,
                    });
                }
                Err(err) => {
                    warn!(%err, "failed to reconnect session after tool registry change");
                    self.runtime.set_voice_state(VoiceState::Error);
                }
            }
        }
    }

    fn persist_message(
        &self,
        role: OrchestratorRole,
        text: &str,
        tool_name: Option<String>,
        tool_ok: Option<bool>,
    ) {
        let now = Utc::now().to_rfc3339();
        let msg = OrchestratorMessage {
            id: Uuid::new_v4().to_string(),
            role,
            text: text.to_string(),
            tool_name,
            tool_ok,
            provider: Some(self.provider),
            created_at: now.clone(),
            updated_at: now,
        };
        if let Err(err) = self.runtime.record_orchestrator_message(&msg) {
            warn!(%err, "failed to persist orchestrator message");
        }
    }

    fn sync_focus_transition(&mut self) {
        let current_focus = self.runtime.store().get_focus().ok().flatten();
        if is_active_focus_switch(
            self.last_focused_agent_id.as_deref(),
            current_focus.as_deref(),
        ) {
            if self.tool_runner.has_pending_inline_create_clarification() {
                debug!(
                    previous_focus = self.last_focused_agent_id.as_deref().unwrap_or(""),
                    next_focus = current_focus.as_deref().unwrap_or(""),
                    "preserving spoken transcript buffer across inline create_agent clarification spawn"
                );
            } else {
                debug!(
                    previous_focus = self.last_focused_agent_id.as_deref().unwrap_or(""),
                    next_focus = current_focus.as_deref().unwrap_or(""),
                    "clearing spoken transcript buffer on active Agent Focus switch"
                );
                self.transcript_buffer.clear();
                self.tool_runner.clear_last_dispatch();
                self.tool_runner.clear_clarification_rounds();
            }
        }
        self.last_focused_agent_id = current_focus;
    }

    async fn sync_from_runtime(&mut self) {
        self.refresh_voice_config_from_store();
        self.sync_focus_transition();
        let st = self.runtime.status();
        self.gates.set_muted(st.muted);
        self.gates.set_ptt_active(st.ptt_active);

        if st.voice_enabled != self.last_voice_enabled {
            self.last_voice_enabled = st.voice_enabled;
            if !st.voice_enabled {
                self.speech_detector.reset();
                self.sleep().await;
            } else {
                self.refresh_voice_config_from_store();
                if self.has_active_api_key() && self.session.is_none() {
                    self.wake(WakeReason::Manual).await;
                } else {
                    self.sync_voice_state_to_runtime();
                }
            }
        }

        if st.provider != self.last_runtime_provider {
            self.last_runtime_provider = st.provider;
            let next = st.provider;
            self.provider = next;
            self.awaiting_tool_response_since = None;
            self.tool_runner.clear_last_dispatch();
            self.tool_runner.clear_clarification_rounds();
            self.transcript_buffer.clear();
            self.runtime.clear_all_streaming_messages();
            let was_connected = self.session.is_some();
            if was_connected {
                if let Some(mut old) = self.session.take() {
                    let _ = old.close().await;
                }
                self.refresh_voice_config_from_store();
                if self.has_active_api_key() {
                    let _ = self.connect_session(true).await;
                } else {
                    self.sync_voice_state_to_runtime();
                }
            }
        }

        let ptt_rising = st.ptt_active && !self.last_ptt;
        self.last_ptt = st.ptt_active;
        if ptt_rising && self.last_voice_enabled && self.session.is_none() {
            self.refresh_voice_config_from_store();
            if self.has_active_api_key() {
                self.wake(WakeReason::Ptt).await;
            }
        }

        if self.session.is_some() {
            self.pending_instructions_sync = true;
            self.maybe_flush_pending_instructions_sync().await;
        }
    }

    async fn run_loop(
        &mut self,
        audio_io: Option<Box<dyn AudioIo>>,
        mut shutdown_rx: watch::Receiver<bool>,
    ) {
        let mut rev_rx = self.runtime.subscribe();
        let mut reg_rx = self.registry.subscribe();
        let mut event_rx = self.runtime.subscribe_events();
        let mut idle_tick = tokio::time::interval(self.config.idle_check_interval);

        let (mic_tx, mut mic_rx) = mpsc::channel::<Vec<u8>>(64);
        let (spk_tx, spk_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (tool_done_tx, mut tool_done_rx) = mpsc::unbounded_channel::<ToolCompletion>();
        let (progress_tx, mut progress_rx) = mpsc::channel::<ToolProgressEvent>(TOOL_PROGRESS_CAPACITY);

        let audio_shutdown = shutdown_rx.clone();
        let audio_task = if let Some(io) = audio_io {
            let gates = self.gates.clone();
            let ring = self.playback_ring.clone();
            Some(tokio::task::spawn_blocking(move || {
                run_audio_thread(io, gates, ring, mic_tx, spk_rx, audio_shutdown);
            }))
        } else {
            drop(mic_tx);
            drop(spk_rx);
            None
        };

        self.sync_from_runtime().await;
        if self.config.auto_connect && self.last_voice_enabled && self.has_active_api_key()
            && let Err(err) = self.connect_session(false).await
        {
            warn!(%err, "failed initial RealtimeSession connect; staying in standby");
            self.runtime.set_voice_state(VoiceState::Error);
        }

        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                res = rev_rx.changed() => {
                    if res.is_err() {
                        break;
                    }
                    let _ = rev_rx.borrow_and_update();
                    self.sync_from_runtime().await;
                }
                res = reg_rx.changed() => {
                    if res.is_ok() {
                        let _ = reg_rx.borrow_and_update();
                        self.pending_tools_sync = true;
                        self.maybe_flush_pending_tools_sync().await;
                    }
                }
                ev = event_rx.recv() => {
                    match ev {
                        Ok(RuntimeEvent::AttentionEnqueued { item }) => {
                            if self.session.is_some() {
                                debug!(
                                    agent = %item.agent_name,
                                    reason = item.reason.as_str(),
                                    "attention enqueued; scheduling silent idle instruction refresh"
                                );
                                self.pending_instructions_sync = true;
                                self.maybe_flush_pending_instructions_sync().await;
                            } else {
                                debug!(
                                    agent = %item.agent_name,
                                    reason = item.reason.as_str(),
                                    "attention enqueued while in standby; not waking"
                                );
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            warn!(skipped = n, "harness runtime event channel lagged");
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                Some(progress) = progress_rx.recv() => {
                    self.emit_event(HarnessEvent::ToolProgress(progress));
                }
                Some(done) = tool_done_rx.recv() => {
                    self.handle_tool_completion(done).await;
                }
                Some(pcm16) = mic_rx.recv() => {
                    self.handle_mic_frame(pcm16).await;
                }
                _ = self.visual_focus_follower.sleep_until_next(), if self.visual_focus_follower.has_pending() => {
                    self.flush_due_visual_switches().await;
                }
                _ = idle_tick.tick() => {
                    self.maybe_flush_pending_tools_sync().await;
                    self.maybe_flush_pending_instructions_sync().await;
                    let _ = self.maybe_sleep_if_idle().await;
                }
                ev_res = next_session_event(&mut self.session), if self.session.is_some() => {
                    match ev_res {
                        Ok(Some(ev)) => {
                            self.handle_model_event(ev, &spk_tx, &tool_done_tx, &progress_tx).await;
                        }
                        Ok(None) => {
                            self.session = None;
                            self.cancel_pending_visual_switches();
                            self.tool_runner.clear_clarification_rounds();
                            self.transcript_buffer.clear();
                            self.runtime.clear_all_streaming_messages();
                            self.sync_voice_state_to_runtime();
                        }
                        Err(err) => {
                            warn!(%err, "RealtimeSession error");
                            self.sleep().await;
                            self.runtime.set_voice_state(VoiceState::Error);
                        }
                    }
                }
            }
        }

        self.sleep().await;
        self.runtime.set_voice_state(VoiceState::Off);
        if let Some(handle) = audio_task {
            let _ = handle.await;
        }
    }

    async fn handle_mic_frame(&mut self, pcm16: Vec<u8>) {
        if !self.last_voice_enabled || !self.gates.should_transmit_mic() {
            self.speech_detector.reset();
            return;
        }

        let samples = pcm16_le_to_f32(&pcm16);
        let rms = compute_rms(&samples);

        if self.session.is_some() {
            if rms >= self.speech_detector.current_threshold() {
                self.mark_active();
            }
            if let Some(session) = self.session.as_mut()
                && let Err(err) = session.send_audio_pcm16(&pcm16).await
            {
                debug!(%err, "failed to send mic audio chunk");
            }
        } else {
            self.standby.pre_roll.push(pcm16);
            if !self.gates.is_muted()
                && self.has_active_api_key()
                && self.speech_detector.push_frame(&samples)
            {
                info!(
                    rms,
                    noise_floor = self.speech_detector.noise_floor(),
                    "local speech detected; waking orchestrator harness"
                );
                self.speech_detector.reset();
                self.wake(WakeReason::UnmuteSpeech).await;
            }
        }
    }

    async fn handle_tool_completion(&mut self, done: ToolCompletion) {
        self.sync_focus_transition();
        let outcome =
            self.tool_runner
                .finish_tool_call(done, &self.registry, &mut self.transcript_buffer);
        self.activity.in_flight_tool_calls = self.tool_runner.in_flight_count();
        self.mark_active();

        let (call_id, name, ok, log_text, output) = match outcome {
            CompletedToolOutcome::Cancelled { call_id, name } => {
                self.emit_event(HarnessEvent::ToolCancelled { call_id, name });
                return;
            }
            CompletedToolOutcome::Completed {
                call_id,
                name,
                ok,
                log_text,
                output,
            } => (call_id, name, ok, log_text, output),
        };

        // Single-source OrchestratorRole::Tool SQLite persistence.
        info!(
            call_id = %call_id,
            tool = %name,
            ok,
            summary = %log_text,
            "orchestrator tool call completed"
        );
        self.persist_message(
            OrchestratorRole::Tool,
            &log_text,
            Some(name.clone()),
            Some(ok),
        );
        self.emit_event(HarnessEvent::ToolCompleted {
            call_id: call_id.clone(),
            name: name.clone(),
            ok,
        });

        if let Some(session) = self.session.as_mut() {
            match session.send_tool_output(&call_id, &name, &output).await {
                Ok(()) => {
                    self.awaiting_tool_response_since = Some(Instant::now());
                }
                Err(err) => {
                    warn!(%err, tool = %name, "failed to send tool output to session");
                }
            }
        }
        self.maybe_flush_pending_tools_sync().await;
        self.maybe_flush_pending_instructions_sync().await;
    }

    async fn handle_model_event(
        &mut self,
        ev: ModelEvent,
        spk_tx: &mpsc::UnboundedSender<Vec<u8>>,
        tool_done_tx: &mpsc::UnboundedSender<ToolCompletion>,
        progress_tx: &mpsc::Sender<ToolProgressEvent>,
    ) {
        match ev {
            ModelEvent::Connected { provider, resumed } => {
                if !resumed {
                    self.runtime.set_context_usage(None);
                }
                self.mark_active();
                self.sync_voice_state_to_runtime();
                self.emit_event(HarnessEvent::Connected { provider, resumed });
            }
            ModelEvent::Disconnected { .. } => {
                self.session = None;
                self.pending_tools_sync = false;
                self.awaiting_tool_response_since = None;
                self.tool_runner.clear_last_dispatch();
                self.tool_runner.clear_clarification_rounds();
                self.cancel_all_in_flight_tools();
                self.cancel_pending_visual_switches();
                self.transcript_buffer.clear();
                self.runtime.clear_all_streaming_messages();
                self.sync_voice_state_to_runtime();
            }
            ModelEvent::SpeechStarted => {
                // Barge-in playback flush.
                self.playback_ring.flush();
                self.cancel_pending_visual_switches();
                self.awaiting_tool_response_since = None;
                self.tool_runner.clear_last_dispatch();
                self.activity.user_speaking = true;
                self.activity.output_audio_playing = false;
                self.activity.playback_ends_at_ms = 0;
                self.mark_active();
                self.runtime
                    .begin_streaming_message(OrchestratorRole::User, None);
                self.sync_voice_state_to_runtime();
            }
            ModelEvent::SpeechStopped => {
                self.activity.user_speaking = false;
                self.mark_active();
                self.sync_voice_state_to_runtime();
                self.maybe_flush_pending_tools_sync().await;
                self.maybe_flush_pending_instructions_sync().await;
            }
            ModelEvent::UserTranscriptDelta { item_id, delta } => {
                self.mark_active();
                if !delta.trim().is_empty() {
                    self.tool_runner.clear_last_dispatch();
                }
                self.transcript_buffer.push_user_delta(&delta);
                self.runtime.append_streaming_delta(
                    OrchestratorRole::User,
                    item_id.as_deref(),
                    &delta,
                );
            }
            ModelEvent::UserTranscriptCompleted {
                item_id,
                transcript,
            } => {
                self.mark_active();
                if !transcript.trim().is_empty() {
                    self.tool_runner.clear_last_dispatch();
                }
                self.transcript_buffer.complete_user_turn(&transcript);
                self.runtime
                    .finish_streaming_message(OrchestratorRole::User, item_id.as_deref());
                if !transcript.trim().is_empty() {
                    self.persist_message(OrchestratorRole::User, &transcript, None, None);
                }
            }
            ModelEvent::AssistantResponseStarted => {
                self.awaiting_tool_response_since = None;
                self.activity.assistant_responding = true;
                self.mark_active();
                self.sync_voice_state_to_runtime();
            }
            ModelEvent::AssistantAudioDelta { pcm16_24k } => {
                self.awaiting_tool_response_since = None;
                self.activity.assistant_responding = true;
                self.activity.output_audio_playing = true;
                let now = self.now_ms();
                let chunk_ms = (pcm16_24k.len() as u64 * 1000) / (REALTIME_SAMPLE_RATE as u64 * 2);
                if chunk_ms > 0 {
                    let base = self.activity.playback_ends_at_ms.max(now);
                    self.activity.playback_ends_at_ms = base.saturating_add(chunk_ms);
                }
                self.mark_active();
                let _ = spk_tx.send(pcm16_24k);
                self.sync_voice_state_to_runtime();
            }
            ModelEvent::AssistantAudioBufferStarted => {
                self.activity.output_audio_playing = true;
                self.mark_active();
                self.sync_voice_state_to_runtime();
            }
            ModelEvent::AssistantAudioBufferStopped => {
                self.activity.output_audio_playing = false;
                self.mark_active();
                self.sync_voice_state_to_runtime();
                self.maybe_flush_pending_tools_sync().await;
                self.maybe_flush_pending_instructions_sync().await;
            }
            ModelEvent::AssistantTranscriptDelta { delta } => {
                self.mark_active();
                self.runtime
                    .append_streaming_delta(OrchestratorRole::Assistant, None, &delta);
                let active_agents = self.active_agents_for_visual_focus();
                let matched = self
                    .visual_focus_follower
                    .push_delta(&delta, &active_agents);
                self.schedule_visual_switches(matched).await;
            }
            ModelEvent::AssistantTranscriptCompleted { transcript } => {
                self.mark_active();
                self.transcript_buffer.complete_assistant_turn(&transcript);
                self.runtime
                    .finish_streaming_message(OrchestratorRole::Assistant, None);
                let active_agents = self.active_agents_for_visual_focus();
                let matched = self.visual_focus_follower.flush(&active_agents);
                self.schedule_visual_switches(matched).await;
                if !transcript.trim().is_empty() {
                    self.persist_message(OrchestratorRole::Assistant, &transcript, None, None);
                }
            }
            ModelEvent::ToolCallRequested {
                call_id,
                name,
                arguments,
            } => {
                info!(call_id = %call_id, tool = %name, "orchestrator tool call requested");
                debug!(call_id = %call_id, tool = %name, args = %arguments, "orchestrator tool call arguments");
                self.mark_active();
                self.sync_focus_transition();
                self.runtime
                    .clear_streaming_message(OrchestratorRole::Assistant);
                if let Some((agent_id, dedup_output)) = self.tool_runner.match_duplicate_dispatch(
                    &name,
                    &arguments,
                    &self.registry,
                    &self.runtime,
                    self.transcript_buffer.has_user_speech(),
                ) {
                    info!(
                        call_id = %call_id,
                        tool = %name,
                        agent_id = %agent_id,
                        "deduplicated duplicate tool call without new user speech"
                    );
                    self.emit_event(HarnessEvent::ToolCompleted {
                        call_id: call_id.clone(),
                        name: name.clone(),
                        ok: true,
                    });
                    if let Some(session) = self.session.as_mut() {
                        match session
                            .send_tool_output(&call_id, &name, &dedup_output)
                            .await
                        {
                            Ok(()) => {
                                self.awaiting_tool_response_since = Some(Instant::now());
                            }
                            Err(err) => {
                                warn!(%err, tool = %name, "failed to send deduplicated tool output to session");
                            }
                        }
                    }
                    return;
                }
                self.tool_runner.spawn_tool_call(
                    call_id,
                    name,
                    arguments,
                    self.registry.clone(),
                    self.runtime.clone(),
                    &self.transcript_buffer,
                    tool_done_tx.clone(),
                    progress_tx.clone(),
                );
                self.activity.in_flight_tool_calls = self.tool_runner.in_flight_count();
            }
            ModelEvent::ToolCallCancelled { ids } => {
                self.tool_runner.cancel_ids(&ids);
            }
            ModelEvent::TurnBoundary { .. } => {
                self.awaiting_tool_response_since = None;
                self.activity.assistant_responding = false;
                self.activity.output_audio_playing = false;
                self.mark_active();
                self.runtime
                    .clear_streaming_message(OrchestratorRole::Assistant);
                self.runtime
                    .clear_empty_streaming_message(OrchestratorRole::User);
                self.maybe_flush_pending_tools_sync().await;
                self.pending_instructions_sync = true;
                self.maybe_flush_pending_instructions_sync().await;
                self.sync_voice_state_to_runtime();
            }
            ModelEvent::UsageUpdated {
                used_tokens,
                limit_tokens,
                prompt_tokens,
                response_tokens,
                total_tokens,
            } => {
                self.runtime.set_context_usage(Some(ContextUsage {
                    used_tokens,
                    limit_tokens,
                    prompt_tokens,
                    response_tokens,
                    total_tokens,
                }));
            }
            ModelEvent::Error { message } => {
                warn!(%message, "RealtimeSession reported error");
                self.awaiting_tool_response_since = None;
                self.cancel_pending_visual_switches();
                self.runtime.clear_all_streaming_messages();
                self.runtime.set_voice_state(VoiceState::Error);
            }
        }
    }
}

async fn next_session_event(
    session: &mut Option<Box<dyn RealtimeSession>>,
) -> Result<Option<ModelEvent>, hypersession_voice::VoiceError> {
    match session.as_mut() {
        Some(s) => s.next_event().await,
        None => std::future::pending().await,
    }
}

fn run_audio_thread(
    mut io: Box<dyn AudioIo>,
    gates: Arc<AudioGates>,
    playback_ring: Arc<PlaybackRingBuffer>,
    mic_tx: mpsc::Sender<Vec<u8>>,
    mut spk_rx: mpsc::UnboundedReceiver<Vec<u8>>,
    shutdown_rx: watch::Receiver<bool>,
) {
    let mut pipeline = match AudioPipeline::new(gates, playback_ring, Some(40)) {
        Ok(p) => p,
        Err(err) => {
            warn!(%err, "failed to initialize AudioPipeline");
            return;
        }
    };

    let tick = Duration::from_millis(FRAME_DURATION_MS as u64);
    let max_drift = Duration::from_millis(50);
    let mut next_tick = Instant::now();
    while !*shutdown_rx.borrow() {
        while let Ok(chunk) = spk_rx.try_recv() {
            if let Err(err) = pipeline.enqueue_playback_pcm16_24k(&chunk) {
                debug!(%err, "failed to enqueue playback PCM16");
            }
        }

        match pipeline.process_tick(io.as_mut()) {
            Ok(Some(pcm16)) => {
                let _ = mic_tx.try_send(pcm16);
            }
            Ok(None) => {}
            Err(err) => {
                debug!(%err, "audio tick failed");
            }
        }

        next_tick += tick;
        let now = Instant::now();
        if let Some(remaining) = next_tick.checked_duration_since(now) {
            std::thread::sleep(remaining);
        } else if now.duration_since(next_tick) > max_drift {
            next_tick = now;
        }
    }
}
