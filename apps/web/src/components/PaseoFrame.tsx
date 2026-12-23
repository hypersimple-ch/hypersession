import { useEffect, useRef, useState, type SyntheticEvent } from "react";
import {
  buildPaseoAgentUrl,
  type PaseoConnectionStatus,
  type Worker,
} from "@hypersession/shared";

interface PaseoFrameProps {
  worker: Worker | null;
  paseo: PaseoConnectionStatus | null;
  onDispatch: (workerId: string, message: string) => Promise<void>;
}

const PASEO_BOOTSTRAP_SETTLE_MS = 1500;

const LOOPBACK_HOST_MAP: Record<string, true> = {
  localhost: true,
  "127.0.0.1": true,
};

function resolveLoopbackPaseoBaseUrl(rawUrl: string): string {
  const normalized = rawUrl.replace(/\/+$/, "");
  if (typeof window === "undefined") return normalized;
  try {
    const parsed = new URL(normalized);
    const pageHost = window.location.hostname;
    if (LOOPBACK_HOST_MAP[parsed.hostname] && LOOPBACK_HOST_MAP[pageHost] && parsed.hostname !== pageHost) {
      parsed.hostname = pageHost;
      return parsed.toString().replace(/\/+$/, "");
    }
  } catch {
    // Keep original URL if parsing fails.
  }
  return normalized;
}

function isPaseoBootstrapped(key: string | null): boolean {
  if (!key || typeof window === "undefined") return true;
  try {
    return window.localStorage.getItem(key) === "1";
  } catch {
    return true;
  }
}

export function PaseoFrame({ worker, paseo, onDispatch }: PaseoFrameProps) {
  const [draft, setDraft] = useState("");
  const [sending, setSending] = useState(false);

  const paseoBaseUrl = paseo?.url ? resolveLoopbackPaseoBaseUrl(paseo.url) : null;
  const bootstrapKey =
    paseo?.connected && paseoBaseUrl && paseo.serverId
      ? `hypersession:paseo-bootstrapped:${paseoBaseUrl}:${paseo.serverId}`
      : null;

  const [bootstrapped, setBootstrapped] = useState(() => isPaseoBootstrapped(bootstrapKey));
  const bootstrapTimerRef = useRef<number | null>(null);

  useEffect(() => {
    if (bootstrapTimerRef.current !== null) {
      window.clearTimeout(bootstrapTimerRef.current);
      bootstrapTimerRef.current = null;
    }
    setBootstrapped(isPaseoBootstrapped(bootstrapKey));
    return () => {
      if (bootstrapTimerRef.current !== null) {
        window.clearTimeout(bootstrapTimerRef.current);
        bootstrapTimerRef.current = null;
      }
    };
  }, [bootstrapKey]);

  function handleBootstrapFrameLoad(): void {
    if (!bootstrapKey || bootstrapped || bootstrapTimerRef.current !== null) return;
    bootstrapTimerRef.current = window.setTimeout(() => {
      bootstrapTimerRef.current = null;
      try {
        window.localStorage.setItem(bootstrapKey, "1");
      } catch {
        // Ignore storage errors in restricted contexts.
      }
      setBootstrapped(true);
    }, PASEO_BOOTSTRAP_SETTLE_MS);
  }

  const bootstrapFrame =
    !bootstrapped && paseoBaseUrl && bootstrapKey ? (
      <iframe
        key={`bootstrap:${bootstrapKey}`}
        src={`${paseoBaseUrl}/`}
        title="Paseo host bootstrap"
        aria-hidden="true"
        tabIndex={-1}
        style={{ display: "none" }}
        onLoad={handleBootstrapFrameLoad}
      />
    ) : null;

  if (!worker) {
    return (
      <main className="stage stage-empty">
        {bootstrapFrame}
        <div className="empty-card">
          <h2>No Worker in Focus</h2>
          <p>
            Select a Worker on the left or tell the Orchestrator to start one. When a background
            Worker finishes at a Turn Boundary, Focus switches here automatically.
          </p>
        </div>
      </main>
    );
  }

  const iframeUrl =
    paseoBaseUrl && paseo?.serverId && worker.paseoAgentId
      ? buildPaseoAgentUrl(paseoBaseUrl, paseo.serverId, worker.paseoAgentId, worker.workspaceId)
      : null;

  async function handleSubmit(e: SyntheticEvent<HTMLFormElement>): Promise<void> {
    e.preventDefault();
    const text = draft.trim();
    if (!text || !worker || sending) return;
    setSending(true);
    try {
      await onDispatch(worker.id, text);
      setDraft("");
    } finally {
      setSending(false);
    }
  }

  return (
    <main className="stage">
      <div className="stage-bar">
        <div className="stage-meta">
          <strong>{worker.name}</strong>
          <span className={`badge badge-${worker.status}`}>{worker.status}</span>
          <span className="mono">{worker.worktreePath ?? worker.repoPath}</span>
          {worker.branchName && <span className="pill">{worker.branchName}</span>}
        </div>
        {iframeUrl && (
          <a className="btn-xs" href={iframeUrl} target="_blank" rel="noreferrer">
            Open in Paseo ↗
          </a>
        )}
      </div>

      <div className="stage-body">
        {bootstrapFrame}
        {iframeUrl && bootstrapped ? (
          <iframe
            key={iframeUrl}
            src={iframeUrl}
            title={`Paseo Worker — ${worker.name}`}
            className="paseo-iframe"
          />
        ) : iframeUrl ? (
          <div className="empty-card">
            <h3>Initializing Paseo session…</h3>
            <p>Registering Paseo host before opening {worker.name}.</p>
          </div>
        ) : (
          <div className="empty-card">
            <h3>Paseo Web UI unavailable</h3>
            <p>
              Waiting for Paseo daemon at <code>{paseo?.url ?? "http://127.0.0.1:6767"}</code> to
              provide its <code>serverId</code>.
            </p>
          </div>
        )}
      </div>

      <form className="quick-dispatch" onSubmit={(e) => void handleSubmit(e)}>
        <input
          type="text"
          value={draft}
          onChange={(e) => setDraft(e.target.value)}
          placeholder={`Dispatch directly to ${worker.name} (steer)…`}
        />
        <button type="submit" className="btn btn-primary" disabled={sending || !draft.trim()}>
          {sending ? "Sending…" : "Dispatch"}
        </button>
      </form>
    </main>
  );
}
