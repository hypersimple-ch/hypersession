import { useEffect, useRef, useState, type SyntheticEvent } from "react";
import { ArrowUp, ExternalLink, GitBranch, Layers } from "lucide-react";
import {
  buildPaseoAgentUrl,
  type PaseoConnectionStatus,
  type Worker,
  type WorkerStatus,
} from "@hypersession/shared";

const STATUS_LABEL: Record<WorkerStatus, string> = {
  idle: "Idle",
  running: "Running",
  needs_input: "Needs input",
  completed: "Done",
  failed: "Failed",
  archived: "Archived",
};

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
    if (
      LOOPBACK_HOST_MAP[parsed.hostname] &&
      LOOPBACK_HOST_MAP[pageHost] &&
      parsed.hostname !== pageHost
    ) {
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
        <div className="empty-state">
          <Layers size={20} strokeWidth={1.5} className="icon-extra-muted" aria-hidden="true" />
          <h2 className="empty-state-title">No worker in focus</h2>
          <p className="empty-state-copy">
            Select a worker on the left or ask the Orchestrator to start one. When a background
            worker finishes at a Turn Boundary, focus switches here automatically.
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
      <div className="pane-header">
        <div className="stage-meta">
          <span className="pane-title">{worker.name}</span>
          <span className={`status-badge status-badge-${worker.status}`}>
            {STATUS_LABEL[worker.status]}
          </span>
          <span className="mono">{worker.worktreePath ?? worker.repoPath}</span>
          {worker.branchName && (
            <span className="pill">
              <GitBranch size={12} strokeWidth={1.5} aria-hidden="true" />
              <span>{worker.branchName}</span>
            </span>
          )}
        </div>
        {iframeUrl && (
          <a
            className="btn btn-sm btn-ghost"
            href={iframeUrl}
            target="_blank"
            rel="noreferrer"
          >
            <span>Open in Paseo</span>
            <ExternalLink size={12} strokeWidth={1.5} aria-hidden="true" />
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
          <div className="empty-state">
            <h3 className="empty-state-title">Initializing Paseo session…</h3>
            <p className="empty-state-copy">Registering Paseo host before opening {worker.name}.</p>
          </div>
        ) : (
          <div className="empty-state">
            <h3 className="empty-state-title">Paseo Web UI unavailable</h3>
            <p className="empty-state-copy">
              Waiting for Paseo daemon at <code>{paseo?.url ?? "http://127.0.0.1:6767"}</code> to
              provide its <code>serverId</code>.
            </p>
          </div>
        )}
      </div>

      <form className="quick-dispatch" onSubmit={(e) => void handleSubmit(e)}>
        <input
          type="text"
          className="field-input"
          value={draft}
          onChange={(e) => setDraft(e.target.value)}
          placeholder={`Dispatch directly to ${worker.name} (steer)…`}
        />
        <button
          type="submit"
          className="composer-send-disc"
          disabled={sending || !draft.trim()}
          title="Dispatch to worker"
          aria-label="Dispatch to worker"
        >
          <ArrowUp size={14} strokeWidth={1.5} aria-hidden="true" />
        </button>
      </form>
    </main>
  );
}
