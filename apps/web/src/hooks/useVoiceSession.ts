import { useCallback, useEffect, useRef, useState } from "react";
import type {
  ElevenLabsVoiceSessionResponse,
  OpenAiVoiceSessionResponse,
  VoiceProvider,
  VoiceSessionResponse,
} from "@hypersession/shared";

export type VoiceConnectionState = "idle" | "connecting" | "connected" | "error";

export interface UseVoiceSessionOptions {
  defaultProvider?: VoiceProvider;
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
  toggleMute: () => void;
  injectSilentContext: (text: string) => void;
  injectTurnBoundaryPrompt: (prompt: string) => void;
}

const TARGET_SAMPLE_RATE = 24000;
const SILENCE_TAIL_FRAMES = 8; // ~800ms of silence frames after muting so semantic_vad closes the turn cleanly

const PCM_WORKLET_SOURCE = `
class PcmCaptureProcessor extends AudioWorkletProcessor {
  constructor() {
    super();
    this._chunks = [];
    this._buffered = 0;
    this._chunkSize = Math.max(1024, Math.round(sampleRate * 0.1));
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

export function useVoiceSession(options: UseVoiceSessionOptions): VoiceSessionHandle {
  const [provider, setProviderState] = useState<VoiceProvider>(
    options.defaultProvider ?? "elevenlabs",
  );
  const [providerUserPicked, setProviderUserPicked] = useState(false);
  const [status, setStatus] = useState<VoiceConnectionState>("idle");
  const [error, setError] = useState<string | null>(null);
  const [muted, setMuted] = useState(false);
  const [pttActive, setPttActive] = useState(false);
  const [lastTranscript, setLastTranscript] = useState<string | null>(null);

  // OpenAI WebRTC refs
  const pcRef = useRef<RTCPeerConnection | null>(null);
  const dcRef = useRef<RTCDataChannel | null>(null);
  const audioElRef = useRef<HTMLAudioElement | null>(null);

  // ElevenLabs Realtime WebSocket + Web Audio refs
  const wsRef = useRef<WebSocket | null>(null);
  const audioCtxRef = useRef<AudioContext | null>(null);
  const workletNodeRef = useRef<AudioWorkletNode | null>(null);
  const workletUrlRef = useRef<string | null>(null);
  const playbackSourcesRef = useRef<Set<AudioBufferSourceNode>>(new Set());
  const nextPlaybackTimeRef = useRef<number>(0);
  const turnBoundaryTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  // Shared mic state
  const streamRef = useRef<MediaStream | null>(null);
  const micEnabledRef = useRef<boolean>(true);
  const silenceTailRemainingRef = useRef<number>(0);
  const transcriptBufferRef = useRef<string>("");

  const optionsRef = useRef(options);
  optionsRef.current = options;

  const mutedRef = useRef(muted);
  mutedRef.current = muted;

  useEffect(() => {
    if (!providerUserPicked && options.defaultProvider) {
      setProviderState(options.defaultProvider);
    }
  }, [options.defaultProvider, providerUserPicked]);

  const setProvider = useCallback((next: VoiceProvider) => {
    setProviderUserPicked(true);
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
  }, []);

  const clearTurnBoundaryTimer = useCallback(() => {
    if (turnBoundaryTimerRef.current) {
      clearTimeout(turnBoundaryTimerRef.current);
      turnBoundaryTimerRef.current = null;
    }
  }, []);

  const enqueuePcmPlayback = useCallback((base64Audio: string) => {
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

    playbackSourcesRef.current.add(source);
    source.onended = () => {
      playbackSourcesRef.current.delete(source);
    };
    source.start(startAt);
  }, []);

  const applyMicEnabled = useCallback((enabled: boolean) => {
    const wasEnabled = micEnabledRef.current;
    micEnabledRef.current = enabled;
    if (wasEnabled && !enabled) {
      silenceTailRemainingRef.current = SILENCE_TAIL_FRAMES;
    } else if (enabled) {
      silenceTailRemainingRef.current = 0;
    }

    const stream = streamRef.current;
    if (!stream) return;
    for (const track of stream.getAudioTracks()) {
      track.enabled = enabled;
    }
  }, []);

  const sendRealtimeEvent = useCallback((event: Record<string, unknown>) => {
    const ws = wsRef.current;
    if (ws && ws.readyState === WebSocket.OPEN) {
      ws.send(JSON.stringify(event));
      return;
    }
    const dc = dcRef.current;
    if (dc && dc.readyState === "open") {
      dc.send(JSON.stringify(event));
    }
  }, []);

  const injectSilentContext = useCallback(
    (text: string) => {
      sendRealtimeEvent({
        type: "conversation.item.create",
        item: {
          type: "message",
          role: "user",
          content: [{ type: "input_text", text }],
        },
      });
    },
    [sendRealtimeEvent],
  );

  const injectTurnBoundaryPrompt = useCallback(
    (prompt: string) => {
      sendRealtimeEvent({
        type: "conversation.item.create",
        item: {
          type: "message",
          role: "user",
          content: [{ type: "input_text", text: prompt }],
        },
      });
      sendRealtimeEvent({ type: "response.create" });
    },
    [sendRealtimeEvent],
  );

  const disconnect = useCallback(() => {
    clearTurnBoundaryTimer();
    stopQueuedPlayback();

    if (wsRef.current) {
      const ws = wsRef.current;
      wsRef.current = null;
      ws.onopen = null;
      ws.onmessage = null;
      ws.onerror = null;
      ws.onclose = null;
      try {
        ws.close(1000, "disconnect");
      } catch {
        // ignore
      }
    }

    if (workletNodeRef.current) {
      workletNodeRef.current.port.onmessage = null;
      workletNodeRef.current.disconnect();
      workletNodeRef.current = null;
    }
    if (workletUrlRef.current) {
      URL.revokeObjectURL(workletUrlRef.current);
      workletUrlRef.current = null;
    }
    if (audioCtxRef.current) {
      void audioCtxRef.current.close().catch(() => {});
      audioCtxRef.current = null;
    }

    dcRef.current?.close();
    dcRef.current = null;
    pcRef.current?.close();
    pcRef.current = null;
    if (streamRef.current) {
      for (const track of streamRef.current.getTracks()) track.stop();
      streamRef.current = null;
    }
    if (audioElRef.current) {
      audioElRef.current.srcObject = null;
    }

    transcriptBufferRef.current = "";
    silenceTailRemainingRef.current = 0;
    setPttActive(false);
    setStatus("idle");
  }, [clearTurnBoundaryTimer, stopQueuedPlayback]);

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
        clearTurnBoundaryTimer();
        stopQueuedPlayback();
        return;
      }

      if (
        (type === "response.output_audio.delta" || type === "response.audio.delta") &&
        typeof event.delta === "string"
      ) {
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
        return;
      }

      if (type === "response.function_call_arguments.done") {
        const callId = String(event.call_id ?? "");
        const name = String(event.name ?? "");
        const argsJson = typeof event.arguments === "string" ? event.arguments : "{}";
        if (!callId || !name) return;

        let output: unknown;
        try {
          output = await optionsRef.current.executeToolCall(name, argsJson);
        } catch (err) {
          output = { error: err instanceof Error ? err.message : String(err) };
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
        return;
      }

      if (type === "response.done") {
        const response = event.response as { output?: Array<{ type?: string }> } | undefined;
        const hadToolCall = response?.output?.some((item) => item.type === "function_call");
        if (!hadToolCall) {
          const ctx = audioCtxRef.current;
          const remainingMs =
            ctx && nextPlaybackTimeRef.current > ctx.currentTime
              ? Math.ceil((nextPlaybackTimeRef.current - ctx.currentTime) * 1000) + 50
              : 0;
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
      }
    },
    [clearTurnBoundaryTimer, enqueuePcmPlayback, sendRealtimeEvent, stopQueuedPlayback],
  );

  const connectElevenLabs = useCallback(
    async (session: ElevenLabsVoiceSessionResponse) => {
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
      workletNodeRef.current = workletNode;
      // Keep the worklet graph alive without playing mic audio locally.
      const silentGain = audioCtx.createGain();
      silentGain.gain.value = 0;
      sourceNode.connect(workletNode);
      workletNode.connect(silentGain);
      silentGain.connect(audioCtx.destination);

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
          if (err) reject(err);
          else resolve();
        };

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
          if (wsRef.current === ws) {
            setStatus("idle");
            if (evt.code !== 1000 && evt.reason) {
              setError(`Voice disconnected (${evt.code}): ${evt.reason}`);
            }
          }
        };
      });

      ws.onmessage = (evt) => {
        void handleRealtimeEvent(String(evt.data));
      };

      workletNode.port.onmessage = (evt: MessageEvent<Float32Array>) => {
        if (ws.readyState !== WebSocket.OPEN) return;
        const shouldSend = micEnabledRef.current || silenceTailRemainingRef.current > 0;
        if (!shouldSend) return;
        if (!micEnabledRef.current && silenceTailRemainingRef.current > 0) {
          silenceTailRemainingRef.current -= 1;
        }
        const resampled = resampleFloat32(evt.data, audioCtx.sampleRate, TARGET_SAMPLE_RATE);
        const audio = float32ToPcm16Base64(resampled);
        ws.send(JSON.stringify({ type: "input_audio_buffer.append", audio }));
      };

      setStatus("connected");
    },
    [handleRealtimeEvent],
  );

  const connectOpenAi = useCallback(
    async (session: OpenAiVoiceSessionResponse) => {
      const pc = new RTCPeerConnection();
      pcRef.current = pc;

      const audioEl = audioElRef.current ?? document.createElement("audio");
      audioEl.autoplay = true;
      audioElRef.current = audioEl;
      pc.ontrack = (evt) => {
        audioEl.srcObject = evt.streams[0] ?? null;
      };

      const stream = await navigator.mediaDevices.getUserMedia({ audio: true });
      streamRef.current = stream;
      const initialEnabled = !mutedRef.current;
      micEnabledRef.current = initialEnabled;
      for (const track of stream.getAudioTracks()) {
        track.enabled = initialEnabled;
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
      });

      if (!sdpResponse.ok) {
        const msg = await sdpResponse.text().catch(() => "");
        throw new Error(
          `OpenAI Realtime WebRTC handshake failed (${sdpResponse.status}): ${msg.slice(0, 200)}`,
        );
      }

      const answerSdp = await sdpResponse.text();
      await pc.setRemoteDescription({ type: "answer", sdp: answerSdp });
      setStatus("connected");
    },
    [handleRealtimeEvent],
  );

  const connect = useCallback(async () => {
    disconnect();
    setStatus("connecting");
    setError(null);

    try {
      const sessionResp = await fetch("/api/voice/session", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ provider }),
      });
      if (!sessionResp.ok) {
        const body = (await sessionResp.json().catch(() => ({}))) as { error?: string };
        throw new Error(body.error ?? `Failed to start voice session (${sessionResp.status})`);
      }
      const session = (await sessionResp.json()) as VoiceSessionResponse;

      if (session.provider === "elevenlabs") {
        await connectElevenLabs(session);
      } else {
        await connectOpenAi(session);
      }
    } catch (err) {
      disconnect();
      setStatus("error");
      setError(err instanceof Error ? err.message : String(err));
    }
  }, [connectElevenLabs, connectOpenAi, disconnect, provider]);

  const toggleMute = useCallback(() => {
    setMuted((prev) => {
      const next = !prev;
      applyMicEnabled(!next);
      return next;
    });
  }, [applyMicEnabled]);

  // Push-to-talk: hold Space while muted (outside text inputs) to temporarily unmute.
  useEffect(() => {
    const isTypingTarget = (target: EventTarget | null): boolean => {
      if (!(target instanceof HTMLElement)) return false;
      const tag = target.tagName;
      return tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT" || target.isContentEditable;
    };

    const onKeyDown = (e: KeyboardEvent) => {
      if (e.code !== "Space" || e.repeat || !mutedRef.current || isTypingTarget(e.target)) return;
      if (status !== "connected") return;
      e.preventDefault();
      setPttActive(true);
      applyMicEnabled(true);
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
  }, [applyMicEnabled, status]);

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
    toggleMute,
    injectSilentContext,
    injectTurnBoundaryPrompt,
  };
}
