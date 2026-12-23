import { useCallback, useEffect, useRef, useState } from "react";
import type {
  ElevenLabsVoiceSessionResponse,
  OpenAiVoiceSessionResponse,
  VoiceProvider,
  VoiceSessionRequest,
  VoiceSessionResponse,
} from "@hypersession/shared";
import {
  AudioFrameRingBuffer,
  ConversationHistoryBuffer,
  IdleActivityTracker,
  LocalSpeechDetector,
  WakeAudioBuffer,
} from "../lib/voiceStandby.ts";

export type VoiceConnectionState =
  | "idle"
  | "connecting"
  | "connected"
  | "sleeping"
  | "waking"
  | "error";

export interface UseVoiceSessionOptions {
  defaultProvider?: VoiceProvider;
  /** Put the Realtime API connection into standby after this many ms of silence (0 disables). */
  idleSleepMs?: number;
  executeToolCall: (name: string, argumentsJson: string) => Promise<unknown>;
  onTurnBoundary: () => void;
}

export interface VoiceSessionHandle {
  provider: VoiceProvider;
  setProvider: (provider: VoiceProvider) => void;
  status: VoiceConnectionState;
  error: string | null;
  muted: boolean;
  pttActive: boolean;
  lastTranscript: string | null;
  connect: () => Promise<void>;
  disconnect: () => void;
  sleep: () => void;
  wake: () => Promise<void>;
  toggleMute: () => void;
  injectSilentContext: (text: string) => void;
  injectTurnBoundaryPrompt: (prompt: string) => void;
}

const TARGET_SAMPLE_RATE = 24000;
const DEFAULT_IDLE_SLEEP_MS = 30_000;
const SILENCE_TAIL_FRAMES = 16; // ~800ms of silence frames at 50ms/frame so semantic_vad closes cleanly
const PRE_ROLL_FRAMES = 12; // ~600ms of pre-roll audio preserved on local VAD wake
const WAKE_AUDIO_MAX_FRAMES = 200; // ~10s cap while wake handshake is in flight
const WAKE_RETRY_COOLDOWN_MS = 3_000;
const DATA_CHANNEL_OPEN_TIMEOUT_MS = 5_000;

const PCM_WORKLET_SOURCE = `
class PcmCaptureProcessor extends AudioWorkletProcessor {
  constructor() {
    super();
    this._chunks = [];
    this._buffered = 0;
    this._chunkSize = Math.max(512, Math.round(sampleRate * 0.05));
  }
  process(inputs) {
    const input = inputs[0];
    if (!input || !input[0]) return true;
    const channel = input[0];
    const copy = new Float32Array(channel.length);
    copy.set(channel);
    this._chunks.push(copy);
    this._buffered += copy.length;
    if (this._buffered >= this._chunkSize) {
      const merged = new Float32Array(this._buffered);
      let offset = 0;
      for (const c of this._chunks) {
        merged.set(c, offset);
        offset += c.length;
      }
      this._chunks = [];
      this._buffered = 0;
      this.port.postMessage(merged, [merged.buffer]);
    }
    return true;
  }
}
registerProcessor("pcm-capture-processor", PcmCaptureProcessor);
`;

function resampleFloat32(input: Float32Array, fromRate: number, toRate: number): Float32Array {
  if (fromRate === toRate || input.length === 0) return input;
  const ratio = fromRate / toRate;
  const outLen = Math.max(1, Math.round(input.length / ratio));
  const out = new Float32Array(outLen);
  for (let i = 0; i < outLen; i++) {
    const srcIdx = i * ratio;
    const idx0 = Math.floor(srcIdx);
    const idx1 = Math.min(input.length - 1, idx0 + 1);
    const frac = srcIdx - idx0;
    out[i] = (input[idx0] ?? 0) * (1 - frac) + (input[idx1] ?? 0) * frac;
  }
  return out;
}

function float32ToPcm16Base64(samples: Float32Array): string {
  const bytes = new Uint8Array(samples.length * 2);
  const view = new DataView(bytes.buffer);
  for (let i = 0; i < samples.length; i++) {
    const clamped = Math.max(-1, Math.min(1, samples[i] ?? 0));
    const int16 = clamped < 0 ? Math.round(clamped * 0x8000) : Math.round(clamped * 0x7fff);
    view.setInt16(i * 2, int16, true);
  }
  let binary = "";
  const step = 0x8000;
  for (let i = 0; i < bytes.length; i += step) {
    binary += String.fromCharCode(...bytes.subarray(i, i + step));
  }
  return btoa(binary);
}

function pcm16Base64ToFloat32(base64: string): Float32Array {
  const binary = atob(base64);
  const byteLen = binary.length;
  const bytes = new Uint8Array(byteLen);
  for (let i = 0; i < byteLen; i++) {
    bytes[i] = binary.charCodeAt(i);
  }
  const sampleCount = Math.floor(byteLen / 2);
  const view = new DataView(bytes.buffer);
  const floats = new Float32Array(sampleCount);
  for (let i = 0; i < sampleCount; i++) {
    floats[i] = view.getInt16(i * 2, true) / 0x8000;
  }
  return floats;
}

function waitForDataChannelOpen(
  dc: RTCDataChannel,
  signal: AbortSignal,
  timeoutMs: number,
): Promise<void> {
  if (dc.readyState === "open") return Promise.resolve();
  return new Promise<void>((resolve, reject) => {
    let settled = false;
    const finish = (err?: Error) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      dc.removeEventListener("open", onOpen);
      dc.removeEventListener("close", onClose);
      dc.removeEventListener("error", onError);
      signal.removeEventListener("abort", onAbort);
      if (err) reject(err);
      else resolve();
    };
    const onOpen = () => finish();
    const onClose = () => finish(new Error("OpenAI Realtime data channel closed before open."));
    const onError = () => finish(new Error("OpenAI Realtime data channel failed to open."));
    const onAbort = () => finish(new DOMException("Aborted", "AbortError"));
    const timer = setTimeout(() => finish(), timeoutMs);

    if (signal.aborted) {
      onAbort();
      return;
    }
    dc.addEventListener("open", onOpen);
    dc.addEventListener("close", onClose);
    dc.addEventListener("error", onError);
    signal.addEventListener("abort", onAbort, { once: true });
  });
}

export function useVoiceSession(options: UseVoiceSessionOptions): VoiceSessionHandle {
  const [provider, setProviderState] = useState<VoiceProvider>(
    options.defaultProvider ?? "elevenlabs",
  );
  const [providerUserPicked, setProviderUserPicked] = useState(false);
  const [status, setStatusState] = useState<VoiceConnectionState>("idle");
  const [error, setError] = useState<string | null>(null);
  const [muted, setMuted] = useState(false);
  const [pttActive, setPttActive] = useState(false);
  const [lastTranscript, setLastTranscript] = useState<string | null>(null);

  const statusRef = useRef<VoiceConnectionState>("idle");
  const setStatus = useCallback((next: VoiceConnectionState) => {
    statusRef.current = next;
    setStatusState(next);
  }, []);

  const providerRef = useRef<VoiceProvider>(provider);
  providerRef.current = provider;

  // OpenAI WebRTC refs
  const pcRef = useRef<RTCPeerConnection | null>(null);
  const dcRef = useRef<RTCDataChannel | null>(null);
  const audioElRef = useRef<HTMLAudioElement | null>(null);

  // ElevenLabs Realtime WebSocket + shared Web Audio mic pipeline refs
  const wsRef = useRef<WebSocket | null>(null);
  const audioCtxRef = useRef<AudioContext | null>(null);
  const sourceNodeRef = useRef<MediaStreamAudioSourceNode | null>(null);
  const workletNodeRef = useRef<AudioWorkletNode | null>(null);
  const silentGainRef = useRef<GainNode | null>(null);
  const workletUrlRef = useRef<string | null>(null);
  const playbackSourcesRef = useRef<Set<AudioBufferSourceNode>>(new Set());
  const nextPlaybackTimeRef = useRef<number>(0);

  // Timers & lifecycle coordination
  const turnBoundaryTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const idleSleepTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const connectGenRef = useRef<number>(0);
  const abortControllerRef = useRef<AbortController | null>(null);
  const lastWakeFailedAtRef = useRef<number>(0);

  // Shared mic state
  const streamRef = useRef<MediaStream | null>(null);
  const micEnabledRef = useRef<boolean>(true);
  const silenceTailRemainingRef = useRef<number>(0);
  const transcriptBufferRef = useRef<string>("");

  // Standby VAD, audio buffers, conversation context, and idle activity tracker
  const speechDetectorRef = useRef<LocalSpeechDetector>(new LocalSpeechDetector());
  const preRollBufferRef = useRef<AudioFrameRingBuffer>(
    new AudioFrameRingBuffer(PRE_ROLL_FRAMES),
  );
  const wakeAudioBufferRef = useRef<WakeAudioBuffer>(
    new WakeAudioBuffer(WAKE_AUDIO_MAX_FRAMES),
  );
  const historyRef = useRef<ConversationHistoryBuffer>(new ConversationHistoryBuffer());
  const activityTrackerRef = useRef<IdleActivityTracker>(new IdleActivityTracker());
  const pendingSilentSyncsRef = useRef<string[]>([]);
  const pendingTurnBoundaryPromptRef = useRef<string | null>(null);

  const optionsRef = useRef(options);
  optionsRef.current = options;

  const mutedRef = useRef(muted);
  mutedRef.current = muted;

  const resolveIdleSleepMs = useCallback((): number => {
    const configured = optionsRef.current.idleSleepMs;
    if (typeof configured === "number" && Number.isFinite(configured) && configured >= 0) {
      return configured;
    }
    return DEFAULT_IDLE_SLEEP_MS;
  }, []);

  useEffect(() => {
    if (!providerUserPicked && options.defaultProvider) {
      providerRef.current = options.defaultProvider;
      setProviderState(options.defaultProvider);
    }
  }, [options.defaultProvider, providerUserPicked]);

  const setProvider = useCallback((next: VoiceProvider) => {
    setProviderUserPicked(true);
    providerRef.current = next;
    setProviderState(next);
  }, []);

  const stopQueuedPlayback = useCallback(() => {
    for (const source of playbackSourcesRef.current) {
      try {
        source.stop();
        source.disconnect();
      } catch {
        // already stopped
      }
    }
    playbackSourcesRef.current.clear();
    nextPlaybackTimeRef.current = 0;
    activityTrackerRef.current.clearPlaybackEndsAt();
  }, []);

  const clearTurnBoundaryTimer = useCallback(() => {
    if (turnBoundaryTimerRef.current) {
      clearTimeout(turnBoundaryTimerRef.current);
      turnBoundaryTimerRef.current = null;
    }
  }, []);

  const clearIdleSleepTimer = useCallback(() => {
    if (idleSleepTimerRef.current) {
      clearTimeout(idleSleepTimerRef.current);
      idleSleepTimerRef.current = null;
    }
  }, []);

  const sendRealtimeEvent = useCallback((event: Record<string, unknown>): boolean => {
    const ws = wsRef.current;
    if (ws && ws.readyState === WebSocket.OPEN) {
      ws.send(JSON.stringify(event));
      return true;
    }
    const dc = dcRef.current;
    if (dc && dc.readyState === "open") {
      dc.send(JSON.stringify(event));
      return true;
    }
    return false;
  }, []);

  const sendAudioFrameToWs = useCallback((ws: WebSocket, frame: Float32Array, sampleRate: number) => {
    if (ws.readyState !== WebSocket.OPEN) return;
    const resampled = resampleFloat32(frame, sampleRate, TARGET_SAMPLE_RATE);
    const audio = float32ToPcm16Base64(resampled);
    ws.send(JSON.stringify({ type: "input_audio_buffer.append", audio }));
  }, []);

  const teardownRemoteTransport = useCallback(
    (reason = "disconnect") => {
      clearIdleSleepTimer();
      clearTurnBoundaryTimer();
      stopQueuedPlayback();
      activityTrackerRef.current.reset();

      if (abortControllerRef.current) {
        abortControllerRef.current.abort();
        abortControllerRef.current = null;
      }

      if (wsRef.current) {
        const ws = wsRef.current;
        wsRef.current = null;
        ws.onopen = null;
        ws.onmessage = null;
        ws.onerror = null;
        ws.onclose = null;
        try {
          ws.close(1000, reason);
        } catch {
          // ignore
        }
      }

      if (dcRef.current) {
        const dc = dcRef.current;
        dcRef.current = null;
        dc.onmessage = null;
        dc.onclose = null;
        try {
          dc.close();
        } catch {
          // ignore
        }
      }

      if (pcRef.current) {
        const pc = pcRef.current;
        pcRef.current = null;
        pc.ontrack = null;
        pc.onconnectionstatechange = null;
        try {
          pc.close();
        } catch {
          // ignore
        }
      }

      if (audioElRef.current) {
        audioElRef.current.srcObject = null;
      }

      transcriptBufferRef.current = "";
    },
    [clearIdleSleepTimer, clearTurnBoundaryTimer, stopQueuedPlayback],
  );

  const teardownMicPipeline = useCallback(() => {
    if (workletNodeRef.current) {
      workletNodeRef.current.port.onmessage = null;
      workletNodeRef.current.disconnect();
      workletNodeRef.current = null;
    }
    if (sourceNodeRef.current) {
      sourceNodeRef.current.disconnect();
      sourceNodeRef.current = null;
    }
    if (silentGainRef.current) {
      silentGainRef.current.disconnect();
      silentGainRef.current = null;
    }
    if (workletUrlRef.current) {
      URL.revokeObjectURL(workletUrlRef.current);
      workletUrlRef.current = null;
    }
    if (audioCtxRef.current) {
      void audioCtxRef.current.close().catch(() => {});
      audioCtxRef.current = null;
    }
    if (streamRef.current) {
      for (const track of streamRef.current.getTracks()) track.stop();
      streamRef.current = null;
    }
  }, []);

  const enterSleep = useCallback(
    (errorMessage?: string) => {
      const current = statusRef.current;
      if (current === "idle" || current === "sleeping") return;
      if (!streamRef.current || !audioCtxRef.current || !workletNodeRef.current) {
        return;
      }

      connectGenRef.current += 1;

      if (transcriptBufferRef.current.trim()) {
        historyRef.current.push("assistant", transcriptBufferRef.current);
      }

      teardownRemoteTransport("idle_sleep");
      wakeAudioBufferRef.current.clear();
      preRollBufferRef.current.clear();
      pendingSilentSyncsRef.current = [];
      speechDetectorRef.current.reset(false);
      silenceTailRemainingRef.current = 0;

      setStatus("sleeping");
      if (errorMessage !== undefined) {
        setError(errorMessage);
      } else {
        setError(null);
      }
    },
    [setStatus, teardownRemoteTransport],
  );

  const scheduleIdleSleep = useCallback(() => {
    clearIdleSleepTimer();
    if (statusRef.current !== "connected") return;

    const idleSleepMs = resolveIdleSleepMs();
    const delayMs = activityTrackerRef.current.nextSleepDelayMs(Date.now(), idleSleepMs);
    if (delayMs === null) return;

    idleSleepTimerRef.current = setTimeout(() => {
      idleSleepTimerRef.current = null;
      if (statusRef.current !== "connected") return;
      if (activityTrackerRef.current.isBusy(Date.now())) {
        scheduleIdleSleep();
        return;
      }
      enterSleep();
    }, delayMs);
  }, [clearIdleSleepTimer, enterSleep, resolveIdleSleepMs]);

  // Re-arm idle timer if server-provided idleSleepMs changes while connected.
  useEffect(() => {
    if (statusRef.current === "connected") {
      scheduleIdleSleep();
    }
  }, [options.idleSleepMs, scheduleIdleSleep]);

  const enqueuePcmPlayback = useCallback(
    (base64Audio: string) => {
      const ctx = audioCtxRef.current;
      if (!ctx || ctx.state === "closed") return;
      if (ctx.state === "suspended") {
        void ctx.resume().catch(() => {});
      }

      const floats = pcm16Base64ToFloat32(base64Audio);
      if (floats.length === 0) return;

      const buffer = ctx.createBuffer(1, floats.length, TARGET_SAMPLE_RATE);
      buffer.getChannelData(0).set(floats);

      const source = ctx.createBufferSource();
      source.buffer = buffer;
      source.connect(ctx.destination);

      const startAt = Math.max(ctx.currentTime + 0.02, nextPlaybackTimeRef.current);
      nextPlaybackTimeRef.current = startAt + buffer.duration;

      const remainingMs = Math.max(0, Math.ceil((nextPlaybackTimeRef.current - ctx.currentTime) * 1000));
      activityTrackerRef.current.setPlaybackEndsAtMs(Date.now() + remainingMs);

      playbackSourcesRef.current.add(source);
      source.onended = () => {
        playbackSourcesRef.current.delete(source);
      };
      source.start(startAt);
    },
    [],
  );

  const applyMicEnabled = useCallback((enabled: boolean) => {
    const wasEnabled = micEnabledRef.current;
    micEnabledRef.current = enabled;
    if (wasEnabled && !enabled) {
      silenceTailRemainingRef.current = SILENCE_TAIL_FRAMES;
      preRollBufferRef.current.clear();
      speechDetectorRef.current.reset(false);
    } else if (enabled) {
      silenceTailRemainingRef.current = 0;
    }

    const stream = streamRef.current;
    if (!stream) return;
    for (const track of stream.getAudioTracks()) {
      track.enabled = enabled;
    }
  }, []);

  const disconnect = useCallback(() => {
    connectGenRef.current += 1;
    teardownRemoteTransport("disconnect");
    teardownMicPipeline();

    preRollBufferRef.current.clear();
    wakeAudioBufferRef.current.clear();
    historyRef.current.clear();
    pendingSilentSyncsRef.current = [];
    pendingTurnBoundaryPromptRef.current = null;
    speechDetectorRef.current.reset(true);
    silenceTailRemainingRef.current = 0;

    setPttActive(false);
    setStatus("idle");
  }, [setStatus, teardownMicPipeline, teardownRemoteTransport]);

  const handleRealtimeEvent = useCallback(
    async (raw: string) => {
      let event: Record<string, unknown>;
      try {
        event = JSON.parse(raw) as Record<string, unknown>;
      } catch {
        return;
      }

      const type = String(event.type ?? "");

      if (type === "error") {
        const errObj = event.error as { message?: string } | undefined;
        setError(errObj?.message ?? "Realtime session error");
        return;
      }

      // Barge-in: user started speaking, cut queued WebSocket audio playback immediately.
      if (type === "input_audio_buffer.speech_started") {
        if (transcriptBufferRef.current.trim()) {
          historyRef.current.push("assistant", `${transcriptBufferRef.current.trim()} [interrupted]`);
          transcriptBufferRef.current = "";
        }
        clearTurnBoundaryTimer();
        stopQueuedPlayback();
        activityTrackerRef.current.setUserSpeaking(true);
        clearIdleSleepTimer();
        return;
      }

      if (type === "input_audio_buffer.speech_stopped") {
        activityTrackerRef.current.setUserSpeaking(false);
        scheduleIdleSleep();
        return;
      }

      if (
        (type === "conversation.item.input_audio_transcription.completed" ||
          type === "input_audio_transcription.completed") &&
        typeof event.transcript === "string"
      ) {
        historyRef.current.push("user", event.transcript);
        return;
      }

      if (type === "response.created") {
        activityTrackerRef.current.setAssistantResponding(true);
        clearIdleSleepTimer();
        return;
      }

      if (type === "output_audio_buffer.started") {
        activityTrackerRef.current.setOutputAudioPlaying(true);
        clearIdleSleepTimer();
        return;
      }

      if (type === "output_audio_buffer.stopped" || type === "output_audio_buffer.cleared") {
        activityTrackerRef.current.setOutputAudioPlaying(false);
        scheduleIdleSleep();
        return;
      }

      if (
        (type === "response.output_audio.delta" || type === "response.audio.delta") &&
        typeof event.delta === "string"
      ) {
        activityTrackerRef.current.setAssistantResponding(true);
        clearIdleSleepTimer();
        enqueuePcmPlayback(event.delta);
        return;
      }

      if (
        (type === "response.output_audio_transcript.delta" ||
          type === "response.audio_transcript.delta") &&
        typeof event.delta === "string"
      ) {
        transcriptBufferRef.current += event.delta;
        setLastTranscript(transcriptBufferRef.current);
        return;
      }

      if (
        (type === "response.output_audio_transcript.done" ||
          type === "response.audio_transcript.done") &&
        typeof event.transcript === "string"
      ) {
        transcriptBufferRef.current = "";
        setLastTranscript(event.transcript);
        historyRef.current.push("assistant", event.transcript);
        return;
      }

      if (type === "response.function_call_arguments.done") {
        const callId = String(event.call_id ?? "");
        const name = String(event.name ?? "");
        const argsJson = typeof event.arguments === "string" ? event.arguments : "{}";
        if (!callId || !name) return;

        activityTrackerRef.current.beginToolCall();
        clearIdleSleepTimer();
        const callGen = connectGenRef.current;

        let output: unknown;
        try {
          output = await optionsRef.current.executeToolCall(name, argsJson);
        } catch (err) {
          output = { error: err instanceof Error ? err.message : String(err) };
        } finally {
          activityTrackerRef.current.endToolCall();
        }

        historyRef.current.recordToolCall(name, argsJson, output);

        if (connectGenRef.current !== callGen || statusRef.current !== "connected") {
          return;
        }

        sendRealtimeEvent({
          type: "conversation.item.create",
          item: {
            type: "function_call_output",
            call_id: callId,
            output: JSON.stringify(output),
          },
        });
        sendRealtimeEvent({ type: "response.create" });
        scheduleIdleSleep();
        return;
      }

      if (type === "response.done") {
        activityTrackerRef.current.setAssistantResponding(false);
        const response = event.response as { output?: Array<{ type?: string }> } | undefined;
        const hadToolCall = response?.output?.some((item) => item.type === "function_call");
        if (!hadToolCall) {
          const ctx = audioCtxRef.current;
          const remainingMs =
            ctx && nextPlaybackTimeRef.current > ctx.currentTime
              ? Math.ceil((nextPlaybackTimeRef.current - ctx.currentTime) * 1000) + 50
              : 0;
          if (remainingMs > 0) {
            activityTrackerRef.current.setPlaybackEndsAtMs(Date.now() + remainingMs);
          }
          clearTurnBoundaryTimer();
          if (remainingMs > 0) {
            turnBoundaryTimerRef.current = setTimeout(() => {
              turnBoundaryTimerRef.current = null;
              optionsRef.current.onTurnBoundary();
            }, remainingMs);
          } else {
            optionsRef.current.onTurnBoundary();
          }
        }
        scheduleIdleSleep();
      }
    },
    [
      clearIdleSleepTimer,
      clearTurnBoundaryTimer,
      enqueuePcmPlayback,
      scheduleIdleSleep,
      sendRealtimeEvent,
      stopQueuedPlayback,
    ],
  );

  // Forward reference so the audio worklet callback can trigger wakeFromSleep without circular hooks.
  const wakeFromSleepRef = useRef<() => Promise<void>>(async () => {});

  const handleMicFrame = useCallback(
    (frame: Float32Array) => {
      const phase = statusRef.current;
      const sampleRate = audioCtxRef.current?.sampleRate ?? TARGET_SAMPLE_RATE;

      if (phase === "connected") {
        if (micEnabledRef.current) {
          const vad = speechDetectorRef.current.processFrame(frame);
          if (vad.speechConfirmed) {
            scheduleIdleSleep();
          }
        }

        const ws = wsRef.current;
        if (ws && ws.readyState === WebSocket.OPEN) {
          const shouldSend = micEnabledRef.current || silenceTailRemainingRef.current > 0;
          if (!shouldSend) return;
          if (!micEnabledRef.current && silenceTailRemainingRef.current > 0) {
            silenceTailRemainingRef.current -= 1;
          }
          sendAudioFrameToWs(ws, frame, sampleRate);
        }
        return;
      }

      if (phase === "sleeping") {
        if (!micEnabledRef.current) {
          return;
        }
        preRollBufferRef.current.push(frame);
        const vad = speechDetectorRef.current.processFrame(frame);
        if (vad.speechConfirmed) {
          if (Date.now() - lastWakeFailedAtRef.current < WAKE_RETRY_COOLDOWN_MS) {
            return;
          }
          wakeAudioBufferRef.current.seed(preRollBufferRef.current.drain());
          speechDetectorRef.current.reset(false);
          void wakeFromSleepRef.current();
        }
        return;
      }

      if (phase === "waking") {
        const shouldCapture = micEnabledRef.current || silenceTailRemainingRef.current > 0;
        if (!shouldCapture) return;
        if (!micEnabledRef.current && silenceTailRemainingRef.current > 0) {
          silenceTailRemainingRef.current -= 1;
        }
        wakeAudioBufferRef.current.push(frame);
      }
    },
    [scheduleIdleSleep, sendAudioFrameToWs],
  );

  const handleMicFrameRef = useRef(handleMicFrame);
  handleMicFrameRef.current = handleMicFrame;

  const ensureMicPipeline = useCallback(async () => {
    if (
      streamRef.current &&
      audioCtxRef.current &&
      audioCtxRef.current.state !== "closed" &&
      workletNodeRef.current
    ) {
      if (audioCtxRef.current.state === "suspended") {
        await audioCtxRef.current.resume();
      }
      return;
    }

    teardownMicPipeline();

    const stream = await navigator.mediaDevices.getUserMedia({
      audio: {
        channelCount: 1,
        echoCancellation: true,
        noiseSuppression: true,
        autoGainControl: true,
      },
    });
    streamRef.current = stream;

    const initialEnabled = !mutedRef.current;
    micEnabledRef.current = initialEnabled;
    for (const track of stream.getAudioTracks()) {
      track.enabled = initialEnabled;
    }

    const audioCtx = new AudioContext({ sampleRate: TARGET_SAMPLE_RATE });
    audioCtxRef.current = audioCtx;
    if (audioCtx.state === "suspended") {
      await audioCtx.resume();
    }

    const blob = new Blob([PCM_WORKLET_SOURCE], { type: "application/javascript" });
    const workletUrl = URL.createObjectURL(blob);
    workletUrlRef.current = workletUrl;
    await audioCtx.audioWorklet.addModule(workletUrl);

    const sourceNode = audioCtx.createMediaStreamSource(stream);
    const workletNode = new AudioWorkletNode(audioCtx, "pcm-capture-processor");
    // Keep the worklet graph alive without playing mic audio locally.
    const silentGain = audioCtx.createGain();
    silentGain.gain.value = 0;
    sourceNode.connect(workletNode);
    workletNode.connect(silentGain);
    silentGain.connect(audioCtx.destination);

    sourceNodeRef.current = sourceNode;
    workletNodeRef.current = workletNode;
    silentGainRef.current = silentGain;

    workletNode.port.onmessage = (evt: MessageEvent<Float32Array>) => {
      handleMicFrameRef.current(evt.data);
    };
  }, [teardownMicPipeline]);

  const flushPostConnectQueues = useCallback(
    (ws: WebSocket | null) => {
      const sampleRate = audioCtxRef.current?.sampleRate ?? TARGET_SAMPLE_RATE;

      // Flush buffered pre-roll + wake speech frames immediately for WebSocket transport.
      const bufferedFrames = wakeAudioBufferRef.current.drain();
      if (ws && ws.readyState === WebSocket.OPEN && bufferedFrames.length > 0) {
        for (const frame of bufferedFrames) {
          sendAudioFrameToWs(ws, frame, sampleRate);
        }
      }

      // Flush any silent context syncs that arrived while /api/voice/session was in flight.
      if (pendingSilentSyncsRef.current.length > 0) {
        const queued = pendingSilentSyncsRef.current;
        pendingSilentSyncsRef.current = [];
        for (const text of queued) {
          sendRealtimeEvent({
            type: "conversation.item.create",
            item: {
              type: "message",
              role: "user",
              content: [{ type: "input_text", text }],
            },
          });
        }
      }

      // Flush any queued turn boundary prompt (e.g. Queue button clicked during standby).
      const pendingPrompt = pendingTurnBoundaryPromptRef.current;
      if (pendingPrompt) {
        pendingTurnBoundaryPromptRef.current = null;
        historyRef.current.push("context", pendingPrompt);
        activityTrackerRef.current.setAssistantResponding(true);
        clearIdleSleepTimer();
        sendRealtimeEvent({
          type: "conversation.item.create",
          item: {
            type: "message",
            role: "user",
            content: [{ type: "input_text", text: pendingPrompt }],
          },
        });
        sendRealtimeEvent({ type: "response.create" });
      }
    },
    [clearIdleSleepTimer, sendAudioFrameToWs, sendRealtimeEvent],
  );

  const connectElevenLabs = useCallback(
    async (session: ElevenLabsVoiceSessionResponse, gen: number, signal: AbortSignal) => {
      const ws = new WebSocket(session.wsUrl, [
        "realtime",
        `openai-insecure-api-key.${session.clientSecret}`,
      ]);
      wsRef.current = ws;

      await new Promise<void>((resolve, reject) => {
        let settled = false;
        const finish = (err?: Error) => {
          if (settled) return;
          settled = true;
          signal.removeEventListener("abort", onAbort);
          if (err) reject(err);
          else resolve();
        };

        const onAbort = () => {
          try {
            ws.close(1000, "aborted");
          } catch {
            // ignore
          }
          finish(new DOMException("Aborted", "AbortError"));
        };

        if (signal.aborted) {
          onAbort();
          return;
        }
        signal.addEventListener("abort", onAbort, { once: true });

        ws.onopen = () => {
          finish();
        };
        ws.onerror = () => {
          finish(new Error("ElevenLabs Realtime WebSocket connection failed."));
        };
        ws.onclose = (evt) => {
          if (!settled) {
            finish(
              new Error(
                `ElevenLabs Realtime WebSocket closed before open (${evt.code}${evt.reason ? `: ${evt.reason}` : ""})`,
              ),
            );
            return;
          }
          if (wsRef.current === ws && statusRef.current === "connected") {
            const errMsg =
              evt.code !== 1000 && evt.reason
                ? `Voice standby after disconnect (${evt.code}): ${evt.reason}`
                : undefined;
            enterSleep(errMsg);
          }
        };
      });

      if (connectGenRef.current !== gen) {
        try {
          ws.close(1000, "stale");
        } catch {
          // ignore
        }
        return;
      }

      ws.onmessage = (evt) => {
        void handleRealtimeEvent(String(evt.data));
      };

      setStatus("connected");
      flushPostConnectQueues(ws);
      scheduleIdleSleep();
    },
    [enterSleep, flushPostConnectQueues, handleRealtimeEvent, scheduleIdleSleep, setStatus],
  );

  const connectOpenAi = useCallback(
    async (session: OpenAiVoiceSessionResponse, gen: number, signal: AbortSignal) => {
      const stream = streamRef.current;
      if (!stream) {
        throw new Error("Microphone stream is not initialized.");
      }

      const pc = new RTCPeerConnection();
      pcRef.current = pc;

      const audioEl = audioElRef.current ?? document.createElement("audio");
      audioEl.autoplay = true;
      audioElRef.current = audioEl;
      pc.ontrack = (evt) => {
        audioEl.srcObject = evt.streams[0] ?? null;
      };
      pc.onconnectionstatechange = () => {
        if (pcRef.current !== pc || statusRef.current !== "connected") return;
        if (
          pc.connectionState === "disconnected" ||
          pc.connectionState === "failed" ||
          pc.connectionState === "closed"
        ) {
          enterSleep(
            pc.connectionState === "failed"
              ? "Voice standby after WebRTC disconnect; speak to resume."
              : undefined,
          );
        }
      };

      for (const track of stream.getAudioTracks()) {
        pc.addTrack(track, stream);
      }

      const dc = pc.createDataChannel("oai-events");
      dcRef.current = dc;
      dc.onmessage = (evt) => {
        void handleRealtimeEvent(String(evt.data));
      };

      const offer = await pc.createOffer();
      await pc.setLocalDescription(offer);

      const sdpResponse = await fetch("https://api.openai.com/v1/realtime/calls", {
        method: "POST",
        headers: {
          Authorization: `Bearer ${session.clientSecret}`,
          "Content-Type": "application/sdp",
        },
        body: offer.sdp,
        signal,
      });

      if (!sdpResponse.ok) {
        const msg = await sdpResponse.text().catch(() => "");
        throw new Error(
          `OpenAI Realtime WebRTC handshake failed (${sdpResponse.status}): ${msg.slice(0, 200)}`,
        );
      }

      const answerSdp = await sdpResponse.text();
      if (connectGenRef.current !== gen) return;

      await pc.setRemoteDescription({ type: "answer", sdp: answerSdp });
      await waitForDataChannelOpen(dc, signal, DATA_CHANNEL_OPEN_TIMEOUT_MS);
      if (connectGenRef.current !== gen) return;

      setStatus("connected");
      flushPostConnectQueues(null);
      scheduleIdleSleep();
    },
    [enterSleep, flushPostConnectQueues, handleRealtimeEvent, scheduleIdleSleep, setStatus],
  );

  const openSession = useCallback(
    async (resumedFromSleep: boolean) => {
      const gen = ++connectGenRef.current;
      teardownRemoteTransport("reconnect");

      setStatus(resumedFromSleep ? "waking" : "connecting");
      setError(null);

      const controller = new AbortController();
      abortControllerRef.current = controller;

      try {
        await ensureMicPipeline();
        if (connectGenRef.current !== gen) return;

        // Snapshot history before minting; clear pending silent syncs so only syncs arriving
        // mid-handshake are replayed over the newly opened transport.
        const historySnapshot = resumedFromSleep ? historyRef.current.snapshot() : [];
        pendingSilentSyncsRef.current = [];

        const requestBody: VoiceSessionRequest = {
          provider: providerRef.current,
          resumedFromSleep,
          ...(historySnapshot.length > 0 ? { conversationHistory: historySnapshot } : {}),
        };

        const sessionResp = await fetch("/api/voice/session", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify(requestBody),
          signal: controller.signal,
        });
        if (!sessionResp.ok) {
          const body = (await sessionResp.json().catch(() => ({}))) as { error?: string };
          throw new Error(body.error ?? `Failed to start voice session (${sessionResp.status})`);
        }
        const session = (await sessionResp.json()) as VoiceSessionResponse;
        if (connectGenRef.current !== gen) return;

        if (session.provider === "elevenlabs") {
          await connectElevenLabs(session, gen, controller.signal);
        } else {
          await connectOpenAi(session, gen, controller.signal);
        }
      } catch (err) {
        if (
          connectGenRef.current !== gen ||
          (err instanceof DOMException && err.name === "AbortError")
        ) {
          return;
        }
        const message = err instanceof Error ? err.message : String(err);
        if (resumedFromSleep && streamRef.current && workletNodeRef.current) {
          lastWakeFailedAtRef.current = Date.now();
          teardownRemoteTransport("wake_failed");
          wakeAudioBufferRef.current.clear();
          preRollBufferRef.current.clear();
          speechDetectorRef.current.reset(false);
          setStatus("sleeping");
          setError(`Auto-resume failed: ${message}`);
        } else {
          disconnect();
          setStatus("error");
          setError(message);
        }
      } finally {
        if (abortControllerRef.current === controller) {
          abortControllerRef.current = null;
        }
      }
    },
    [
      connectElevenLabs,
      connectOpenAi,
      disconnect,
      ensureMicPipeline,
      setStatus,
      teardownRemoteTransport,
    ],
  );

  const connect = useCallback(async () => {
    historyRef.current.clear();
    wakeAudioBufferRef.current.clear();
    preRollBufferRef.current.clear();
    pendingTurnBoundaryPromptRef.current = null;
    await openSession(false);
  }, [openSession]);

  const wake = useCallback(async () => {
    if (statusRef.current === "connected" || statusRef.current === "waking") return;
    if (statusRef.current !== "sleeping" || !streamRef.current || !workletNodeRef.current) {
      await openSession(historyRef.current.size > 0);
      return;
    }
    await openSession(true);
  }, [openSession]);

  wakeFromSleepRef.current = wake;

  const sleep = useCallback(() => {
    enterSleep();
  }, [enterSleep]);

  const injectSilentContext = useCallback(
    (text: string) => {
      historyRef.current.push("context", text);
      if (statusRef.current === "connected") {
        sendRealtimeEvent({
          type: "conversation.item.create",
          item: {
            type: "message",
            role: "user",
            content: [{ type: "input_text", text }],
          },
        });
      } else if (statusRef.current === "waking") {
        pendingSilentSyncsRef.current.push(text);
      }
    },
    [sendRealtimeEvent],
  );

  const injectTurnBoundaryPrompt = useCallback(
    (prompt: string) => {
      if (statusRef.current === "connected") {
        historyRef.current.push("context", prompt);
        activityTrackerRef.current.setAssistantResponding(true);
        clearIdleSleepTimer();
        sendRealtimeEvent({
          type: "conversation.item.create",
          item: {
            type: "message",
            role: "user",
            content: [{ type: "input_text", text: prompt }],
          },
        });
        sendRealtimeEvent({ type: "response.create" });
        return;
      }
      if (statusRef.current === "sleeping") {
        pendingTurnBoundaryPromptRef.current = prompt;
        void wake();
        return;
      }
      if (statusRef.current === "waking") {
        pendingTurnBoundaryPromptRef.current = prompt;
      }
    },
    [clearIdleSleepTimer, sendRealtimeEvent, wake],
  );

  const toggleMute = useCallback(() => {
    setMuted((prev) => {
      const next = !prev;
      applyMicEnabled(!next);
      return next;
    });
  }, [applyMicEnabled]);

  // Push-to-talk: hold Space while muted (outside text inputs) to temporarily unmute
  // and wake immediately if currently in standby.
  useEffect(() => {
    const isTypingTarget = (target: EventTarget | null): boolean => {
      if (!(target instanceof HTMLElement)) return false;
      const tag = target.tagName;
      return tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT" || target.isContentEditable;
    };

    const onKeyDown = (e: KeyboardEvent) => {
      if (e.code !== "Space" || e.repeat || !mutedRef.current || isTypingTarget(e.target)) return;
      const phase = statusRef.current;
      if (phase !== "connected" && phase !== "sleeping" && phase !== "waking") return;
      e.preventDefault();
      setPttActive(true);
      applyMicEnabled(true);
      if (phase === "sleeping") {
        void wake();
      }
    };

    const onKeyUp = (e: KeyboardEvent) => {
      if (e.code !== "Space" || !mutedRef.current) return;
      setPttActive(false);
      applyMicEnabled(false);
    };

    window.addEventListener("keydown", onKeyDown);
    window.addEventListener("keyup", onKeyUp);
    return () => {
      window.removeEventListener("keydown", onKeyDown);
      window.removeEventListener("keyup", onKeyUp);
    };
  }, [applyMicEnabled, wake]);

  useEffect(() => disconnect, [disconnect]);

  return {
    provider,
    setProvider,
    status,
    error,
    muted,
    pttActive,
    lastTranscript,
    connect,
    disconnect,
    sleep,
    wake,
    toggleMute,
    injectSilentContext,
    injectTurnBoundaryPrompt,
  };
}
