import { useState, type SyntheticEvent } from "react";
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

export function PaseoFrame({ worker, paseo, onDispatch }: PaseoFrameProps) {
  const [draft, setDraft] = useState("");
  const [sending, setSending] = useState(false);

  if (!worker) {
    return (
      <main className="stage stage-empty">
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
    paseo?.serverId && worker.paseoAgentId
      ? buildPaseoAgentUrl(paseo.url, paseo.serverId, worker.paseoAgentId)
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
        {iframeUrl ? (
          <iframe
            key={iframeUrl}
            src={iframeUrl}
            title={`Paseo Worker — ${worker.name}`}
            className="paseo-iframe"
          />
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
