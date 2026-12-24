use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, FromSample, Sample, SampleFormat, SizedSample, Stream, StreamConfig};
use tracing::warn;

use crate::audio::{AudioError, AudioIo, INTERNAL_SAMPLE_RATE, NullAudioIo};
use crate::pipewire_io::PipeWireCatAudioIo;

/// Linux ALSA/PipeWire audio backend backed by `cpal`.
/// Holds live input/output streams bridging hardware callbacks to lock-protected
/// ring queues so `AudioIo` can be driven from the 10ms AEC3 loop.
pub struct CpalAudioIo {
    sample_rate: u32,
    capture_buf: Arc<Mutex<VecDeque<f32>>>,
    playback_buf: Arc<Mutex<VecDeque<f32>>>,
    _input_stream: Stream,
    _output_stream: Stream,
}

impl CpalAudioIo {
    pub fn open_default() -> Result<Self, AudioError> {
        let host = cpal::default_host();
        let input_device = host
            .default_input_device()
            .ok_or(AudioError::NoInputDevice)?;
        let output_device = host
            .default_output_device()
            .ok_or(AudioError::NoOutputDevice)?;
        Self::open_devices(&input_device, &output_device)
    }

    pub fn open_devices(input_device: &Device, output_device: &Device) -> Result<Self, AudioError> {
        let in_cfg = input_device
            .default_input_config()
            .map_err(|e| AudioError::Stream(e.to_string()))?;
        let out_cfg = output_device
            .default_output_config()
            .map_err(|e| AudioError::Stream(e.to_string()))?;

        let sample_rate = out_cfg.sample_rate();
        let in_channels = in_cfg.channels() as usize;
        let out_channels = out_cfg.channels() as usize;
        let capture_buf = Arc::new(Mutex::new(VecDeque::with_capacity(
            (INTERNAL_SAMPLE_RATE as usize) * 2,
        )));
        let playback_buf = Arc::new(Mutex::new(VecDeque::with_capacity(
            (INTERNAL_SAMPLE_RATE as usize) * 2,
        )));

        let in_stream = build_input_stream(
            input_device,
            in_cfg.config(),
            in_cfg.sample_format(),
            in_channels,
            Arc::clone(&capture_buf),
        )?;
        let out_stream = build_output_stream(
            output_device,
            out_cfg.config(),
            out_cfg.sample_format(),
            out_channels,
            Arc::clone(&playback_buf),
        )?;

        in_stream
            .play()
            .map_err(|e| AudioError::Stream(e.to_string()))?;
        out_stream
            .play()
            .map_err(|e| AudioError::Stream(e.to_string()))?;

        Ok(Self {
            sample_rate,
            capture_buf,
            playback_buf,
            _input_stream: in_stream,
            _output_stream: out_stream,
        })
    }
}

impl AudioIo for CpalAudioIo {
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn read_capture(&mut self, out: &mut [f32]) -> Result<usize, AudioError> {
        let mut buf = self.capture_buf.lock().expect("capture buf lock poisoned");
        let n = out.len().min(buf.len());
        for slot in out.iter_mut().take(n) {
            *slot = buf.pop_front().unwrap_or(0.0);
        }
        if n < out.len() {
            out[n..].fill(0.0);
        }
        Ok(n)
    }

    fn write_playback(&mut self, samples: &[f32]) -> Result<usize, AudioError> {
        let mut buf = self
            .playback_buf
            .lock()
            .expect("playback buf lock poisoned");
        let cap = INTERNAL_SAMPLE_RATE as usize * 5;
        for &s in samples {
            if buf.len() >= cap {
                buf.pop_front();
            }
            buf.push_back(s);
        }
        Ok(samples.len())
    }

    fn flush_playback(&mut self) -> Result<(), AudioError> {
        let mut buf = self
            .playback_buf
            .lock()
            .expect("playback buf lock poisoned");
        buf.clear();
        Ok(())
    }
}

fn build_input_stream(
    device: &Device,
    config: StreamConfig,
    format: SampleFormat,
    channels: usize,
    capture_buf: Arc<Mutex<VecDeque<f32>>>,
) -> Result<Stream, AudioError> {
    let err_fn = |err| warn!(error = %err, "cpal input stream error");
    let ch = channels.max(1);
    let max_samples = INTERNAL_SAMPLE_RATE as usize * 5;

    match format {
        SampleFormat::F32 => device.build_input_stream(
            config,
            move |data: &[f32], _| push_mono_input(data, ch, max_samples, &capture_buf),
            err_fn,
            None,
        ),
        SampleFormat::I16 => device.build_input_stream(
            config,
            move |data: &[i16], _| push_mono_input(data, ch, max_samples, &capture_buf),
            err_fn,
            None,
        ),
        SampleFormat::U16 => device.build_input_stream(
            config,
            move |data: &[u16], _| push_mono_input(data, ch, max_samples, &capture_buf),
            err_fn,
            None,
        ),
        other => {
            return Err(AudioError::Stream(format!(
                "unsupported input sample format: {other:?}"
            )));
        }
    }
    .map_err(|e| AudioError::Stream(e.to_string()))
}

fn build_output_stream(
    device: &Device,
    config: StreamConfig,
    format: SampleFormat,
    channels: usize,
    playback_buf: Arc<Mutex<VecDeque<f32>>>,
) -> Result<Stream, AudioError> {
    let err_fn = |err| warn!(error = %err, "cpal output stream error");
    let ch = channels.max(1);

    match format {
        SampleFormat::F32 => device.build_output_stream(
            config,
            move |data: &mut [f32], _| pull_mono_output(data, ch, &playback_buf),
            err_fn,
            None,
        ),
        SampleFormat::I16 => device.build_output_stream(
            config,
            move |data: &mut [i16], _| pull_mono_output(data, ch, &playback_buf),
            err_fn,
            None,
        ),
        SampleFormat::U16 => device.build_output_stream(
            config,
            move |data: &mut [u16], _| pull_mono_output(data, ch, &playback_buf),
            err_fn,
            None,
        ),
        other => {
            return Err(AudioError::Stream(format!(
                "unsupported output sample format: {other:?}"
            )));
        }
    }
    .map_err(|e| AudioError::Stream(e.to_string()))
}

fn push_mono_input<T>(
    data: &[T],
    channels: usize,
    max_samples: usize,
    capture_buf: &Arc<Mutex<VecDeque<f32>>>,
) where
    T: SizedSample,
    f32: FromSample<T>,
{
    let mut buf = capture_buf.lock().expect("capture buf lock poisoned");
    for frame in data.chunks(channels) {
        let sum: f32 = frame.iter().map(|&s| f32::from_sample(s)).sum();
        let mono = sum / frame.len().max(1) as f32;
        if buf.len() >= max_samples {
            buf.pop_front();
        }
        buf.push_back(mono);
    }
}

fn pull_mono_output<T>(
    data: &mut [T],
    channels: usize,
    playback_buf: &Arc<Mutex<VecDeque<f32>>>,
) where
    T: SizedSample + FromSample<f32>,
{
    let mut buf = playback_buf.lock().expect("playback buf lock poisoned");
    for frame in data.chunks_mut(channels) {
        let sample = buf.pop_front().unwrap_or(0.0);
        let converted = T::from_sample(sample);
        for slot in frame.iter_mut() {
            *slot = converted;
        }
    }
}

/// Opens the default hardware audio backend, preferring PipeWire (`pw-cat`) when
/// a PipeWire session is active (avoiding ALSA `EBUSY` when `pipewire-alsa` is
/// absent), falling back to `cpal`, and degrading gracefully to `NullAudioIo`
/// when no hardware audio backend can be opened.
pub fn open_default_audio_or_null() -> (Box<dyn AudioIo>, bool) {
    if PipeWireCatAudioIo::is_available() {
        match PipeWireCatAudioIo::open_default() {
            Ok(io) => return (Box::new(io), true),
            Err(err) => {
                warn!(error = %err, "PipeWire pw-cat backend unavailable; trying cpal");
            }
        }
    }
    match CpalAudioIo::open_default() {
        Ok(io) => (Box::new(io), true),
        Err(err) => {
            warn!(error = %err, "falling back to no-audio mode");
            (Box::new(NullAudioIo::default()), false)
        }
    }
}

/// Helper used for testing graceful fallback when an opener fails.
pub fn open_audio_with_fallback<F>(opener: F) -> (Box<dyn AudioIo>, bool)
where
    F: FnOnce() -> Result<Box<dyn AudioIo>, AudioError>,
{
    match opener() {
        Ok(io) => (io, true),
        Err(err) => {
            warn!(error = %err, "falling back to no-audio mode");
            (Box::new(NullAudioIo::default()), false)
        }
    }
}
