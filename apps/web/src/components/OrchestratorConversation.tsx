import {
  useEffect,
  useRef,
  useState,
  type KeyboardEvent,
  type SyntheticEvent,
} from "react";
import {
  AlertCircle,
  ArrowDown,
  ArrowUp,
  AudioLines,
  Check,
  Loader2,
  Mic,
  PanelRightClose,
  Trash2,
  Wrench,
} from "lucide-react";
import type { OrchestratorMessage } from "@hypersession/shared";
import type { VoiceConnectionState, VoiceSpeakerState } from "../hooks/useVoiceSession.ts";
import { formatMessageTime } from "../lib/conversation.ts";

interface OrchestratorConversationProps {
  messages: OrchestratorMessage[];
  voiceStatus: VoiceConnectionState;
  speakingRole: VoiceSpeakerState;
  muted: boolean;
  pttActive: boolean;
  onSendText: (text: string) => boolean;
  onStartVoice: () => void;
  onClear: () => void;
  onClose: () => void;
}

const PIN_THRESHOLD_PX = 48;

export function OrchestratorConversation({
  messages,
  voiceStatus,
  speakingRole,
  muted,
  pttActive,
  onSendText,
  onStartVoice,
  onClear,
  onClose,
}: OrchestratorConversationProps) {
  const [draft, setDraft] = useState("");
  const [confirmClear, setConfirmClear] = useState(false);
  const [pinnedToBottom, setPinnedToBottom] = useState(true);
  const [unreadCount, setUnreadCount] = useState(0);

  const listRef = useRef<HTMLDivElement | null>(null);
  const prevCountRef = useRef(messages.length);
  const lastMsgTextRef = useRef(messages.at(-1)?.text ?? "");

  const scrollToBottom = (behavior: ScrollBehavior = "smooth") => {
    const el = listRef.current;
    if (!el) return;
    el.scrollTo({ top: el.scrollHeight, behavior });
    setPinnedToBottom(true);
    setUnreadCount(0);
  };

  useEffect(() => {
    const countDelta = messages.length - prevCountRef.current;
    const latestText = messages.at(-1)?.text ?? "";
    const textChanged = latestText !== lastMsgTextRef.current;

    prevCountRef.current = messages.length;
    lastMsgTextRef.current = latestText;

    if (messages.length === 0) {
      setConfirmClear(false);
      setUnreadCount(0);
      setPinnedToBottom(true);
      return;
    }

    if (pinnedToBottom) {
      const el = listRef.current;
      if (el) {
        el.scrollTop = el.scrollHeight;
      }
      setUnreadCount(0);
    } else if (countDelta > 0) {
      setUnreadCount((prev) => prev + countDelta);
    } else if (textChanged && unreadCount === 0) {
      setUnreadCount(1);
    }
  }, [messages, pinnedToBottom, unreadCount]);

  function handleScroll(): void {
    const el = listRef.current;
    if (!el) return;
    const distanceFromBottom = el.scrollHeight - el.scrollTop - el.clientHeight;
    const isNearBottom = distanceFromBottom <= PIN_THRESHOLD_PX;
    setPinnedToBottom(isNearBottom);
    if (isNearBottom) {
      setUnreadCount(0);
    }
  }

  function handleSubmit(e: SyntheticEvent<HTMLFormElement>): void {
    e.preventDefault();
    const text = draft.trim();
    if (!text) return;
    if (onSendText(text)) {
      setDraft("");
      setPinnedToBottom(true);
    }
  }

  function handleKeyDown(e: KeyboardEvent<HTMLTextAreaElement>): void {
    if (e.key === "Enter" && !e.shiftKey) {
      e.preventDefault();
      const text = draft.trim();
      if (!text) return;
      if (onSendText(text)) {
        setDraft("");
        setPinnedToBottom(true);
      }
    }
  }

  const statusLabel =
    voiceStatus === "connecting"
      ? "Connecting…"
      : voiceStatus === "sleeping"
        ? "Standby"
        : voiceStatus === "waking"
          ? "Waking…"
          : voiceStatus === "connected"
            ? speakingRole === "assistant"
              ? "Speaking"
              : speakingRole === "user"
                ? "Listening"
                : pttActive
                  ? "PTT active"
                  : muted
                    ? "Muted"
                    : "Listening"
            : null;

  const statusDotClass =
    voiceStatus === "connected"
      ? speakingRole === "assistant"
        ? "status-dot status-dot-running"
        : muted && !pttActive
          ? "status-dot status-dot-warning"
          : "status-dot status-dot-success"
      : voiceStatus === "sleeping"
        ? "status-dot status-dot-idle"
        : voiceStatus === "connecting" || voiceStatus === "waking"
          ? "status-dot status-dot-running"
          : voiceStatus === "error"
            ? "status-dot status-dot-danger"
            : null;

  return (
    <aside className="conversation-pane" aria-label="Orchestrator conversation">
      <div className="pane-header">
        <div className="pane-header-title">
          <AudioLines size={16} strokeWidth={1.5} className="icon-muted" aria-hidden="true" />
          <h2 className="pane-title">Orchestrator</h2>
          {messages.length > 0 && (
            <span className="count-muted" aria-label={`${messages.length} messages`}>
              {messages.length}
            </span>
          )}
          {statusLabel && statusDotClass && (
            <span className="voice-state-inline">
              <span className={statusDotClass} aria-hidden="true" />
              <span>{statusLabel}</span>
            </span>
          )}
        </div>

        <div className="pane-header-actions">
          {confirmClear ? (
            <div className="inline-confirm" role="group" aria-label="Confirm clear history">
              <button
                type="button"
                className="btn btn-sm btn-ghost"
                onClick={() => setConfirmClear(false)}
              >
                Cancel
              </button>
              <button
                type="button"
                className="btn btn-sm btn-destructive"
                onClick={() => {
                  onClear();
                  setConfirmClear(false);
                }}
              >
                Clear
              </button>
            </div>
          ) : (
            <button
              type="button"
              className="toolbar-icon-btn"
              disabled={messages.length === 0}
              onClick={() => setConfirmClear(true)}
              title="Clear conversation history"
              aria-label="Clear conversation history"
            >
              <Trash2 size={14} strokeWidth={1.5} aria-hidden="true" />
            </button>
          )}
          <button
            type="button"
            className="toolbar-icon-btn"
            onClick={onClose}
            title="Hide Orchestrator panel"
            aria-label="Hide Orchestrator panel"
          >
            <PanelRightClose size={14} strokeWidth={1.5} aria-hidden="true" />
          </button>
        </div>
      </div>

      <div className="conversation-body">
        <div
          ref={listRef}
          className="conversation-scroll"
          onScroll={handleScroll}
          role="log"
          aria-live="polite"
          aria-relevant="additions text"
        >
          {messages.length === 0 ? (
            <div className="conversation-empty">
              <AudioLines size={20} strokeWidth={1.5} className="icon-extra-muted" aria-hidden="true" />
              <p className="conversation-empty-title">No conversation yet</p>
              <p className="conversation-empty-hint">
                Start a voice session to speak with the Orchestrator. Spoken turns, transcripts, and
                dispatched tool calls stay here.
              </p>
            </div>
          ) : (
            <ol className="conversation-list">
              {messages.map((msg, idx) => {
                const prev = idx > 0 ? messages[idx - 1] : null;
                const time = formatMessageTime(msg.createdAt);

                if (msg.role === "system") {
                  return (
                    <li key={msg.id} className="conv-row conv-row-system">
                      <span className="conv-system-line" aria-hidden="true" />
                      <span className="conv-system-text">{msg.text}</span>
                      {time && <span className="conv-time">{time}</span>}
                      <span className="conv-system-line" aria-hidden="true" />
                    </li>
                  );
                }

                if (msg.role === "tool") {
                  return (
                    <li key={msg.id} className="conv-row conv-row-tool">
                      <span className="conv-tool-icon" aria-hidden="true">
                        {msg.streaming ? (
                          <Loader2 size={12} strokeWidth={1.5} className="icon-spin icon-muted" />
                        ) : msg.toolOk === false ? (
                          <AlertCircle size={12} strokeWidth={1.5} className="icon-danger" />
                        ) : msg.toolOk === true ? (
                          <Check size={12} strokeWidth={1.5} className="icon-success" />
                        ) : (
                          <Wrench size={12} strokeWidth={1.5} className="icon-muted" />
                        )}
                      </span>
                      <span className="conv-tool-name">{msg.toolName ?? "tool"}</span>
                      <span className="conv-tool-summary" title={msg.text}>
                        {msg.text}
                      </span>
                      {time && <span className="conv-time">{time}</span>}
                    </li>
                  );
                }

                if (msg.role === "user") {
                  return (
                    <li key={msg.id} className="conv-row conv-row-user">
                      <div className="conv-user-bubble">
                        {msg.text ? (
                          <p className="conv-text">{msg.text}</p>
                        ) : (
                          <p className="conv-text conv-transcribing">Transcribing…</p>
                        )}
                      </div>
                      {time && <span className="conv-time conv-time-user">{time}</span>}
                    </li>
                  );
                }

                const showAssistantHeader = !prev || prev.role !== "assistant";
                return (
                  <li key={msg.id} className="conv-row conv-row-assistant">
                    {showAssistantHeader && (
                      <div className="conv-assistant-meta">
                        <span className="conv-speaker">Orchestrator</span>
                        {time && <span className="conv-time">{time}</span>}
                      </div>
                    )}
                    <p className="conv-text conv-assistant-text">
                      {msg.text}
                      {msg.streaming && <span className="stream-caret" aria-hidden="true" />}
                    </p>
                  </li>
                );
              })}
            </ol>
          )}
        </div>

        {!pinnedToBottom && messages.length > 0 && (
          <button
            type="button"
            className="scroll-latest-pill"
            onClick={() => scrollToBottom("smooth")}
          >
            <ArrowDown size={14} strokeWidth={1.5} aria-hidden="true" />
            <span>{unreadCount > 0 ? `${unreadCount} new` : "Latest"}</span>
          </button>
        )}
      </div>

      <div className="conversation-footer">
        {voiceStatus === "connected" ||
        voiceStatus === "sleeping" ||
        voiceStatus === "waking" ? (
          <form className="conv-composer" onSubmit={handleSubmit}>
            <textarea
              rows={1}
              className="conv-composer-input"
              value={draft}
              onChange={(e) => setDraft(e.target.value)}
              onKeyDown={handleKeyDown}
              placeholder={
                voiceStatus === "sleeping"
                  ? "Message Orchestrator (auto-wakes)…"
                  : "Message Orchestrator…"
              }
              aria-label="Message Orchestrator"
            />
            <button
              type="submit"
              className="composer-send-disc"
              disabled={!draft.trim()}
              title="Send message to Orchestrator"
              aria-label="Send message to Orchestrator"
            >
              <ArrowUp size={14} strokeWidth={1.5} aria-hidden="true" />
            </button>
          </form>
        ) : (
          <div className="conv-disconnected-bar">
            <span className="conv-disconnected-hint">
              {voiceStatus === "connecting"
                ? "Connecting voice session…"
                : "Voice session inactive"}
            </span>
            <button
              type="button"
              className="btn btn-sm btn-secondary"
              disabled={voiceStatus === "connecting"}
              onClick={onStartVoice}
            >
              <Mic size={12} strokeWidth={1.5} aria-hidden="true" />
              <span>{voiceStatus === "connecting" ? "Connecting…" : "Start Voice"}</span>
            </button>
          </div>
        )}
      </div>
    </aside>
  );
}
