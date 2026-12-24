use std::collections::VecDeque;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::audio::{AudioError, AudioIo, FRAME_48K_SAMPLES, INTERNAL_SAMPLE_RATE};

// Keep capture/playback queues tight (40ms / 60ms) so render-to-capture delay
// stays constant and well within AEC3's echo cancellation window.
const CAPTURE_CAPACITY_SAMPLES: usize = FRAME_48K_SAMPLES * 4;
const PLAYBACK_CAPACITY_SAMPLES: usize = FRAME_48K_SAMPLES * 6;
const CAPTURE_WAIT_TIMEOUT: Duration = Duration::from_millis(20);

/// Native PipeWire audio backend using `pw-cat` (`--record` / `--playback`) at
/// 48kHz mono `f32` raw PCM. Avoids ALSA `EBUSY` on PipeWire desktops that lack
/// the `pipewire-alsa` PCM plugin and automatically follows PipeWire default
/// source/sink routing (including Bluetooth headsets).
pub struct PipeWireCatAudioIo {
    capture: Arc<(Mutex<VecDeque<f32>>, Condvar)>,
    playback: Arc<(Mutex<VecDeque<f32>>, Condvar)>,
    stop: Arc<AtomicBool>,
    record_child: Option<Child>,
    playback_child: Option<Child>,
    reader_thread: Option<JoinHandle<()>>,
    writer_thread: Option<JoinHandle<()>>,
}

impl PipeWireCatAudioIo {
    /// Returns `true` when a PipeWire daemon socket appears reachable on Linux.
    pub fn is_available() -> bool {
        if std::env::var_os("PIPEWIRE_REMOTE").is_some_and(|v| !v.is_empty()) {
            return true;
        }
        if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
            return PathBuf::from(runtime_dir).join("pipewire-0").exists();
        }
        false
    }

    pub fn open_default() -> Result<Self, AudioError> {
        let rate_str = INTERNAL_SAMPLE_RATE.to_string();

        let mut record_child = Command::new("pw-cat")
            .args([
                "--record",
                "--raw",
                "--rate",
                &rate_str,
                "--channels",
                "1",
                "--format",
                "f32",
                "--latency",
                "10ms",
                "--media-role",
                "Communication",
                "-",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| AudioError::Stream(format!("failed to spawn pw-cat --record: {e}")))?;

        let mut playback_child = match Command::new("pw-cat")
            .args([
                "--playback",
                "--raw",
                "--rate",
                &rate_str,
                "--channels",
                "1",
                "--format",
                "f32",
                "--latency",
                "20ms",
                "--media-role",
                "Communication",
                "-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => child,
            Err(e) => {
                let _ = record_child.kill();
                let _ = record_child.wait();
                return Err(AudioError::Stream(format!(
                    "failed to spawn pw-cat --playback: {e}"
                )));
            }
        };

        let mut record_stdout = record_child
            .stdout
            .take()
            .ok_or_else(|| AudioError::Stream("pw-cat --record missing stdout".to_string()))?;
        let mut playback_stdin = playback_child
            .stdin
            .take()
            .ok_or_else(|| AudioError::Stream("pw-cat --playback missing stdin".to_string()))?;

        let capture = Arc::new((
            Mutex::new(VecDeque::<f32>::with_capacity(CAPTURE_CAPACITY_SAMPLES)),
            Condvar::new(),
        ));
        let playback = Arc::new((
            Mutex::new(VecDeque::<f32>::with_capacity(PLAYBACK_CAPACITY_SAMPLES)),
            Condvar::new(),
        ));
        let stop = Arc::new(AtomicBool::new(false));

        let reader_pair = Arc::clone(&capture);
        let reader_stop = Arc::clone(&stop);
        let reader_thread = thread::Builder::new()
            .name("pw-cat-capture".into())
            .spawn(move || {
                let (lock, cvar) = &*reader_pair;
                let mut byte_buf = [0u8; FRAME_48K_SAMPLES * 4];
                let mut leftover = [0u8; 4];
                let mut leftover_len = 0usize;

                while !reader_stop.load(Ordering::Relaxed) {
                    let n = match record_stdout.read(&mut byte_buf) {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    };

                    let mut offset = 0usize;
                    let mut buf = lock.lock().expect("capture buf lock poisoned");

                    if leftover_len > 0 {
                        let need = 4 - leftover_len;
                        if n < need {
                            leftover[leftover_len..leftover_len + n].copy_from_slice(&byte_buf[..n]);
                            leftover_len += n;
                            continue;
                        }
                        leftover[leftover_len..4].copy_from_slice(&byte_buf[..need]);
                        push_sample(&mut buf, f32::from_le_bytes(leftover));
                        leftover_len = 0;
                        offset = need;
                    }

                    let aligned_end = offset + ((n - offset) / 4) * 4;
                    for chunk in byte_buf[offset..aligned_end].chunks_exact(4) {
                        let s = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                        push_sample(&mut buf, s);
                    }

                    let rem = n - aligned_end;
                    if rem > 0 {
                        leftover[..rem].copy_from_slice(&byte_buf[aligned_end..n]);
                        leftover_len = rem;
                    }

                    if buf.len() >= FRAME_48K_SAMPLES {
                        cvar.notify_one();
                    }
                }
                cvar.notify_all();
            })
            .map_err(|e| AudioError::Stream(format!("failed to spawn capture thread: {e}")))?;

        let writer_pair = Arc::clone(&playback);
        let writer_stop = Arc::clone(&stop);
        let writer_thread = thread::Builder::new()
            .name("pw-cat-playback".into())
            .spawn(move || {
                let (lock, cvar) = &*writer_pair;
                let mut out_bytes = Vec::with_capacity(FRAME_48K_SAMPLES * 4);

                loop {
                    out_bytes.clear();
                    {
                        let mut queue = lock.lock().expect("playback buf lock poisoned");
                        while queue.is_empty() && !writer_stop.load(Ordering::Relaxed) {
                            queue = cvar.wait(queue).expect("playback cvar poisoned");
                        }
                        if writer_stop.load(Ordering::Relaxed) {
                            break;
                        }
                        let take = queue.len().min(FRAME_48K_SAMPLES * 4);
                        for _ in 0..take {
                            if let Some(s) = queue.pop_front() {
                                out_bytes.extend_from_slice(&s.to_le_bytes());
                            }
                        }
                    }

                    if !out_bytes.is_empty() && playback_stdin.write_all(&out_bytes).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| AudioError::Stream(format!("failed to spawn playback thread: {e}")))?;

        Ok(Self {
            capture,
            playback,
            stop,
            record_child: Some(record_child),
            playback_child: Some(playback_child),
            reader_thread: Some(reader_thread),
            writer_thread: Some(writer_thread),
        })
    }
}

fn push_sample(buf: &mut VecDeque<f32>, sample: f32) {
    if buf.len() >= CAPTURE_CAPACITY_SAMPLES {
        buf.pop_front();
    }
    buf.push_back(sample);
}

impl AudioIo for PipeWireCatAudioIo {
    fn sample_rate(&self) -> u32 {
        INTERNAL_SAMPLE_RATE
    }

    fn read_capture(&mut self, out: &mut [f32]) -> Result<usize, AudioError> {
        let (lock, cvar) = &*self.capture;
        let mut buf = lock.lock().expect("capture buf lock poisoned");
        if buf.len() < out.len() && !self.stop.load(Ordering::Relaxed) {
            let (guard, _) = cvar
                .wait_timeout_while(buf, CAPTURE_WAIT_TIMEOUT, |q| {
                    q.len() < out.len() && !self.stop.load(Ordering::Relaxed)
                })
                .expect("capture cvar poisoned");
            buf = guard;
        }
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
        let (lock, cvar) = &*self.playback;
        let mut buf = lock.lock().expect("playback buf lock poisoned");
        for &s in samples {
            if buf.len() >= PLAYBACK_CAPACITY_SAMPLES {
                buf.pop_front();
            }
            buf.push_back(s);
        }
        cvar.notify_one();
        Ok(samples.len())
    }

    fn flush_playback(&mut self) -> Result<(), AudioError> {
        let (lock, _) = &*self.playback;
        let mut buf = lock.lock().expect("playback buf lock poisoned");
        buf.clear();
        Ok(())
    }
}

impl Drop for PipeWireCatAudioIo {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let (_, cap_cvar) = &*self.capture;
        cap_cvar.notify_all();
        let (_, cvar) = &*self.playback;
        cvar.notify_all();

        if let Some(mut child) = self.record_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(mut child) = self.playback_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.writer_thread.take() {
            let _ = handle.join();
        }
    }
}
