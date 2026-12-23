import { useCallback, useEffect, useRef, useState } from "react";
import type {
  ElevenLabsVoiceSessionResponse,
  OpenAiVoiceSessionResponse,
  OrchestratorMessage,
  VoiceProvider,
  VoiceSessionResponse,
} from "@hypersession/shared";
import { formatToolCallSummary } from "../lib/conversation.ts";

export type VoiceConnectionState = "idle" | "connecting" | "connected" | "error";
export type VoiceSpeakerState = "user" | "assistant" | null;

export interface UseVoiceSessionOptions {
  defaultProvider?: VoiceProvider;
  executeToolCall: (name: string, argumentsJson: string) => Promise<unknown>;
  onTurnBoundary: () => void;
  onCommitMessage?: (message: OrchestratorMessage) => void;
}

export interface VoiceSessionHandle {
  provider: VoiceProvider;
  setProvider: (provider: VoiceProvider) => void;
  status: VoiceConnectionState;
  error: string | null;
  muted: boolean;
  pttActive: boolean;
  speakingRole: VoiceSpeakerState;
  lastTranscript: string | null;
  liveMessages: OrchestratorMessage[];
  connect: () => Promise<void>;
  disconnect: () => void;
  toggleMute: () => void;
  sendTextMessage: (text: string) => boolean;
  clearLiveMessages: () => void;
  injectSilentContext: (text: string) => void;
  injectTurnBoundaryPrompt: (prompt: string, systemLabel?: string | null) => void;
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
  const [speakingRole, setSpeakingRole] = useState<VoiceSpeakerState>(null);
  const [lastTranscript, setLastTranscript] = useState<string | null>(null);
  const [liveMessages, setLiveMessages] = useState<OrchestratorMessage[]>([]);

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
  const activeAssistantIdRef = useRef<string | null>(null);
  const liveMessagesRef = useRef<OrchestratorMessage[]>([]);
  const providerRef = useRef<VoiceProvider>(provider);
  providerRef.current = provider;

  const optionsRef = useRef(options);
  optionsRef.current = options;

  const mutedRef = useRef(muted);
  mutedRef.current = muted;

  const upsertLiveMessage = useCallback(
    (
      id: string,
      updater: (existing: OrchestratorMessage | undefined) => OrchestratorMessage | null,
      commit = false,
    ) => {
      const prev = liveMessagesRef.current;
      const idx = prev.findIndex((m) => m.id === id);
      const existing = idx >= 0 ? prev[idx] : undefined;
      const updated = updater(existing);

      let next: OrchestratorMessage[];
      if (updated === null) {
        if (idx < 0) return;
        next = [...prev.slice(0, idx), ...prev.slice(idx + 1)];
      } else if (idx >= 0) {
        next = [...prev.slice(0, idx), updated, ...prev.slice(idx + 1)];
      } else {
        next = [...prev, updated];
      }

      liveMessagesRef.current = next;
      setLiveMessages(next);

      if (commit && updated && updated.text.trim()) {
        optionsRef.current.onCommitMessage?.({ ...updated, streaming: false });
      }
    },
    [],
  );

  const clearLiveMessages = useCallback(() => {
    liveMessagesRef.current = [];
    activeAssistantIdRef.current = null;
    setLiveMessages([]);
    setLastTranscript(null);
  }, []);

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

  const sendTextMessage = useCallback(
    (rawText: string): boolean => {
      const text = rawText.trim();
      if (!text) return false;
      const sent = sendRealtimeEvent({
        type: "conversation.item.create",
        item: {
          type: "message",
          role: "user",
          content: [{ type: "input_text", text }],
        },
      });
      if (!sent) return false;
      sendRealtimeEvent({ type: "response.create" });

      const now = new Date().toISOString();
      const id = `user_${crypto.randomUUID()}`;
      upsertLiveMessage(
        id,
        () => ({
          id,
          role: "user",
          text,
          streaming: false,
          provider: providerRef.current,
          createdAt: now,
          updatedAt: now,
        }),
        true,
      );
      return true;
    },
    [sendRealtimeEvent, upsertLiveMessage],
  );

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
    (prompt: string, systemLabel?: string | null) => {
      const sent = sendRealtimeEvent({
        type: "conversation.item.create",
        item: {
          type: "message",
          role: "user",
          content: [{ type: "input_text", text: prompt }],
        },
      });
      if (sent) {
        sendRealtimeEvent({ type: "response.create" });
      }
      if (systemLabel?.trim()) {
        const now = new Date().toISOString();
        const id = `sys_${crypto.randomUUID()}`;
        upsertLiveMessage(
          id,
          () => ({
            id,
            role: "system",
            text: systemLabel.trim(),
            streaming: false,
            provider: providerRef.current,
            createdAt: now,
            updatedAt: now,
          }),
          true,
        );
      }
    },
    [sendRealtimeEvent, upsertLiveMessage],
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

    // Finalize any in-flight streaming assistant message before disconnecting.
    const activeId = activeAssistantIdRef.current;
    if (activeId) {
      activeAssistantIdRef.current = null;
      upsertLiveMessage(
        activeId,
        (existing) =>
          existing && existing.text.trim()
            ? { ...existing, streaming: false, updatedAt: new Date().toISOString() }
            : null,
        true,
      );
    }

    silenceTailRemainingRef.current = 0;
    setSpeakingRole(null);
    setPttActive(false);
    setStatus("idle");
  }, [clearTurnBoundaryTimer, stopQueuedPlayback, upsertLiveMessage]);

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
        setSpeakingRole("user");
        clearTurnBoundaryTimer();
        stopQueuedPlayback();
        return;
      }

      if (type === "input_audio_buffer.speech_stopped") {
        setSpeakingRole((prev) => (prev === "user" ? null : prev));
        return;
      }

      // Reserve user speech turn in chronological order before assistant replies stream.
      if (type === "input_audio_buffer.committed") {
        const itemId = typeof event.item_id === "string" ? event.item_id : "";
        if (itemId) {
          const now = new Date().toISOString();
          upsertLiveMessage(itemId, (existing) =>
            existing ?? {
              id: itemId,
              role: "user",
              text: "",
              streaming: true,
              provider: providerRef.current,
              createdAt: now,
              updatedAt: now,
            },
          );
        }
        return;
      }

      if (
        type === "conversation.item.input_audio_transcription.delta" &&
        typeof event.delta === "string"
      ) {
        const itemId =
          typeof event.item_id === "string" && event.item_id
            ? event.item_id
            : `user_${crypto.randomUUID()}`;
        const now = new Date().toISOString();
        upsertLiveMessage(itemId, (existing) => ({
          id: itemId,
          role: "user",
          text: `${existing?.text ?? ""}${event.delta as string}`,
          streaming: true,
          provider: providerRef.current,
          createdAt: existing?.createdAt ?? now,
          updatedAt: now,
        }));
        return;
      }

      if (type === "conversation.item.input_audio_transcription.completed") {
        const itemId =
          typeof event.item_id === "string" && event.item_id
            ? event.item_id
            : `user_${crypto.randomUUID()}`;
        const transcript = typeof event.transcript === "string" ? event.transcript.trim() : "";
        const now = new Date().toISOString();
        if (!transcript) {
          upsertLiveMessage(itemId, () => null);
          return;
        }
        upsertLiveMessage(
          itemId,
          (existing) => ({
            id: itemId,
            role: "user",
            text: transcript,
            streaming: false,
            provider: providerRef.current,
            createdAt: existing?.createdAt ?? now,
            updatedAt: now,
          }),
          true,
        );
        return;
      }

      if (type === "conversation.item.input_audio_transcription.failed") {
        const itemId = typeof event.item_id === "string" ? event.item_id : "";
        if (itemId) {
          upsertLiveMessage(itemId, (existing) => (existing?.text.trim() ? { ...existing, streaming: false } : null));
        }
        return;
      }

      if (
        (type === "response.output_audio.delta" || type === "response.audio.delta") &&
        typeof event.delta === "string"
      ) {
        setSpeakingRole("assistant");
        enqueuePcmPlayback(event.delta);
        return;
      }

      if (
        (type === "response.output_audio_transcript.delta" ||
          type === "response.audio_transcript.delta" ||
          type === "response.output_text.delta" ||
          type === "response.text.delta") &&
        typeof event.delta === "string"
      ) {
        setSpeakingRole("assistant");
        const eventId =
          (typeof event.item_id === "string" && event.item_id) ||
          (typeof event.response_id === "string" && event.response_id) ||
          activeAssistantIdRef.current ||
          `asst_${crypto.randomUUID()}`;
        activeAssistantIdRef.current = eventId;
        const delta = event.delta;
        const now = new Date().toISOString();
        let combined = delta;
        upsertLiveMessage(eventId, (existing) => {
          combined = `${existing?.text ?? ""}${delta}`;
          return {
            id: eventId,
            role: "assistant",
            text: combined,
            streaming: true,
            provider: providerRef.current,
            createdAt: existing?.createdAt ?? now,
            updatedAt: now,
          };
        });
        setLastTranscript(combined);
        return;
      }

      if (
        type === "response.output_audio_transcript.done" ||
        type === "response.audio_transcript.done" ||
        type === "response.output_text.done" ||
        type === "response.text.done"
      ) {
        const rawText =
          typeof event.transcript === "string"
            ? event.transcript
            : typeof event.text === "string"
              ? event.text
              : "";
        const finalText = rawText.trim();
        const eventId =
          (typeof event.item_id === "string" && event.item_id) ||
          (typeof event.response_id === "string" && event.response_id) ||
          activeAssistantIdRef.current ||
          `asst_${crypto.randomUUID()}`;
        if (activeAssistantIdRef.current === eventId) {
          activeAssistantIdRef.current = null;
        }
        const now = new Date().toISOString();
        if (!finalText) {
          upsertLiveMessage(eventId, () => null);
          return;
        }
        upsertLiveMessage(
          eventId,
          (existing) => ({
            id: eventId,
            role: "assistant",
            text: finalText,
            streaming: false,
            provider: providerRef.current,
            createdAt: existing?.createdAt ?? now,
            updatedAt: now,
          }),
          true,
        );
        setLastTranscript(finalText);
        return;
      }

      if (type === "response.function_call_arguments.done") {
        const callId = String(event.call_id ?? "");
        const name = String(event.name ?? "");
        const argsJson = typeof event.arguments === "string" ? event.arguments : "{}";
        if (!callId || !name) return;

        const toolMsgId = `tool_${callId}`;
        const startedAt = new Date().toISOString();
        upsertLiveMessage(toolMsgId, () => ({
          id: toolMsgId,
          role: "tool",
          text: formatToolCallSummary(name, argsJson),
          toolName: name,
          toolOk: null,
          streaming: true,
          provider: providerRef.current,
          createdAt: startedAt,
          updatedAt: startedAt,
        }));

        let output: unknown;
        let toolError: string | undefined;
        try {
          output = await optionsRef.current.executeToolCall(name, argsJson);
        } catch (err) {
          toolError = err instanceof Error ? err.message : String(err);
          output = { error: toolError };
        }

        upsertLiveMessage(
          toolMsgId,
          (existing) => ({
            id: toolMsgId,
            role: "tool",
            text: formatToolCallSummary(name, argsJson, toolError),
            toolName: name,
            toolOk: !toolError,
            streaming: false,
            provider: providerRef.current,
            createdAt: existing?.createdAt ?? startedAt,
            updatedAt: new Date().toISOString(),
          }),
          true,
        );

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
        setSpeakingRole((prev) => (prev === "assistant" ? null : prev));

        // Finalize any interrupted/cancelled assistant turn that didn't emit transcript.done.
        const pendingId = activeAssistantIdRef.current;
        if (pendingId) {
          activeAssistantIdRef.current = null;
          upsertLiveMessage(
            pendingId,
            (existing) =>
              existing && existing.text.trim()
                ? { ...existing, streaming: false, updatedAt: new Date().toISOString() }
                : null,
            true,
          );
        }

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
    [
      clearTurnBoundaryTimer,
      enqueuePcmPlayback,
      sendRealtimeEvent,
      stopQueuedPlayback,
      upsertLiveMessage,
    ],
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
    speakingRole,
    lastTranscript,
    liveMessages,
    connect,
    disconnect,
    toggleMute,
    sendTextMessage,
    clearLiveMessages,
    injectSilentContext,
    injectTurnBoundaryPrompt,
  };
}
