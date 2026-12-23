import { useCallback, useEffect, useMemo, useRef, useState, type SyntheticEvent } from "react";
import type { AvailableModel } from "@hypersession/shared";
import { X } from "lucide-react";
import { OrchestratorConversation } from "./components/OrchestratorConversation.tsx";
import { PaseoFrame } from "./components/PaseoFrame.tsx";
import { VoiceHud } from "./components/VoiceHud.tsx";
import { WorkerSidebar } from "./components/WorkerSidebar.tsx";
import { useHypersessionSocket } from "./hooks/useHypersessionSocket.ts";
import { useVoiceSession } from "./hooks/useVoiceSession.ts";
import { formatTurnBoundaryLabel, mergeConversationMessages } from "./lib/conversation.ts";

const CONVERSATION_OPEN_KEY = "hypersession:orchestrator-panel-open";

function readInitialConversationOpen(): boolean {
  if (typeof window === "undefined") return true;
  try {
    const saved = window.localStorage.getItem(CONVERSATION_OPEN_KEY);
    if (saved === "0") return false;
    if (saved === "1") return true;
  } catch {
    // Ignore storage errors.
  }
  return true;
}

export function App() {
  const [newWorkerOpen, setNewWorkerOpen] = useState(false);
  const [conversationOpen, setConversationOpen] = useState(readInitialConversationOpen);
  const [workerName, setWorkerName] = useState("");
  const [projectQuery, setProjectQuery] = useState("");
  const [modelQuery, setModelQuery] = useState("");
  const [availableModels, setAvailableModels] = useState<AvailableModel[]>([]);
  const [initialPrompt, setInitialPrompt] = useState("");
  const [createError, setCreateError] = useState<string | null>(null);
  const [creating, setCreating] = useState(false);

  useEffect(() => {
    try {
      window.localStorage.setItem(CONVERSATION_OPEN_KEY, conversationOpen ? "1" : "0");
    } catch {
      // Ignore storage errors.
    }
  }, [conversationOpen]);

  const voiceRef = useRef({
    injectSilentContext: (_text: string) => {},
    injectTurnBoundaryPrompt: (_prompt: string, _systemLabel?: string | null) => {},
  });

  const socket = useHypersessionSocket({
    onSilentContextSync: (payload) => {
      voiceRef.current.injectSilentContext(
        `[SILENT_SYNC] L'utilisateur a tapé manuellement dans le chat de "${payload.workerName}": ${payload.text}`,
      );
    },
    onTurnBoundaryDecision: (payload) => {
      voiceRef.current.injectTurnBoundaryPrompt(
        payload.prompt,
        formatTurnBoundaryLabel(payload.decision),
      );
    },
  });

  const voice = useVoiceSession({
    defaultProvider: socket.state?.voice.defaultProvider,
    idleSleepMs: socket.state?.voice.idleSleepMs,
    executeToolCall: socket.executeToolCall,
    onTurnBoundary: socket.triggerTurnBoundary,
    onCommitMessage: socket.upsertConversationMessage,
  });

  voiceRef.current.injectSilentContext = voice.injectSilentContext;
  voiceRef.current.injectTurnBoundaryPrompt = voice.injectTurnBoundaryPrompt;

  const conversationMessages = useMemo(
    () => mergeConversationMessages(socket.state?.conversation ?? [], voice.liveMessages),
    [socket.state?.conversation, voice.liveMessages],
  );

  const focusedWorker = useMemo(() => {
    const id = socket.state?.focus.workerId;
    if (!id) return null;
    return socket.state?.workers.find((w) => w.id === id) ?? null;
  }, [socket.state]);

  useEffect(() => {
    if (!newWorkerOpen || !socket.state?.paseo.connected) return;
    let cancelled = false;
    fetch("/api/models?limit=200")
      .then((r) => (r.ok ? r.json() : Promise.reject(new Error("Failed to load models"))))
      .then((data: { models?: AvailableModel[] }) => {
        if (!cancelled && Array.isArray(data.models)) {
          setAvailableModels(data.models);
        }
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [newWorkerOpen, socket.state?.paseo.connected]);

  const handleDispatch = useCallback(async (workerId: string, message: string) => {
    await fetch(`/api/workers/${encodeURIComponent(workerId)}/dispatch`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ message, mode: "steer" }),
    });
  }, []);

  const handleCancel = useCallback(async (workerId: string) => {
    await fetch(`/api/workers/${encodeURIComponent(workerId)}/cancel`, { method: "POST" });
  }, []);

  const handleArchive = useCallback(async (workerId: string) => {
    await fetch(`/api/workers/${encodeURIComponent(workerId)}/archive`, { method: "POST" });
  }, []);

  const handleClearConversation = useCallback(() => {
    voice.clearLiveMessages();
    socket.clearConversation();
  }, [socket, voice]);

  async function handleCreateWorker(e: SyntheticEvent<HTMLFormElement>): Promise<void> {
    e.preventDefault();
    setCreating(true);
    setCreateError(null);
    try {
      const resp = await fetch("/api/workers", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          ...(workerName.trim() ? { name: workerName.trim() } : {}),
          project: projectQuery.trim(),
          model: modelQuery.trim() || undefined,
          prompt: initialPrompt.trim() || undefined,
          focus: true,
        }),
      });
      if (!resp.ok) {
        const body = (await resp.json().catch(() => ({}))) as { error?: string };
        throw new Error(body.error ?? `Failed to create Worker (${resp.status})`);
      }
      setWorkerName("");
      setInitialPrompt("");
      setNewWorkerOpen(false);
    } catch (err) {
      setCreateError(err instanceof Error ? err.message : String(err));
    } finally {
      setCreating(false);
    }
  }

  return (
    <div className="shell">
      <VoiceHud
        state={socket.state}
        wsConnected={socket.connected}
        voice={voice}
        focusedWorker={focusedWorker}
        conversationOpen={conversationOpen}
        conversationCount={conversationMessages.length}
        onToggleConversation={() => setConversationOpen((prev) => !prev)}
        onOpenNewWorker={() => setNewWorkerOpen(true)}
        onTriggerTurnBoundary={socket.triggerTurnBoundary}
      />

      <div className={`workspace ${conversationOpen ? "has-conversation" : ""}`}>
        <WorkerSidebar
          workers={socket.state?.workers ?? []}
          attentionQueue={socket.state?.attentionQueue ?? []}
          focusedWorkerId={socket.state?.focus.workerId ?? null}
          onSelectFocus={socket.setFocus}
          onCancelWorker={(id) => void handleCancel(id)}
          onArchiveWorker={(id) => void handleArchive(id)}
        />

        <PaseoFrame
          worker={focusedWorker}
          paseo={socket.state?.paseo ?? null}
          onDispatch={handleDispatch}
        />

        {conversationOpen && (
          <OrchestratorConversation
            messages={conversationMessages}
            voiceStatus={voice.status}
            speakingRole={voice.speakingRole}
            muted={voice.muted}
            pttActive={voice.pttActive}
            onSendText={voice.sendTextMessage}
            onStartVoice={() => void voice.connect()}
            onClear={handleClearConversation}
            onClose={() => setConversationOpen(false)}
          />
        )}
      </div>

      {newWorkerOpen && (
        <div className="modal-backdrop" onClick={() => setNewWorkerOpen(false)}>
          <form
            className="modal"
            onClick={(e) => e.stopPropagation()}
            onSubmit={(e) => void handleCreateWorker(e)}
          >
            <div className="modal-header">
              <h3>New worker</h3>
              <button
                type="button"
                className="toolbar-icon-btn"
                onClick={() => setNewWorkerOpen(false)}
                aria-label="Close dialog"
              >
                <X size={16} strokeWidth={1.5} aria-hidden="true" />
              </button>
            </div>
            <label className="field-label">
              <span>Task name (optional)</span>
              <input
                className="field-input"
                value={workerName}
                onChange={(e) => setWorkerName(e.target.value)}
                placeholder="Auto-named by omp/Paseo if left blank"
              />
            </label>
            <label className="field-label">
              <span>Project (name or path)</span>
              <input
                className="field-input"
                required
                list="configured-projects"
                value={projectQuery}
                onChange={(e) => setProjectQuery(e.target.value)}
                placeholder="e.g. hypersession"
              />
              <datalist id="configured-projects">
                {(socket.state?.projects ?? []).map((p) => (
                  <option key={p.path} value={p.name}>
                    {p.path}
                  </option>
                ))}
              </datalist>
            </label>
            <label className="field-label">
              <span>Model (optional)</span>
              <input
                className="field-input"
                list="available-models"
                value={modelQuery}
                onChange={(e) => setModelQuery(e.target.value)}
                placeholder="Default model (or search e.g. Claude Sonnet 5.6)"
              />
              <datalist id="available-models">
                {availableModels.map((m) => (
                  <option key={m.fullId} value={m.id}>
                    {m.label}
                  </option>
                ))}
              </datalist>
            </label>
            <label className="field-label">
              <span>Initial prompt (optional)</span>
              <textarea
                className="field-input field-textarea"
                rows={3}
                value={initialPrompt}
                onChange={(e) => setInitialPrompt(e.target.value)}
                placeholder="What should this worker start on?"
              />
            </label>
            {createError && <p className="hud-error">{createError}</p>}
            <div className="modal-actions">
              <button
                type="button"
                className="btn btn-secondary"
                onClick={() => setNewWorkerOpen(false)}
              >
                Cancel
              </button>
              <button type="submit" className="btn btn-default" disabled={creating}>
                {creating ? "Creating…" : "Create worker"}
              </button>
            </div>
          </form>
        </div>
      )}
    </div>
  );
}
