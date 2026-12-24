use std::sync::Arc;
use std::time::{Duration, Instant};

use hypersession_core::{
    AppConfig, OrchestratorRole, TurnBoundaryDecision, VoiceProvider, VoiceState,
};
use hypersession_voice::{
    AudioGates, AudioIo, AudioPipeline, FRAME_DURATION_MS, LocalSpeechDetector,
    PlaybackRingBuffer, ProviderEndpointConfig, RealtimeEvent, RealtimeVoiceEngine, WakeReason,
    compute_rms, open_default_audio_or_null, pcm16_le_to_f32,
};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::{DaemonRuntime, OrchestratorToolExecutor, RuntimeEvent};

const AUDIO_RING_CAPACITY: usize = 48_000 * 30;
const IDLE_CHECK_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Debug, Clone)]
pub struct VoiceBridgeConfig {
    pub elevenlabs: ProviderEndpointConfig,
    pub openai: ProviderEndpointConfig,
    pub gemini: ProviderEndpointConfig,
    pub initial_provider: VoiceProvider,
    pub idle_sleep_ms: u64,
    /// When true, connect immediately on start (when API key is present).
    /// When false, start in Standby and wake on PTT, speech, or pending attention.
    pub auto_connect: bool,
    /// When true, run the 10ms `AudioPipeline` loop using `open_default_audio_or_null()`.
    pub enable_audio_io: bool,
}

impl VoiceBridgeConfig {
    pub fn from_app_config(cfg: &AppConfig) -> Self {
        Self {
            elevenlabs: ProviderEndpointConfig::from_app_config(cfg, VoiceProvider::Elevenlabs),
            openai: ProviderEndpointConfig::from_app_config(cfg, VoiceProvider::Openai),
            gemini: ProviderEndpointConfig::from_app_config(cfg, VoiceProvider::Gemini),
            initial_provider: cfg.voice_provider,
            idle_sleep_ms: cfg.voice_idle_sleep_ms,
            auto_connect: false,
            enable_audio_io: true,
        }
    }
}

pub struct VoiceBridgeHandle {
    shutdown_tx: Option<watch::Sender<bool>>,
    task: Option<JoinHandle<()>>,
}

impl VoiceBridgeHandle {
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for VoiceBridgeHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
    }
}

/// Bridges `RealtimeVoiceEngine`, `AudioGates` / `AudioPipeline`, and `DaemonRuntime`:
/// - executes Realtime WS tool calls via `OrchestratorToolExecutor` and returns results
/// - drains Attention Queue on `response.done` (without tool calls) or when idle and
///   `RuntimeEvent::AttentionEnqueued` arrives
/// - injects silent context updates on `RuntimeEvent::SilentContextSync` without triggering speech
/// - synchronizes mute / PTT / voice toggle / provider switch from `ctl` + TUI into
///   `AudioGates` and `RealtimeVoiceEngine`, keeping `DaemonStatus` live for the TUI
pub struct VoiceBridge {
    runtime: Arc<DaemonRuntime>,
    executor: OrchestratorToolExecutor,
    engine: RealtimeVoiceEngine,
    gates: Arc<AudioGates>,
    playback_ring: Arc<PlaybackRingBuffer>,
    speech_detector: LocalSpeechDetector,
    enable_audio_io: bool,
    auto_connect: bool,
    last_provider: VoiceProvider,
    last_voice_enabled: bool,
    last_ptt: bool,
}

impl VoiceBridge {
    pub fn new(runtime: Arc<DaemonRuntime>, config: VoiceBridgeConfig) -> Self {
        let initial_status = runtime.status();
        let gates = Arc::new(AudioGates::new(initial_status.muted));
        gates.set_ptt_active(initial_status.ptt_active);
        let playback_ring = Arc::new(PlaybackRingBuffer::new(AUDIO_RING_CAPACITY));
        let engine = RealtimeVoiceEngine::new(
            config.initial_provider,
            config.elevenlabs,
            config.openai,
            config.gemini,
            config.idle_sleep_ms,
        )
        .with_playback_ring(playback_ring.clone())
        .with_store(runtime.store().clone());

        Self {
            executor: OrchestratorToolExecutor::new(runtime.clone()),
            runtime,
            engine,
            gates,
            playback_ring,
            speech_detector: LocalSpeechDetector::default(),
            enable_audio_io: config.enable_audio_io,
            auto_connect: config.auto_connect,
            last_provider: initial_status.provider,
            last_voice_enabled: initial_status.voice_enabled,
            last_ptt: initial_status.ptt_active,
        }
    }

    pub fn gates(&self) -> &Arc<AudioGates> {
        &self.gates
    }

    pub fn playback_ring(&self) -> &Arc<PlaybackRingBuffer> {
        &self.playback_ring
    }

    /// Spawns the bridge loop on Tokio using hardware audio (falling back gracefully to `NullAudioIo`).
    pub fn spawn(self) -> VoiceBridgeHandle {
        let (audio_io, aec_enabled) = if self.enable_audio_io {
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

    /// Spawns the bridge loop with an injected `AudioIo` seam (used by end-to-end tests).
    pub fn spawn_with_audio(
        mut self,
        audio_io: Option<Box<dyn AudioIo>>,
        aec_enabled: bool,
    ) -> VoiceBridgeHandle {
        self.runtime.set_aec_enabled(aec_enabled);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let task = tokio::spawn(async move {
            self.run_loop(audio_io, shutdown_rx).await;
        });
        VoiceBridgeHandle {
            shutdown_tx: Some(shutdown_tx),
            task: Some(task),
        }
    }

    async fn run_loop(
        &mut self,
        audio_io: Option<Box<dyn AudioIo>>,
        mut shutdown_rx: watch::Receiver<bool>,
    ) {
        let mut rev_rx = self.runtime.subscribe();
        let mut event_rx = self.runtime.subscribe_events();
        let mut idle_tick = tokio::time::interval(IDLE_CHECK_INTERVAL);

        // Optional audio pipeline running on a dedicated OS/blocking thread so the
        // 10ms AEC3 + resampler loop never stalls async WS/tool I/O.
        let (mic_tx, mut mic_rx) = mpsc::channel::<Vec<u8>>(64);
        let (spk_tx, spk_rx) = mpsc::unbounded_channel::<Vec<u8>>();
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

        // Initial state sync
        self.sync_from_runtime().await;
        if self.auto_connect && self.last_voice_enabled {
            self.engine.refresh_config_from_store();
            if self.engine.has_active_api_key() {
                if let Err(err) = self.engine.connect(false).await {
                    warn!(%err, "failed initial Realtime WS connect; staying in standby");
                    self.runtime.set_voice_state(VoiceState::Error);
                } else {
                    self.runtime.set_voice_state(self.engine.state());
                }
            }
        }

        let mut mic_frames: u64 = 0;
        let mut mic_peak_rms: f32 = 0.0;

        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                _ = rev_rx.changed() => {
                    let _ = rev_rx.borrow_and_update();
                    self.sync_from_runtime().await;
                }
                ev = event_rx.recv() => {
                    match ev {
                        Ok(RuntimeEvent::SilentContextSync { text, .. }) => {
                            if let Err(err) = self.engine.send_silent_context(&text).await {
                                debug!(%err, "failed to inject silent context sync");
                            }
                        }
                        Ok(RuntimeEvent::AttentionEnqueued { .. }) => {
                            if self.is_voice_idle()
                                && self.last_voice_enabled
                                && self.can_announce_by_voice()
                            {
                                self.drain_and_announce().await;
                            }
                        }
                        Ok(RuntimeEvent::TurnBoundary { .. }) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                            warn!(skipped = n, "voice bridge runtime event channel lagged");
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
                Some(pcm16) = mic_rx.recv() => {
                    mic_frames += 1;
                    let samples = pcm16_le_to_f32(&pcm16);
                    let rms = compute_rms(&samples);
                    if rms > mic_peak_rms {
                        mic_peak_rms = rms;
                    }
                    if mic_frames.is_multiple_of(100) {
                        debug!(
                            frames = mic_frames,
                            peak_rms = mic_peak_rms,
                            noise_floor = self.speech_detector.noise_floor(),
                            min_rms_threshold = self.speech_detector.min_rms_threshold,
                            connected = self.engine.is_connected(),
                            muted = self.gates.is_muted(),
                            ptt = self.gates.is_ptt_active(),
                            "mic audio heartbeat"
                        );
                        mic_peak_rms = 0.0;
                    }
                    if self.last_voice_enabled && self.gates.should_transmit_mic() {
                        if !self.engine.is_connected() {
                            if let Err(err) = self.engine.send_audio_pcm16(&pcm16).await {
                                debug!(%err, "failed to buffer pre-roll mic audio chunk");
                            }
                            if !self.gates.is_muted() && self.speech_detector.push_frame(&samples) {
                                self.engine.refresh_config_from_store();
                                if self.engine.has_active_api_key() {
                                    info!(rms, noise_floor = self.speech_detector.noise_floor(), "local speech detected; waking voice engine");
                                    self.speech_detector.reset();
                                    if let Err(err) = self.engine.wake(WakeReason::UnmuteSpeech).await {
                                        warn!(%err, "failed to wake voice engine on unmuted speech");
                                        self.runtime.set_voice_state(VoiceState::Error);
                                    } else {
                                        self.sync_voice_state_to_runtime();
                                    }
                                }
                            }
                        } else if let Err(err) = self.engine.send_audio_pcm16(&pcm16).await {
                            debug!(%err, "failed to send mic audio chunk");
                        }
                    } else {
                        self.speech_detector.reset();
                    }
                }
                _ = idle_tick.tick() => {
                    if self.engine.maybe_sleep_if_idle().await {
                        self.sync_voice_state_to_runtime();
                    }
                }
                poll_res = self.engine.poll_once(), if self.engine.is_connected() => {
                    match poll_res {
                        Ok(Some(events)) => {
                            self.handle_realtime_events(events, &spk_tx).await;
                        }
                        Ok(None) => {
                            self.sync_voice_state_to_runtime();
                        }
                        Err(err) => {
                            warn!(%err, "Realtime WS error");
                            self.engine.sleep().await;
                            self.runtime.clear_all_streaming_messages();
                            self.runtime.set_voice_state(VoiceState::Error);
                        }
                    }
                }
            }
        }

        self.engine.sleep().await;
        self.runtime.clear_all_streaming_messages();
        self.runtime.set_voice_state(VoiceState::Off);
        if let Some(handle) = audio_task {
            let _ = handle.await;
        }
    }

    fn is_voice_idle(&self) -> bool {
        let act = self.engine.activity();
        !act.user_speaking
            && !act.assistant_responding
            && !act.output_audio_playing
            && act.in_flight_tool_calls == 0
    }

    fn can_announce_by_voice(&self) -> bool {
        self.engine.is_connected() || self.engine.has_active_api_key()
    }

    fn sync_voice_state_to_runtime(&self) {
        let next = if !self.last_voice_enabled {
            VoiceState::Off
        } else {
            self.engine.state()
        };
        self.runtime.set_voice_state(next);
    }

    async fn sync_from_runtime(&mut self) {
        let st = self.runtime.status();
        self.gates.set_muted(st.muted);
        self.gates.set_ptt_active(st.ptt_active);

        if st.voice_enabled != self.last_voice_enabled {
            self.last_voice_enabled = st.voice_enabled;
            if !st.voice_enabled {
                self.speech_detector.reset();
                self.engine.sleep().await;
                self.runtime.clear_all_streaming_messages();
                self.runtime.set_voice_state(VoiceState::Off);
            } else if !self.engine.is_connected() {
                self.engine.refresh_config_from_store();
                if self.engine.has_active_api_key() {
                    if let Err(err) = self.engine.wake(WakeReason::Manual).await {
                        warn!(%err, "failed to wake voice engine on voice toggle");
                        self.runtime.set_voice_state(VoiceState::Error);
                    } else {
                        self.sync_voice_state_to_runtime();
                    }
                } else {
                    self.runtime.set_voice_state(self.engine.state());
                }
            } else {
                self.runtime.set_voice_state(self.engine.state());
            }
        }

        if st.provider != self.last_provider {
            let next = st.provider;
            self.last_provider = next;
            self.runtime.clear_all_streaming_messages();
            self.engine.refresh_config_from_store();
            if self.engine.has_api_key(next) || !self.engine.is_connected() {
                if let Err(err) = self.engine.switch_provider(next).await {
                    warn!(%err, provider = next.as_str(), "failed to switch voice provider");
                    self.runtime.set_voice_state(VoiceState::Error);
                } else {
                    self.sync_voice_state_to_runtime();
                }
            } else {
                warn!(provider = next.as_str(), "no API key for switched provider; sleeping");
                self.engine.sleep().await;
                self.runtime.set_voice_state(VoiceState::Standby);
            }
        }

        let ptt_rising = st.ptt_active && !self.last_ptt;
        self.last_ptt = st.ptt_active;
        if ptt_rising && self.last_voice_enabled && !self.engine.is_connected() {
            self.engine.refresh_config_from_store();
            if self.engine.has_active_api_key() {
                if let Err(err) = self.engine.wake(WakeReason::Ptt).await {
                    warn!(%err, "failed to wake voice engine on PTT");
                    self.runtime.set_voice_state(VoiceState::Error);
                } else {
                    self.sync_voice_state_to_runtime();
                }
            }
        }
    }

    async fn handle_realtime_events(
        &mut self,
        events: Vec<RealtimeEvent>,
        spk_tx: &mpsc::UnboundedSender<Vec<u8>>,
    ) {
        for ev in events {
            match ev {
                RealtimeEvent::AssistantAudioDelta { pcm16_24k } => {
                    let _ = spk_tx.send(pcm16_24k);
                    self.sync_voice_state_to_runtime();
                }
                RealtimeEvent::ToolCallRequested {
                    call_id,
                    name,
                    arguments,
                } => {
                    self.runtime
                        .clear_streaming_message(OrchestratorRole::Assistant);
                    let output = self.executor.execute(&name, &arguments).await;
                    let ok = output.get("ok").and_then(serde_json::Value::as_bool).unwrap_or(false);
                    // OrchestratorToolExecutor already persists the single SQLite Tool row.
                    if let Err(err) = self
                        .engine
                        .send_tool_output_with_log(&call_id, &name, ok, &output, false)
                        .await
                    {
                        warn!(%err, tool = %name, "failed to send tool output to Realtime WS");
                    }
                }
                RealtimeEvent::TurnBoundary { .. } => {
                    self.runtime
                        .clear_streaming_message(OrchestratorRole::Assistant);
                    self.runtime
                        .clear_empty_streaming_message(OrchestratorRole::User);
                    if self.last_voice_enabled {
                        self.drain_and_announce().await;
                    }
                    self.sync_voice_state_to_runtime();
                }
                RealtimeEvent::SpeechStarted => {
                    info!("realtime: user speech started");
                    self.runtime
                        .begin_streaming_message(OrchestratorRole::User, None);
                    self.sync_voice_state_to_runtime();
                }
                RealtimeEvent::SpeechStopped => {
                    info!("realtime: user speech stopped");
                    self.sync_voice_state_to_runtime();
                }
                RealtimeEvent::UserTranscriptDelta { item_id, delta } => {
                    self.runtime.append_streaming_delta(
                        OrchestratorRole::User,
                        item_id.as_deref(),
                        &delta,
                    );
                }
                RealtimeEvent::UserTranscriptCompleted {
                    item_id,
                    transcript,
                } => {
                    info!(%transcript, "realtime: user transcript");
                    self.runtime
                        .finish_streaming_message(OrchestratorRole::User, item_id.as_deref());
                }
                RealtimeEvent::AssistantTranscriptDelta { delta } => {
                    self.runtime.append_streaming_delta(
                        OrchestratorRole::Assistant,
                        None,
                        &delta,
                    );
                }
                RealtimeEvent::AssistantTranscriptCompleted { transcript } => {
                    info!(%transcript, "realtime: assistant transcript");
                    self.runtime
                        .finish_streaming_message(OrchestratorRole::Assistant, None);
                }
                RealtimeEvent::Connected { provider, resumed } => {
                    info!(provider = provider.as_str(), resumed, "realtime: connected");
                    self.sync_voice_state_to_runtime();
                }
                RealtimeEvent::Disconnected { provider, reason } => {
                    warn!(provider = provider.as_str(), %reason, "realtime: disconnected");
                    self.runtime.clear_all_streaming_messages();
                    self.sync_voice_state_to_runtime();
                }
                RealtimeEvent::Slept { provider } => {
                    info!(provider = provider.as_str(), "realtime: slept");
                    self.runtime.clear_all_streaming_messages();
                    self.sync_voice_state_to_runtime();
                }
                RealtimeEvent::Error { message } => {
                    warn!(%message, "Realtime server error");
                    self.runtime.clear_all_streaming_messages();
                    self.runtime.set_voice_state(VoiceState::Error);
                }
            }
        }
    }

    async fn drain_and_announce(&mut self) {
        if !self.can_announce_by_voice() {
            debug!("skipping Turn Boundary drain (voice disconnected with no API key configured)");
            return;
        }
        match self.runtime.drain_attention_queue().await {
            Ok((TurnBoundaryDecision::None, _)) => {}
            Ok((_decision, Some(prompt))) => {
                if let Err(err) = self.engine.send_turn_boundary_prompt(&prompt).await {
                    warn!(%err, "failed to send Turn Boundary prompt to Realtime WS");
                    self.runtime.set_voice_state(VoiceState::Error);
                } else {
                    self.sync_voice_state_to_runtime();
                }
            }
            Ok((_, None)) => {}
            Err(err) => {
                warn!(%err, "failed to drain attention queue at Turn Boundary");
            }
        }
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
