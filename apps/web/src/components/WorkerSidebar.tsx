import { Archive, GitBranch, Square } from "lucide-react";
import type { AttentionItem, Worker, WorkerStatus } from "@hypersession/shared";

interface WorkerSidebarProps {
  workers: Worker[];
  attentionQueue: AttentionItem[];
  focusedWorkerId: string | null;
  onSelectFocus: (workerId: string) => void;
  onCancelWorker: (workerId: string) => void;
  onArchiveWorker: (workerId: string) => void;
}

const DOT_BY_STATUS: Record<WorkerStatus, string> = {
  idle: "status-dot-idle",
  running: "status-dot-running",
  needs_input: "status-dot-warning",
  completed: "status-dot-success",
  failed: "status-dot-danger",
  archived: "status-dot-idle",
};

const LABEL_BY_STATUS: Record<WorkerStatus, string> = {
  idle: "Idle",
  running: "Running",
  needs_input: "Needs input",
  completed: "Done",
  failed: "Failed",
  archived: "Archived",
};

export function WorkerSidebar({
  workers,
  attentionQueue,
  focusedWorkerId,
  onSelectFocus,
  onCancelWorker,
  onArchiveWorker,
}: WorkerSidebarProps) {
  return (
    <aside className="sidebar" aria-label="Workers and attention queue">
      {attentionQueue.length > 0 && (
        <section className="sidebar-section">
          <div className="sidebar-section-header">
            <h2 className="section-title">Attention</h2>
            <span className="count-muted">{attentionQueue.length}</span>
          </div>
          <ul className="sidebar-list">
            {attentionQueue.map((item) => (
              <li key={item.id}>
                <button
                  type="button"
                  className="sidebar-row sidebar-row-queue"
                  onClick={() => onSelectFocus(item.workerId)}
                >
                  <div className="sidebar-row-head">
                    <span className="sidebar-row-title-wrap">
                      <span
                        className={`status-dot ${DOT_BY_STATUS[item.reason]}`}
                        aria-hidden="true"
                      />
                      <span className="sidebar-row-title">{item.workerName}</span>
                    </span>
                    <span className={`status-badge status-badge-${item.reason}`}>
                      {LABEL_BY_STATUS[item.reason]}
                    </span>
                  </div>
                  <p className="sidebar-row-summary">{item.summary}</p>
                  {item.needsFromUser && (
                    <p className="sidebar-row-needs">{item.needsFromUser}</p>
                  )}
                </button>
              </li>
            ))}
          </ul>
        </section>
      )}

      <section className="sidebar-section">
        <div className="sidebar-section-header">
          <h2 className="section-title">Workers</h2>
          <span className="count-muted">{workers.length}</span>
        </div>
        {workers.length === 0 ? (
          <p className="empty-hint">
            No active workers. Click <strong>Worker</strong> or ask the Orchestrator by voice.
          </p>
        ) : (
          <ul className="sidebar-list">
            {workers.map((worker) => {
              const isFocused = worker.id === focusedWorkerId;
              const repoLabel = worker.branchName ?? worker.repoPath.split("/").at(-1) ?? "";
              return (
                <li key={worker.id} className={`sidebar-worker-item ${isFocused ? "is-selected" : ""}`}>
                  <button
                    type="button"
                    className="sidebar-row"
                    onClick={() => onSelectFocus(worker.id)}
                  >
                    <div className="sidebar-row-head">
                      <span className="sidebar-row-title-wrap">
                        <span
                          className={`status-dot ${DOT_BY_STATUS[worker.status]}`}
                          aria-hidden="true"
                        />
                        <span className="sidebar-row-title">{worker.name}</span>
                      </span>
                      <span className={`status-badge status-badge-${worker.status}`}>
                        {LABEL_BY_STATUS[worker.status]}
                      </span>
                    </div>
                    {repoLabel && (
                      <div className="sidebar-row-meta">
                        <GitBranch size={12} strokeWidth={1.5} aria-hidden="true" />
                        <span className="truncate">{repoLabel}</span>
                      </div>
                    )}
                    {worker.lastSummary && (
                      <p className="sidebar-row-summary">{worker.lastSummary}</p>
                    )}
                    {worker.needsFromUser && (
                      <p className="sidebar-row-needs">{worker.needsFromUser}</p>
                    )}
                  </button>
                  <div className="sidebar-row-actions">
                    {worker.status === "running" && (
                      <button
                        type="button"
                        className="toolbar-icon-btn"
                        title={`Cancel ${worker.name}`}
                        aria-label={`Cancel ${worker.name}`}
                        onClick={() => onCancelWorker(worker.id)}
                      >
                        <Square size={12} strokeWidth={1.5} aria-hidden="true" />
                      </button>
                    )}
                    <button
                      type="button"
                      className="toolbar-icon-btn"
                      title={`Archive ${worker.name}`}
                      aria-label={`Archive ${worker.name}`}
                      onClick={() => onArchiveWorker(worker.id)}
                    >
                      <Archive size={12} strokeWidth={1.5} aria-hidden="true" />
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
