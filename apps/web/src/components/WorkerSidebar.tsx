import type { AttentionItem, Worker } from "@hypersession/shared";

interface WorkerSidebarProps {
  workers: Worker[];
  attentionQueue: AttentionItem[];
  focusedWorkerId: string | null;
  onSelectFocus: (workerId: string) => void;
  onCancelWorker: (workerId: string) => void;
  onArchiveWorker: (workerId: string) => void;
}

export function WorkerSidebar({
  workers,
  attentionQueue,
  focusedWorkerId,
  onSelectFocus,
  onCancelWorker,
  onArchiveWorker,
}: WorkerSidebarProps) {
  return (
    <aside className="sidebar">
      {attentionQueue.length > 0 && (
        <section className="sidebar-section">
          <h2 className="section-title">Attention Queue ({attentionQueue.length})</h2>
          <ul className="queue-list">
            {attentionQueue.map((item) => (
              <li
                key={item.id}
                className={`queue-card queue-${item.reason}`}
                onClick={() => onSelectFocus(item.workerId)}
              >
                <div className="card-header">
                  <strong>{item.workerName}</strong>
                  <span className={`badge badge-${item.reason}`}>{item.reason}</span>
                </div>
                <p className="card-summary">{item.summary}</p>
                {item.needsFromUser && (
                  <p className="card-needs">Needs: {item.needsFromUser}</p>
                )}
              </li>
            ))}
          </ul>
        </section>
      )}

      <section className="sidebar-section">
        <h2 className="section-title">Workers ({workers.length})</h2>
        {workers.length === 0 ? (
          <p className="empty-hint">
            No active Workers. Click <strong>+ Worker</strong> or ask the Orchestrator by voice.
          </p>
        ) : (
          <ul className="worker-list">
            {workers.map((worker) => {
              const isFocused = worker.id === focusedWorkerId;
              return (
                <li
                  key={worker.id}
                  className={`worker-card ${isFocused ? "worker-focused" : ""}`}
                  onClick={() => onSelectFocus(worker.id)}
                >
                  <div className="card-header">
                    <span className="worker-name">{worker.name}</span>
                    <span className={`badge badge-${worker.status}`}>{worker.status}</span>
                  </div>
                  <div className="worker-meta">
                    <span>{worker.branchName ?? worker.repoPath.split("/").at(-1)}</span>
                  </div>
                  {worker.lastSummary && (
                    <p className="card-summary">{worker.lastSummary}</p>
                  )}
                  {worker.needsFromUser && (
                    <p className="card-needs">Needs: {worker.needsFromUser}</p>
                  )}
                  <div
                    className="worker-actions"
                    onClick={(e) => e.stopPropagation()}
                  >
                    {worker.status === "running" && (
                      <button
                        type="button"
                        className="btn-xs"
                        onClick={() => onCancelWorker(worker.id)}
                      >
                        Cancel
                      </button>
                    )}
                    <button
                      type="button"
                      className="btn-xs"
                      onClick={() => onArchiveWorker(worker.id)}
                    >
                      Archive
                    </button>
                  </div>
                </li>
              );
            })}
          </ul>
        )}
      </section>
    </aside>
  );
}
