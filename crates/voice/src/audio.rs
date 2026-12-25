use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use aec3::nodes::audio::AudioFormat;
use aec3::pipelines::linear::{self, LinearPipeline};
use audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Resampler};
use thiserror::Error;

pub const INTERNAL_SAMPLE_RATE: u32 = 48_000;
pub const REALTIME_SAMPLE_RATE: u32 = 24_000;
pub const FRAME_DURATION_MS: usize = 10;
pub const FRAME_48K_SAMPLES: usize = (INTERNAL_SAMPLE_RATE as usize * FRAME_DURATION_MS) / 1000; // 480
pub const FRAME_24K_SAMPLES: usize = (REALTIME_SAMPLE_RATE as usize * FRAME_DURATION_MS) / 1000; // 240

#[derive(Debug, Error)]
pub enum AudioError {
    #[error("no audio input device available")]
    NoInputDevice,
    #[error("no audio output device available")]
    NoOutputDevice,
    #[error("audio stream error: {0}")]
    Stream(String),
    #[error("AEC pipeline error: {0}")]
    Aec(String),
    #[error("resampler error: {0}")]
    Resample(String),
    #[error("invalid frame length: expected {expected}, got {actual}")]
    InvalidFrameLength { expected: usize, actual: usize },
}

/// Testing seam abstracting raw hardware capture/playback (`cpal` on Linux).
pub trait AudioIo: Send + Sync {
    fn sample_rate(&self) -> u32;
    fn read_capture(&mut self, out: &mut [f32]) -> Result<usize, AudioError>;
    fn write_playback(&mut self, samples: &[f32]) -> Result<usize, AudioError>;
    fn flush_playback(&mut self) -> Result<(), AudioError>;
}

/// Lock-free atomic mute & Push-To-Talk gates shared between control commands,
/// TUI keybindings, and the real-time audio loop.
#[derive(Debug, Default)]
pub struct AudioGates {
    muted: AtomicBool,
    ptt_active: AtomicBool,
}

impl AudioGates {
    pub fn new(muted: bool) -> Self {
        Self {
            muted: AtomicBool::new(muted),
            ptt_active: AtomicBool::new(false),
        }
    }

    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Acquire)
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Release);
    }

    pub fn toggle_mute(&self) -> bool {
        let prev = self.muted.fetch_xor(true, Ordering::AcqRel);
        !prev
    }

    pub fn is_ptt_active(&self) -> bool {
        self.ptt_active.load(Ordering::Acquire)
    }

    pub fn set_ptt_active(&self, active: bool) {
        self.ptt_active.store(active, Ordering::Release);
    }

    pub fn toggle_ptt(&self) -> bool {
        let prev = self.ptt_active.fetch_xor(true, Ordering::AcqRel);
        !prev
    }

    /// Returns `true` when mic audio should be transmitted to the Realtime API.
    /// Muted suppresses mic transmission unless Push-To-Talk is actively held/toggled.
    pub fn should_transmit_mic(&self) -> bool {
        !self.is_muted() || self.is_ptt_active()
    }
}

/// Interruptible playback ring buffer storing 48kHz mono `f32` samples.
/// Calling `flush()` immediately clears all queued audio (used on barge-in).
#[derive(Debug)]
pub struct PlaybackRingBuffer {
    inner: Mutex<VecDeque<f32>>,
    capacity: usize,
}

impl PlaybackRingBuffer {
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(VecDeque::with_capacity(capacity.min(48_000 * 10))),
            capacity: capacity.max(1),
        }
    }

    pub fn push(&self, samples: &[f32]) -> usize {
        let mut buf = self.inner.lock().expect("playback ring lock poisoned");
        let mut written = 0;
        for &s in samples {
            if buf.len() >= self.capacity {
                buf.pop_front();
            }
            buf.push_back(s);
            written += 1;
        }
        written
    }

    /// Pops up to `out.len()` samples, zero-filling the remainder if underflowing.
    /// Returns the number of real samples popped (excluding silence padding).
    pub fn pop_into(&self, out: &mut [f32]) -> usize {
        let mut buf = self.inner.lock().expect("playback ring lock poisoned");
        let count = out.len().min(buf.len());
        for slot in out.iter_mut().take(count) {
            *slot = buf.pop_front().unwrap_or(0.0);
        }
        if count < out.len() {
            out[count..].fill(0.0);
        }
        count
    }

    pub fn flush(&self) -> usize {
        let mut buf = self.inner.lock().expect("playback ring lock poisoned");
        let dropped = buf.len();
        buf.clear();
        dropped
    }

    pub fn len(&self) -> usize {
        self.inner.lock().expect("playback ring lock poisoned").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the buffered playback duration in milliseconds at `INTERNAL_SAMPLE_RATE` (48kHz).
    pub fn buffered_ms(&self) -> u64 {
        (self.len() as u64 * 1000) / INTERNAL_SAMPLE_RATE as u64
    }
}

/// Pure-Rust AEC3 processor running on 10ms 48kHz mono `f32` frames (480 samples).
/// Always feed render/playback reference frames via `feed_render_frame` before
/// calling `process_capture_frame`.
pub struct Aec3Processor {
    pipeline: LinearPipeline,
    scratch_out: Vec<f32>,
}

impl Aec3Processor {
    pub fn new(initial_delay_ms: Option<i32>) -> Result<Self, AudioError> {
        let format = AudioFormat::ten_ms(INTERNAL_SAMPLE_RATE, 1);
        let mut builder = linear::builder(format, format)
            .enable_high_pass_filter(true)
            .enable_noise_suppression(true)
            .enable_gain_controller2(true)
            .enable_post_filter(true);
        if let Some(delay_ms) = initial_delay_ms {
            builder = builder.initial_delay_ms(delay_ms);
        }
        let pipeline = builder
            .build()
            .map_err(|e| AudioError::Aec(e.to_string()))?;
        Ok(Self {
            pipeline,
            scratch_out: vec![0.0; FRAME_48K_SAMPLES],
        })
    }

    pub fn set_delay_ms(&mut self, delay_ms: i32) -> Result<(), AudioError> {
        self.pipeline
            .set_delay_ms(delay_ms)
            .map_err(|e| AudioError::Aec(e.to_string()))
    }

    pub fn reset(&mut self) -> Result<(), AudioError> {
        self.pipeline
            .reset_aec3()
            .map_err(|e| AudioError::Aec(e.to_string()))
    }

    pub fn feed_render_frame(&mut self, render_48k: &[f32]) -> Result<(), AudioError> {
        if render_48k.len() != FRAME_48K_SAMPLES {
            return Err(AudioError::InvalidFrameLength {
                expected: FRAME_48K_SAMPLES,
                actual: render_48k.len(),
            });
        }
        self.pipeline
            .handle_render_frame(render_48k)
            .map_err(|e| AudioError::Aec(e.to_string()))
    }

    pub fn process_capture_frame(
        &mut self,
        capture_48k: &[f32],
        out_48k: &mut [f32],
    ) -> Result<bool, AudioError> {
        if capture_48k.len() != FRAME_48K_SAMPLES {
            return Err(AudioError::InvalidFrameLength {
                expected: FRAME_48K_SAMPLES,
                actual: capture_48k.len(),
            });
        }
        if out_48k.len() != FRAME_48K_SAMPLES {
            return Err(AudioError::InvalidFrameLength {
                expected: FRAME_48K_SAMPLES,
                actual: out_48k.len(),
            });
        }
        let produced = self
            .pipeline
            .process_capture_frame(capture_48k, &mut self.scratch_out)
            .map_err(|e| AudioError::Aec(e.to_string()))?;
        if produced {
            out_48k.copy_from_slice(&self.scratch_out);
        } else {
            out_48k.fill(0.0);
        }
        Ok(produced)
    }
}

/// Synchronous FFT resampler converting between 48kHz (`f32`) and 24kHz (`f32` / PCM16 LE).
pub struct AudioResampler {
    down_48_to_24: Fft<f32>,
    up_24_to_48: Fft<f32>,
    down_in_buf: Vec<f32>,
    down_out_buf: Vec<f32>,
    up_in_buf: Vec<f32>,
    up_out_buf: Vec<f32>,
}

impl AudioResampler {
    pub fn new() -> Result<Self, AudioError> {
        let down_48_to_24 = Fft::<f32>::new(
            INTERNAL_SAMPLE_RATE as usize,
            REALTIME_SAMPLE_RATE as usize,
            FRAME_48K_SAMPLES,
            1,
            FixedSync::Both,
        )
        .map_err(|e| AudioError::Resample(e.to_string()))?;

        let up_24_to_48 = Fft::<f32>::new(
            REALTIME_SAMPLE_RATE as usize,
            INTERNAL_SAMPLE_RATE as usize,
            FRAME_24K_SAMPLES,
            1,
            FixedSync::Both,
        )
        .map_err(|e| AudioError::Resample(e.to_string()))?;

        let down_in_len = down_48_to_24.input_frames_next();
        let down_out_len = down_48_to_24.output_frames_next();
        let up_in_len = up_24_to_48.input_frames_next();
        let up_out_len = up_24_to_48.output_frames_next();

        Ok(Self {
            down_48_to_24,
            up_24_to_48,
            down_in_buf: Vec::with_capacity(down_in_len * 2),
            down_out_buf: vec![0.0; down_out_len],
            up_in_buf: Vec::with_capacity(up_in_len * 2),
            up_out_buf: vec![0.0; up_out_len],
        })
    }

    pub fn down_chunk_in(&self) -> usize {
        self.down_48_to_24.input_frames_next()
    }

    pub fn down_chunk_out(&self) -> usize {
        self.down_48_to_24.output_frames_next()
    }

    pub fn up_chunk_in(&self) -> usize {
        self.up_24_to_48.input_frames_next()
    }

    pub fn up_chunk_out(&self) -> usize {
        self.up_24_to_48.output_frames_next()
    }

    /// Push 48kHz mono `f32` samples and return zero or more resampled 24kHz `f32` samples.
    pub fn downsample_48k_to_24k(&mut self, samples_48k: &[f32]) -> Result<Vec<f32>, AudioError> {
        self.down_in_buf.extend_from_slice(samples_48k);
        let chunk_in = self.down_48_to_24.input_frames_next();
        let chunk_out = self.down_48_to_24.output_frames_next();
        let mut out = Vec::new();
        while self.down_in_buf.len() >= chunk_in {
            let input_adapter = InterleavedSlice::new(&self.down_in_buf[..chunk_in], 1, chunk_in)
                .map_err(|e| AudioError::Resample(e.to_string()))?;
            let mut output_adapter =
                InterleavedSlice::new_mut(&mut self.down_out_buf[..chunk_out], 1, chunk_out)
                    .map_err(|e| AudioError::Resample(e.to_string()))?;
            self.down_48_to_24
                .process_into_buffer(&input_adapter, &mut output_adapter, None)
                .map_err(|e| AudioError::Resample(e.to_string()))?;
            out.extend_from_slice(&self.down_out_buf[..chunk_out]);
            self.down_in_buf.drain(..chunk_in);
        }
        Ok(out)
    }

    /// Push 24kHz mono `f32` samples and return zero or more resampled 48kHz `f32` samples.
    pub fn upsample_24k_to_48k(&mut self, samples_24k: &[f32]) -> Result<Vec<f32>, AudioError> {
        self.up_in_buf.extend_from_slice(samples_24k);
        let chunk_in = self.up_24_to_48.input_frames_next();
        let chunk_out = self.up_24_to_48.output_frames_next();
        let mut out = Vec::new();
        while self.up_in_buf.len() >= chunk_in {
            let input_adapter = InterleavedSlice::new(&self.up_in_buf[..chunk_in], 1, chunk_in)
                .map_err(|e| AudioError::Resample(e.to_string()))?;
            let mut output_adapter =
                InterleavedSlice::new_mut(&mut self.up_out_buf[..chunk_out], 1, chunk_out)
                    .map_err(|e| AudioError::Resample(e.to_string()))?;
            self.up_24_to_48
                .process_into_buffer(&input_adapter, &mut output_adapter, None)
                .map_err(|e| AudioError::Resample(e.to_string()))?;
            out.extend_from_slice(&self.up_out_buf[..chunk_out]);
            self.up_in_buf.drain(..chunk_in);
        }
        Ok(out)
    }
}

pub fn f32_to_pcm16_le(samples: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        let clamped = s.clamp(-1.0, 1.0);
        let q = (clamped * i16::MAX as f32).round() as i16;
        out.extend_from_slice(&q.to_le_bytes());
    }
    out
}

pub fn pcm16_le_to_f32(bytes: &[u8]) -> Vec<f32> {
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for chunk in bytes.chunks_exact(2) {
        let s = i16::from_le_bytes([chunk[0], chunk[1]]);
        out.push(s as f32 / 32_768.0);
    }
    out
}

/// Complete 10ms 48kHz audio processing pipeline combining:
/// - interruptible playback ring buffer (flushed on barge-in)
/// - embedded pure-Rust `aec3` (render reference fed before capture cancellation)
/// - `rubato` 48kHz↔24kHz PCM16 resampling
/// - lock-free atomic mute / Push-To-Talk gates
pub struct AudioPipeline {
    aec: Aec3Processor,
    resampler: AudioResampler,
    gates: Arc<AudioGates>,
    playback_ring: Arc<PlaybackRingBuffer>,
    render_frame: Vec<f32>,
    capture_frame: Vec<f32>,
    aec_out_frame: Vec<f32>,
}

impl AudioPipeline {
    pub fn new(
        gates: Arc<AudioGates>,
        playback_ring: Arc<PlaybackRingBuffer>,
        initial_delay_ms: Option<i32>,
    ) -> Result<Self, AudioError> {
        Ok(Self {
            aec: Aec3Processor::new(initial_delay_ms)?,
            resampler: AudioResampler::new()?,
            gates,
            playback_ring,
            render_frame: vec![0.0; FRAME_48K_SAMPLES],
            capture_frame: vec![0.0; FRAME_48K_SAMPLES],
            aec_out_frame: vec![0.0; FRAME_48K_SAMPLES],
        })
    }

    pub fn gates(&self) -> &Arc<AudioGates> {
        &self.gates
    }

    pub fn playback_ring(&self) -> &Arc<PlaybackRingBuffer> {
        &self.playback_ring
    }

    /// Enqueue incoming Realtime 24kHz PCM16 LE audio onto the 48kHz playback ring buffer.
    pub fn enqueue_playback_pcm16_24k(&mut self, pcm16_le: &[u8]) -> Result<usize, AudioError> {
        let samples_24k = pcm16_le_to_f32(pcm16_le);
        let samples_48k = self.resampler.upsample_24k_to_48k(&samples_24k)?;
        Ok(self.playback_ring.push(&samples_48k))
    }

    /// Flush all queued playback immediately (barge-in).
    pub fn flush_playback(&self) -> usize {
        self.playback_ring.flush()
    }

    /// Process a single 10ms tick through the provided `AudioIo` seam:
    /// 1. Pop next 48kHz render frame from `playback_ring` and write to speaker.
    /// 2. Feed that render frame to AEC3 as far-end reference BEFORE capture.
    /// 3. Read a 10ms capture frame from mic and run AEC3 cancellation.
    /// 4. Resample clean 48kHz capture to 24kHz PCM16 LE, returning `Some(bytes)`
    ///    only if `gates.should_transmit_mic()` is true and a full chunk is ready.
    pub fn process_tick(&mut self, io: &mut dyn AudioIo) -> Result<Option<Vec<u8>>, AudioError> {
        self.playback_ring.pop_into(&mut self.render_frame);
        let _ = io.write_playback(&self.render_frame)?;
        self.aec.feed_render_frame(&self.render_frame)?;

        let read = io.read_capture(&mut self.capture_frame)?;
        if read < FRAME_48K_SAMPLES {
            self.capture_frame[read..].fill(0.0);
        }

        let produced = self
            .aec
            .process_capture_frame(&self.capture_frame, &mut self.aec_out_frame)?;
        if !produced {
            return Ok(None);
        }

        if !self.gates.should_transmit_mic() {
            return Ok(None);
        }

        let resampled_24k = self.resampler.downsample_48k_to_24k(&self.aec_out_frame)?;
        if resampled_24k.is_empty() {
            Ok(None)
        } else {
            Ok(Some(f32_to_pcm16_le(&resampled_24k)))
        }
    }

    /// Flush hardware output and playback ring buffer on barge-in.
    pub fn barge_in_flush(&self, io: &mut dyn AudioIo) -> Result<usize, AudioError> {
        let dropped = self.playback_ring.flush();
        io.flush_playback()?;
        Ok(dropped)
    }
}

/// Null/no-audio fallback backend used when no hardware audio device exists.
#[derive(Debug, Clone)]
pub struct NullAudioIo {
    sample_rate: u32,
    flushed_count: usize,
}

impl NullAudioIo {
    pub fn new(sample_rate: u32) -> Self {
        Self {
            sample_rate,
            flushed_count: 0,
        }
    }

    pub fn flushed_count(&self) -> usize {
        self.flushed_count
    }
}

impl Default for NullAudioIo {
    fn default() -> Self {
        Self::new(INTERNAL_SAMPLE_RATE)
    }
}

impl AudioIo for NullAudioIo {
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn read_capture(&mut self, out: &mut [f32]) -> Result<usize, AudioError> {
        out.fill(0.0);
        Ok(out.len())
    }

    fn write_playback(&mut self, samples: &[f32]) -> Result<usize, AudioError> {
        Ok(samples.len())
    }

    fn flush_playback(&mut self) -> Result<(), AudioError> {
        self.flushed_count += 1;
        Ok(())
    }
}
