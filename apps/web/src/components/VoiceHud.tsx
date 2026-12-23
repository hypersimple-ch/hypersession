import {
  Bell,
  MessageSquare,
  Mic,
  MicOff,
  PhoneOff,
  Plus,
} from "lucide-react";
import type { HypersessionState, VoiceProvider, Worker } from "@hypersession/shared";
import type { VoiceSessionHandle } from "../hooks/useVoiceSession.ts";

interface VoiceHudProps {
  state: HypersessionState | null;
  wsConnected: boolean;
  voice: VoiceSessionHandle;
  focusedWorker: Worker | null;
  conversationOpen: boolean;
  conversationCount: number;
  onToggleConversation: () => void;
  onOpenNewWorker: () => void;
  onTriggerTurnBoundary: () => void;
}

export function VoiceHud({
  state,
  wsConnected,
  voice,
  focusedWorker,
  conversationOpen,
  conversationCount,
  onToggleConversation,
  onOpenNewWorker,
  onTriggerTurnBoundary,
}: VoiceHudProps) {
  const queueCount = state?.attentionQueue.length ?? 0;
  const paseoConnected = state?.paseo.connected ?? false;

  const liveStatusText =
    voice.status === "connected"
      ? voice.speakingRole === "assistant"
        ? "Orchestrator speaking"
        : voice.speakingRole === "user"
          ? "Listening…"
          : voice.pttActive
            ? "Push-to-talk live"
            : voice.muted
              ? "Muted — hold Space to talk"
              : "Mic live"
      : null;

  return (
    <header className="hud">
      <div className="hud-left">
        <span className="brand">Hypersession</span>
        <span
          className="status-chip"
          title={wsConnected ? "Hypersession server WebSocket connected" : "Server offline"}
        >
          <span
            className={`status-dot ${wsConnected ? "status-dot-success" : "status-dot-danger"}`}
            aria-hidden="true"
          />
          <span>Server</span>
        </span>
        <span
          className="status-chip"
          title={state?.paseo.error ?? state?.paseo.url ?? "Paseo daemon"}
        >
          <span
            className={`status-dot ${paseoConnected ? "status-dot-success" : "status-dot-warning"}`}
            aria-hidden="true"
          />
          <span>Paseo</span>
        </span>
        {focusedWorker && (
          <span className="pill pill-focus" title={`Focused worker: ${focusedWorker.name}`}>
            {focusedWorker.name}
          </span>
        )}
      </div>

      <div className="hud-center">
        {voice.error ? (
          <span className="hud-error" role="alert">
            {voice.error}
          </span>
        ) : liveStatusText ? (
          <span className="hud-voice-status">
            <span
              className={`status-dot ${
                voice.speakingRole === "assistant"
                  ? "status-dot-running"
                  : voice.muted && !voice.pttActive
                    ? "status-dot-warning"
                    : "status-dot-success"
              }`}
              aria-hidden="true"
            />
            <span>{liveStatusText}</span>
          </span>
        ) : null}
      </div>

      <div className="hud-right">
        {queueCount > 0 && (
          <button
            type="button"
            className="btn btn-sm btn-warning"
            onClick={onTriggerTurnBoundary}
            title="Drain Attention Queue now"
          >
            <Bell size={12} strokeWidth={1.5} aria-hidden="true" />
            <span className="tabular-nums">Queue ({queueCount})</span>
          </button>
        )}

        <button type="button" className="btn btn-sm btn-secondary" onClick={onOpenNewWorker}>
          <Plus size={12} strokeWidth={1.5} aria-hidden="true" />
          <span>Worker</span>
        </button>

        <select
          className="provider-select"
          aria-label="Voice provider"
          value={voice.provider}
          disabled={voice.status === "connected" || voice.status === "connecting"}
          onChange={(e) => voice.setProvider(e.target.value as VoiceProvider)}
        >
          <option value="elevenlabs">
            ElevenLabs{state?.voice.elevenlabs.configured ? "" : " (unconfigured)"}
          </option>
          <option value="openai">
            OpenAI Realtime{state?.voice.openai.configured ? "" : " (unconfigured)"}
          </option>
        </select>

        {voice.status === "connected" ? (
          <>
            <button
              type="button"
              className={`btn btn-sm ${
                voice.muted && !voice.pttActive ? "btn-warning" : "btn-secondary"
              }`}
              onClick={voice.toggleMute}
              title="Toggle Mute (hold Space to talk while muted)"
            >
              {voice.muted && !voice.pttActive ? (
                <MicOff size={12} strokeWidth={1.5} aria-hidden="true" />
              ) : (
                <Mic size={12} strokeWidth={1.5} aria-hidden="true" />
              )}
              <span>
                {voice.pttActive ? "PTT Live" : voice.muted ? "Muted" : "Mic Live"}
              </span>
            </button>
            <button
              type="button"
              className="btn btn-sm btn-outline"
              onClick={voice.disconnect}
              title="Disconnect voice session"
            >
              <PhoneOff size={12} strokeWidth={1.5} aria-hidden="true" />
              <span>Disconnect</span>
            </button>
          </>
        ) : (
          <button
            type="button"
            className="btn btn-sm btn-default"
            disabled={voice.status === "connecting"}
            onClick={() => void voice.connect()}
          >
            <Mic size={12} strokeWidth={1.5} aria-hidden="true" />
            <span>{voice.status === "connecting" ? "Connecting…" : "Start Voice"}</span>
          </button>
        )}

        <button
          type="button"
          className={`toolbar-toggle-btn ${conversationOpen ? "is-active" : ""}`}
          onClick={onToggleConversation}
          aria-pressed={conversationOpen}
          title={conversationOpen ? "Hide Orchestrator conversation" : "Show Orchestrator conversation"}
        >
          <MessageSquare size={14} strokeWidth={1.5} aria-hidden="true" />
          {conversationCount > 0 && <span className="tabular-nums">{conversationCount}</span>}
        </button>
      </div>
    </header>
  );
}
