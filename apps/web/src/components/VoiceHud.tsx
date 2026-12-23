import type { HypersessionState, VoiceProvider, Worker } from "@hypersession/shared";
import type { VoiceSessionHandle } from "../hooks/useVoiceSession.ts";

interface VoiceHudProps {
  state: HypersessionState | null;
  wsConnected: boolean;
  voice: VoiceSessionHandle;
  focusedWorker: Worker | null;
  onOpenNewWorker: () => void;
  onTriggerTurnBoundary: () => void;
}

export function VoiceHud({
  state,
  wsConnected,
  voice,
  focusedWorker,
  onOpenNewWorker,
  onTriggerTurnBoundary,
}: VoiceHudProps) {
  const queueCount = state?.attentionQueue.length ?? 0;
  const paseoConnected = state?.paseo.connected ?? false;
  const isSessionActive =
    voice.status === "connected" ||
    voice.status === "sleeping" ||
    voice.status === "waking";
  const providerLocked =
    voice.status === "connected" ||
    voice.status === "connecting" ||
    voice.status === "waking";

  return (
    <header className="hud">
      <div className="hud-left">
        <span className="brand">Hypersession</span>
        <span className={`pill ${wsConnected ? "pill-ok" : "pill-err"}`}>
          Server {wsConnected ? "WS" : "offline"}
        </span>
        <span
          className={`pill ${paseoConnected ? "pill-ok" : "pill-warn"}`}
          title={state?.paseo.error ?? state?.paseo.url ?? ""}
        >
          Paseo {paseoConnected ? "connected" : "waiting"}
        </span>
        {voice.status === "sleeping" && (
          <span
            className="pill pill-sleep"
            title="Realtime API connection paused during silence; speak or hold Space to resume with context"
          >
            Voice standby
          </span>
        )}
        {voice.status === "waking" && (
          <span className="pill pill-warn">Voice waking…</span>
        )}
        {focusedWorker && (
          <span className="pill pill-focus">Focus: {focusedWorker.name}</span>
        )}
      </div>

      <div className="hud-center">
        {voice.error && <span className="hud-error">{voice.error}</span>}
        {!voice.error && voice.lastTranscript && (
          <span className="hud-transcript" title={voice.lastTranscript}>
            {voice.lastTranscript}
          </span>
        )}
      </div>

      <div className="hud-right">
        {queueCount > 0 && (
          <button
            type="button"
            className="btn btn-amber"
            onClick={onTriggerTurnBoundary}
            title="Drain Attention Queue now"
          >
            Queue ({queueCount})
          </button>
        )}

        <button type="button" className="btn" onClick={onOpenNewWorker}>
          + Worker
        </button>

        <select
          className="provider-select"
          aria-label="Voice provider"
          value={voice.provider}
          disabled={providerLocked}
          onChange={(e) => voice.setProvider(e.target.value as VoiceProvider)}
        >
          <option value="elevenlabs">
            ElevenLabs{state?.voice.elevenlabs.configured ? "" : " (unconfigured)"}
          </option>
          <option value="openai">
            OpenAI Realtime{state?.voice.openai.configured ? "" : " (unconfigured)"}
          </option>
        </select>

        {isSessionActive ? (
          <>
            <button
              type="button"
              className={`btn ${
                voice.muted && !voice.pttActive
                  ? "btn-muted"
                  : voice.status === "sleeping"
                    ? "btn-sleep"
                    : "btn-live"
              }`}
              onClick={voice.toggleMute}
              title="Toggle Mute (hold Space to talk while muted)"
            >
              {voice.pttActive
                ? "PTT Live"
                : voice.muted
                  ? voice.status === "sleeping"
                    ? "Standby · Muted"
                    : "Muted (Space)"
                  : voice.status === "sleeping"
                    ? "Standby · Mic"
                    : "Mic Live"}
            </button>
            {voice.status === "connected" && (
              <button
                type="button"
                className="btn"
                onClick={voice.sleep}
                title="Pause Realtime API connection now (auto-resumes on speech)"
              >
                Sleep
              </button>
            )}
            {voice.status === "sleeping" && (
              <button
                type="button"
                className="btn btn-primary"
                onClick={() => void voice.wake()}
                title="Reconnect Realtime API now with conversation context"
              >
                Wake
              </button>
            )}
            {voice.status === "waking" && (
              <button type="button" className="btn btn-primary" disabled>
                Waking…
              </button>
            )}
            <button type="button" className="btn btn-danger" onClick={voice.disconnect}>
              Disconnect
            </button>
          </>
        ) : (
          <button
            type="button"
            className="btn btn-primary"
            disabled={voice.status === "connecting"}
            onClick={() => void voice.connect()}
          >
            {voice.status === "connecting" ? "Connecting…" : "Start Voice"}
          </button>
        )}
      </div>
    </header>
  );
}
