use std::collections::VecDeque;
use std::f32::consts::PI;
use std::sync::Arc;

use hypersession_voice::{
    Aec3Processor, AudioError, AudioGates, AudioIo, AudioPipeline, AudioResampler,
    DEFAULT_IDLE_SLEEP_MS, FRAME_48K_SAMPLES, INTERNAL_SAMPLE_RATE, IdleActivityTracker,
    LocalSpeechDetector, PlaybackRingBuffer, REALTIME_SAMPLE_RATE, compute_rms, f32_to_pcm16_le,
    open_audio_with_fallback, pcm16_le_to_f32,
};

struct SyntheticAudioIo {
    capture: VecDeque<f32>,
    playback_written: Vec<f32>,
    flush_count: usize,
}

impl SyntheticAudioIo {
    fn new(capture: Vec<f32>) -> Self {
        Self {
            capture: VecDeque::from(capture),
            playback_written: Vec::new(),
            flush_count: 0,
        }
    }
}

impl AudioIo for SyntheticAudioIo {
    fn sample_rate(&self) -> u32 {
        INTERNAL_SAMPLE_RATE
    }

    fn read_capture(&mut self, out: &mut [f32]) -> Result<usize, AudioError> {
        let n = out.len().min(self.capture.len());
        for slot in out.iter_mut().take(n) {
            *slot = self.capture.pop_front().unwrap_or(0.0);
        }
        if n < out.len() {
            out[n..].fill(0.0);
        }
        Ok(n)
    }

    fn write_playback(&mut self, samples: &[f32]) -> Result<usize, AudioError> {
        self.playback_written.extend_from_slice(samples);
        Ok(samples.len())
    }

    fn flush_playback(&mut self) -> Result<(), AudioError> {
        self.flush_count += 1;
        self.playback_written.clear();
        Ok(())
    }
}

/// Generates a deterministic broadband PRNG signal (speech-band modulated white noise)
/// so AEC3's matched-filter delay estimator and adaptive FIR filter converge reliably.
/// Pure periodic sums of sinusoids confuse autocorrelation-based delay estimation.
fn synthetic_far_end(total_samples: usize) -> Vec<f32> {
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut prev = 0.0_f32;
    (0..total_samples)
        .map(|i| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let white = ((state & 0xFFFF_FFFF) as f32 / u32::MAX as f32) * 2.0 - 1.0;
            // Mild one-pole low-pass to resemble speech spectral tilt.
            let filtered = 0.65 * prev + 0.35 * white;
            prev = filtered;
            let t = i as f32 / INTERNAL_SAMPLE_RATE as f32;
            let env = 0.6 + 0.4 * (2.0 * PI * 2.5 * t).sin();
            (0.7 * env * filtered).clamp(-0.95, 0.95)
        })
        .collect()
}

#[test]
fn aec3_reduces_delayed_echo_energy() {
    let delay_ms = 60;
    let delay_samples = (INTERNAL_SAMPLE_RATE as usize * delay_ms) / 1000;
    let total_frames = 250; // 2.5s for full convergence
    let total_samples = total_frames * FRAME_48K_SAMPLES;

    let render = synthetic_far_end(total_samples);
    let echo_gain = 0.65_f32;
    let mut capture = vec![0.0_f32; total_samples];
    for i in delay_samples..total_samples {
        capture[i] = echo_gain * render[i - delay_samples];
    }

    let mut aec = Aec3Processor::new(Some(delay_ms as i32)).expect("aec3 pipeline builds");
    let mut out_frame = vec![0.0_f32; FRAME_48K_SAMPLES];

    let measure_start_frame = 150; // last 1.0s after convergence
    let mut input_energy = 0.0_f64;
    let mut output_energy = 0.0_f64;

    for frame_idx in 0..total_frames {
        let start = frame_idx * FRAME_48K_SAMPLES;
        let end = start + FRAME_48K_SAMPLES;
        let render_slice = &render[start..end];
        let capture_slice = &capture[start..end];

        // Feed render reference BEFORE processing capture frame.
        aec.feed_render_frame(render_slice).unwrap();
        let produced = aec.process_capture_frame(capture_slice, &mut out_frame).unwrap();

        if produced && frame_idx >= measure_start_frame {
            input_energy += capture_slice.iter().map(|&s| (s as f64) * (s as f64)).sum::<f64>();
            output_energy += out_frame.iter().map(|&s| (s as f64) * (s as f64)).sum::<f64>();
        }
    }

    assert!(input_energy > 1.0, "expected substantial echo input energy, got {input_energy}");
    let attenuation_ratio = output_energy / input_energy;
    let erle_db = -10.0 * attenuation_ratio.max(1e-12).log10();
    assert!(
        erle_db >= 10.0,
        "expected AEC3 to reduce delayed echo by >=10 dB, got {erle_db:.2} dB (in={input_energy:.3}, out={output_energy:.3})"
    );
}

#[test]
fn resample_48k_24k_roundtrip_preserves_tone_and_energy() {
    let mut resampler = AudioResampler::new().expect("resampler builds");
    let freq_hz = 1000.0_f32;
    let total_48k = FRAME_48K_SAMPLES * 40; // 400ms
    let input_48k: Vec<f32> = (0..total_48k)
        .map(|i| 0.5 * (2.0 * PI * freq_hz * (i as f32) / INTERNAL_SAMPLE_RATE as f32).sin())
        .collect();

    let down_24k = resampler.downsample_48k_to_24k(&input_48k).unwrap();
    assert!(!down_24k.is_empty());
    // Sample count should be ~half (allowing minor FFT block framing).
    let expected_24k = total_48k / 2;
    let len_diff_24 = down_24k.len().abs_diff(expected_24k);
    assert!(
        len_diff_24 <= 480,
        "unexpected 24k length: got {} vs expected {expected_24k}",
        down_24k.len()
    );

    // Roundtrip through PCM16 LE encoding/decoding.
    let pcm_bytes = f32_to_pcm16_le(&down_24k);
    assert_eq!(pcm_bytes.len(), down_24k.len() * 2);
    let decoded_24k = pcm16_le_to_f32(&pcm_bytes);

    let up_48k = resampler.upsample_24k_to_48k(&decoded_24k).unwrap();
    assert!(up_48k.len() > total_48k / 2);

    // Compare steady-state middle segment RMS (skip FFT startup/tail transients).
    let mid_in = &input_48k[total_48k / 4..3 * total_48k / 4];
    let mid_out = &up_48k[up_48k.len() / 4..3 * up_48k.len() / 4];
    let rms_in = compute_rms(mid_in);
    let rms_out = compute_rms(mid_out);
    assert!(
        (rms_in - rms_out).abs() < 0.08,
        "roundtrip RMS diverged: in={rms_in:.4}, out={rms_out:.4}"
    );

    // Verify dominant frequency stays 1kHz via zero-crossing estimate on 24kHz signal.
    let mid_24 = &decoded_24k[decoded_24k.len() / 4..3 * decoded_24k.len() / 4];
    let rising_crossings = mid_24
        .windows(2)
        .filter(|w| w[0] <= 0.0 && w[1] > 0.0)
        .count();
    let duration_s = mid_24.len() as f32 / REALTIME_SAMPLE_RATE as f32;
    let est_freq = rising_crossings as f32 / duration_s;
    assert!(
        (est_freq - freq_hz).abs() < 30.0,
        "estimated freq {est_freq:.1}Hz drifted from {freq_hz}Hz"
    );
}

#[test]
fn mute_and_ptt_gates_suppress_mic_unless_ptt_active() {
    let gates = Arc::new(AudioGates::new(true));
    assert!(gates.is_muted());
    assert!(!gates.should_transmit_mic());

    let ring = Arc::new(PlaybackRingBuffer::new(48_000));
    let mut pipeline = AudioPipeline::new(Arc::clone(&gates), Arc::clone(&ring), None).unwrap();

    // Feed 10 frames of loud capture while muted -> must return None every tick.
    let loud_capture: Vec<f32> = (0..FRAME_48K_SAMPLES * 10)
        .map(|i| 0.3 * (2.0 * PI * 440.0 * (i as f32) / INTERNAL_SAMPLE_RATE as f32).sin())
        .collect();
    let mut io = SyntheticAudioIo::new(loud_capture.clone());
    for _ in 0..10 {
        let tx = pipeline.process_tick(&mut io).unwrap();
        assert!(tx.is_none(), "muted mic must not transmit audio");
    }

    // Activate PTT while still muted -> mic MUST transmit.
    gates.set_ptt_active(true);
    assert!(gates.is_muted());
    assert!(gates.should_transmit_mic());
    let mut io_ptt = SyntheticAudioIo::new(loud_capture.clone());
    let mut transmitted = 0;
    for _ in 0..10 {
        if let Some(chunk) = pipeline.process_tick(&mut io_ptt).unwrap() {
            transmitted += chunk.len();
        }
    }
    assert!(transmitted > 0, "PTT active must transmit audio even when muted");

    // Release PTT while muted -> suppressed again; unmute -> transmits.
    gates.set_ptt_active(false);
    assert!(!gates.should_transmit_mic());
    assert!(!gates.toggle_mute());
    assert!(gates.should_transmit_mic());
}

#[test]
fn barge_in_flushes_playback_ring_and_hardware_immediately() {
    let gates = Arc::new(AudioGates::new(false));
    let ring = Arc::new(PlaybackRingBuffer::new(48_000));
    let pipeline = AudioPipeline::new(Arc::clone(&gates), Arc::clone(&ring), None).unwrap();

    let queued = vec![0.25_f32; FRAME_48K_SAMPLES * 5];
    assert_eq!(ring.push(&queued), queued.len());
    assert_eq!(ring.len(), queued.len());

    let mut io = SyntheticAudioIo::new(vec![]);
    io.write_playback(&queued).unwrap();
    assert!(!io.playback_written.is_empty());

    let dropped = pipeline.barge_in_flush(&mut io).unwrap();
    assert_eq!(dropped, queued.len());
    assert!(ring.is_empty());
    assert_eq!(io.flush_count, 1);
    assert!(io.playback_written.is_empty());

    let mut popped = vec![1.0_f32; FRAME_48K_SAMPLES];
    assert_eq!(ring.pop_into(&mut popped), 0);
    assert!(popped.iter().all(|&s| s == 0.0));
}

#[test]
fn graceful_fallback_when_no_audio_device_exists() {
    let (mut io, has_hardware) = open_audio_with_fallback(|| Err(AudioError::NoInputDevice));
    assert!(!has_hardware);
    assert_eq!(io.sample_rate(), INTERNAL_SAMPLE_RATE);

    let mut capture = vec![1.0_f32; FRAME_48K_SAMPLES];
    let n = io.read_capture(&mut capture).unwrap();
    assert_eq!(n, FRAME_48K_SAMPLES);
    assert!(capture.iter().all(|&s| s == 0.0));
    assert_eq!(io.write_playback(&capture).unwrap(), FRAME_48K_SAMPLES);
    io.flush_playback().unwrap();
}

#[test]
fn local_speech_detector_and_idle_tracker() {
    let mut vad = LocalSpeechDetector::default();
    let initial_floor = vad.noise_floor();

    // Digital zero frames must NOT collapse the noise floor.
    let zeros = vec![0.0_f32; 480];
    assert!(!vad.push_frame(&zeros));
    assert_eq!(vad.noise_floor(), initial_floor);

    // Sustained loud speech triggers after 2 frames.
    let speech = vec![0.05_f32; 480];
    assert!(!vad.push_frame(&speech));
    assert!(vad.push_frame(&speech));

    // Adaptive threshold starts at min_rms_threshold and rises when noise floor climbs.
    assert!((vad.current_threshold() - vad.min_rms_threshold).abs() < f32::EPSILON);

    assert_eq!(DEFAULT_IDLE_SLEEP_MS, 15_000);
    let mut tracker = IdleActivityTracker::default();
    assert_eq!(
        tracker.next_sleep_delay_ms(1_000, DEFAULT_IDLE_SLEEP_MS),
        Some(15_000)
    );
    assert_eq!(tracker.next_sleep_delay_ms(1_000, 0), None);
    tracker.in_flight_tool_calls = 1;
    assert!(tracker.is_busy(1_000));
    assert_eq!(
        tracker.next_sleep_delay_ms(1_000, DEFAULT_IDLE_SLEEP_MS),
        None
    );
    tracker.in_flight_tool_calls = 0;
    tracker.playback_ends_at_ms = 5_000;
    assert_eq!(
        tracker.next_sleep_delay_ms(1_000, DEFAULT_IDLE_SLEEP_MS),
        Some(19_000)
    );
}

#[test]
fn playback_ring_buffer_reports_buffered_duration_ms() {
    let ring = PlaybackRingBuffer::new(INTERNAL_SAMPLE_RATE as usize * 2);
    assert_eq!(ring.buffered_ms(), 0);

    // 480 samples at 48kHz = 10ms
    let ten_ms = vec![0.25_f32; FRAME_48K_SAMPLES];
    ring.push(&ten_ms);
    assert_eq!(ring.buffered_ms(), 10);

    // 24,000 samples at 48kHz = 500ms total (+ 10ms = 510ms)
    ring.push(&vec![0.1_f32; (INTERNAL_SAMPLE_RATE as usize) / 2]);
    assert_eq!(ring.buffered_ms(), 510);

    // Popping 10ms leaves 500ms.
    let mut out = vec![0.0_f32; FRAME_48K_SAMPLES];
    assert_eq!(ring.pop_into(&mut out), FRAME_48K_SAMPLES);
    assert_eq!(ring.buffered_ms(), 500);

    // Flushing clears buffered duration back to 0.
    ring.flush();
    assert_eq!(ring.buffered_ms(), 0);
}

