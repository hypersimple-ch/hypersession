use std::collections::VecDeque;

pub const DEFAULT_IDLE_SLEEP_MS: u64 = hypersession_core::config::DEFAULT_VOICE_IDLE_SLEEP_MS;
pub const SILENCE_TAIL_FRAMES: usize = 16;
pub const PRE_ROLL_FRAMES: usize = 12;
pub const WAKE_AUDIO_MAX_FRAMES: usize = 200;
pub const WAKE_RETRY_COOLDOWN_MS: u64 = 3_000;

/// Adaptive RMS-based local speech detector used during idle standby sleep
/// to wake the Realtime WebSocket without streaming silence over the network.
#[derive(Debug, Clone)]
pub struct LocalSpeechDetector {
    pub min_rms_threshold: f32,
    pub noise_floor_multiplier: f32,
    pub min_noise_floor: f32,
    pub max_noise_floor: f32,
    pub noise_alpha: f32,
    pub min_speech_frames: usize,
    noise_floor: f32,
    consecutive_speech_frames: usize,
}

impl Default for LocalSpeechDetector {
    fn default() -> Self {
        Self {
            min_rms_threshold: 0.004,
            noise_floor_multiplier: 3.0,
            min_noise_floor: 0.0004,
            max_noise_floor: 0.05,
            noise_alpha: 0.05,
            min_speech_frames: 2,
            noise_floor: 0.001,
            consecutive_speech_frames: 0,
        }
    }
}

impl LocalSpeechDetector {
    pub fn noise_floor(&self) -> f32 {
        self.noise_floor
    }

    pub fn current_threshold(&self) -> f32 {
        self.min_rms_threshold
            .max(self.noise_floor * self.noise_floor_multiplier)
    }

    pub fn reset(&mut self) {
        self.consecutive_speech_frames = 0;
    }

    /// Feed a frame of normalized `f32` audio samples.
    /// Ignores digital-zero (`rms == 0.0`) muted frames so the noise floor does not collapse.
    /// Returns `true` when sustained speech is confirmed.
    pub fn push_frame(&mut self, samples: &[f32]) -> bool {
        let rms = compute_rms(samples);
        if rms == 0.0 {
            self.consecutive_speech_frames = 0;
            return false;
        }

        let threshold = self.current_threshold();

        if rms >= threshold {
            self.consecutive_speech_frames += 1;
            self.consecutive_speech_frames >= self.min_speech_frames
        } else {
            self.consecutive_speech_frames = 0;
            let updated = (1.0 - self.noise_alpha) * self.noise_floor + self.noise_alpha * rms;
            self.noise_floor = updated.clamp(self.min_noise_floor, self.max_noise_floor);
            false
        }
    }
}

pub fn compute_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f32 = samples.iter().map(|s| s * s).sum();
    (sum_sq / samples.len() as f32).sqrt()
}

/// Tracks active Realtime turn/playback/tool state to compute when idle standby
/// sleep should disconnect the WebSocket.
#[derive(Debug, Clone, Default)]
pub struct IdleActivityTracker {
    pub user_speaking: bool,
    pub assistant_responding: bool,
    pub output_audio_playing: bool,
    pub in_flight_tool_calls: usize,
    pub playback_ends_at_ms: u64,
}

impl IdleActivityTracker {
    pub fn is_busy(&self, now_ms: u64) -> bool {
        self.user_speaking
            || self.assistant_responding
            || self.output_audio_playing
            || self.in_flight_tool_calls > 0
            || self.playback_ends_at_ms > now_ms
    }

    pub fn next_sleep_delay_ms(&self, now_ms: u64, idle_sleep_ms: u64) -> Option<u64> {
        if idle_sleep_ms == 0 {
            return None;
        }
        if self.user_speaking
            || self.assistant_responding
            || self.output_audio_playing
            || self.in_flight_tool_calls > 0
        {
            return None;
        }
        let remaining_playback = self.playback_ends_at_ms.saturating_sub(now_ms);
        Some(remaining_playback.saturating_add(idle_sleep_ms))
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Bounded ring buffer of recent encoded audio frames retained while sleeping
/// (pre-roll) or waking so opening syllables are never clipped.
#[derive(Debug, Clone)]
pub struct FrameRingBuffer<T> {
    buf: VecDeque<T>,
    capacity: usize,
}

impl<T> FrameRingBuffer<T> {
    pub fn new(capacity: usize) -> Self {
        Self {
            buf: VecDeque::with_capacity(capacity.max(1)),
            capacity: capacity.max(1),
        }
    }

    pub fn push(&mut self, item: T) {
        if self.buf.len() >= self.capacity {
            self.buf.pop_front();
        }
        self.buf.push_back(item);
    }

    pub fn drain_all(&mut self) -> Vec<T> {
        self.buf.drain(..).collect()
    }

    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    pub fn clear(&mut self) {
        self.buf.clear();
    }
}

/// Wake triggers accepted when transitioning out of idle standby.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WakeReason {
    Ptt,
    UnmuteSpeech,
    PendingAttention,
    TextMessage,
    Manual,
}

/// Queues kept while waking so audio, silent context syncs, text messages, and
/// Turn Boundary prompts flush in the exact legacy order after WS reconnect:
/// `wake_audio_buffer` -> `pending_silent_syncs` -> `pending_text_messages` -> `pending_turn_boundary_prompt`.
#[derive(Debug)]
pub struct StandbyQueues {
    pub pre_roll: FrameRingBuffer<Vec<u8>>,
    pub wake_audio: FrameRingBuffer<Vec<u8>>,
    pub pending_silent_syncs: VecDeque<String>,
    pub pending_text_messages: VecDeque<String>,
    pub pending_turn_boundary_prompt: Option<String>,
}

impl Default for StandbyQueues {
    fn default() -> Self {
        Self {
            pre_roll: FrameRingBuffer::new(PRE_ROLL_FRAMES),
            wake_audio: FrameRingBuffer::new(WAKE_AUDIO_MAX_FRAMES),
            pending_silent_syncs: VecDeque::new(),
            pending_text_messages: VecDeque::new(),
            pending_turn_boundary_prompt: None,
        }
    }
}

impl StandbyQueues {
    pub fn seed_wake_audio_from_pre_roll(&mut self) {
        for frame in self.pre_roll.drain_all() {
            self.wake_audio.push(frame);
        }
    }

    pub fn clear_audio(&mut self) {
        self.pre_roll.clear();
        self.wake_audio.clear();
    }
}
