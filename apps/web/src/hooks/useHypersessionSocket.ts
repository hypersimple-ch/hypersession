import { useCallback, useEffect, useRef, useState } from "react";
import type {
  ClientMessage,
  HypersessionState,
  OrchestratorMessage,
  ServerMessage,
  TurnBoundaryDecision,
} from "@hypersession/shared";

interface PendingToolCall {
  resolve: (value: unknown) => void;
  reject: (err: Error) => void;
}

export interface SocketCallbacks {
  onSilentContextSync?: (payload: {
    workerId: string;
    workerName: string;
    text: string;
    source: "manual_chat" | "worker_update";
  }) => void;
  onTurnBoundaryDecision?: (payload: {
    decision: TurnBoundaryDecision;
    prompt: string;
  }) => void;
}

export interface HypersessionSocketHandle {
  state: HypersessionState | null;
  connected: boolean;
  setFocus: (workerId: string | null) => void;
  triggerTurnBoundary: () => void;
  acknowledgeAttention: (workerId: string) => void;
  upsertConversationMessage: (message: OrchestratorMessage) => void;
  clearConversation: () => void;
  executeToolCall: (name: string, argumentsJson: string) => Promise<unknown>;
}

function resolveWsUrl(): string {
  const protocol = window.location.protocol === "https:" ? "wss:" : "ws:";
  return `${protocol}//${window.location.host}/ws`;
}

export function useHypersessionSocket(
  callbacks: SocketCallbacks,
): HypersessionSocketHandle {
  const [state, setState] = useState<HypersessionState | null>(null);
  const [connected, setConnected] = useState(false);

  const wsRef = useRef<WebSocket | null>(null);
  const callbacksRef = useRef(callbacks);
  callbacksRef.current = callbacks;

  const pendingToolsRef = useRef(new Map<string, PendingToolCall>());

  const send = useCallback((message: ClientMessage) => {
    const ws = wsRef.current;
    if (ws && ws.readyState === WebSocket.OPEN) {
      ws.send(JSON.stringify(message));
    }
  }, []);

  useEffect(() => {
    let disposed = false;
    let reconnectTimer: number | null = null;
    let attempt = 0;

    function connect(): void {
      if (disposed) return;
      const ws = new WebSocket(resolveWsUrl());
      wsRef.current = ws;

      ws.onopen = () => {
        attempt = 0;
        setConnected(true);
      };

      ws.onmessage = (event) => {
        let msg: ServerMessage;
        try {
          msg = JSON.parse(String(event.data)) as ServerMessage;
        } catch {
          return;
        }

        switch (msg.type) {
          case "state":
            setState(msg.state);
            return;
          case "conversation_updated":
            setState((prev) => (prev ? { ...prev, conversation: msg.conversation } : prev));
            return;
          case "silent_context_sync":
            callbacksRef.current.onSilentContextSync?.({
              workerId: msg.workerId,
              workerName: msg.workerName,
              text: msg.text,
              source: msg.source,
            });
            return;
          case "turn_boundary_decision":
            callbacksRef.current.onTurnBoundaryDecision?.({
              decision: msg.decision,
              prompt: msg.prompt,
            });
            return;
          case "tool_result": {
            const pending = pendingToolsRef.current.get(msg.callId);
            if (!pending) return;
            pendingToolsRef.current.delete(msg.callId);
            if (msg.ok) {
              pending.resolve(msg.result);
            } else {
              pending.reject(new Error(msg.error ?? "Tool execution failed"));
            }
            return;
          }
          default:
            return;
        }
      };

      ws.onclose = () => {
        setConnected(false);
        wsRef.current = null;
        for (const [callId, pending] of pendingToolsRef.current.entries()) {
          pending.reject(new Error("WebSocket disconnected"));
          pendingToolsRef.current.delete(callId);
        }
        if (!disposed) {
          const delay = Math.min(1000 * 2 ** attempt, 8000);
          attempt += 1;
          reconnectTimer = window.setTimeout(connect, delay);
        }
      };
    }

    connect();

    return () => {
      disposed = true;
      if (reconnectTimer !== null) window.clearTimeout(reconnectTimer);
      wsRef.current?.close();
      wsRef.current = null;
    };
  }, []);

  const setFocus = useCallback(
    (workerId: string | null) => {
      send({ type: "set_focus", workerId });
    },
    [send],
  );

  const triggerTurnBoundary = useCallback(() => {
    send({ type: "turn_boundary" });
  }, [send]);

  const acknowledgeAttention = useCallback(
    (workerId: string) => {
      send({ type: "acknowledge_attention", workerId });
    },
    [send],
  );

  const upsertConversationMessage = useCallback(
    (message: OrchestratorMessage) => {
      const ws = wsRef.current;
      if (ws && ws.readyState === WebSocket.OPEN) {
        send({ type: "upsert_conversation_message", message });
        return;
      }
      void fetch("/api/conversation", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(message),
      }).catch(() => {});
    },
    [send],
  );

  const clearConversation = useCallback(() => {
    setState((prev) => (prev ? { ...prev, conversation: [] } : prev));
    const ws = wsRef.current;
    if (ws && ws.readyState === WebSocket.OPEN) {
      send({ type: "clear_conversation" });
      return;
    }
    void fetch("/api/conversation", { method: "DELETE" }).catch(() => {});
  }, [send]);

  const executeToolCall = useCallback(
    (name: string, argumentsJson: string): Promise<unknown> => {
      const ws = wsRef.current;
      if (!ws || ws.readyState !== WebSocket.OPEN) {
        return fetch("/api/tools/execute", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            name,
            arguments: argumentsJson ? JSON.parse(argumentsJson) : {},
          }),
        })
          .then((r) => r.json())
          .then((data: { ok?: boolean; result?: unknown; error?: string }) => {
            if (!data.ok) throw new Error(data.error ?? "Tool execution failed");
            return data.result;
          });
      }

      const callId = crypto.randomUUID();
      return new Promise((resolve, reject) => {
        pendingToolsRef.current.set(callId, { resolve, reject });
        send({ type: "tool_call", callId, name, argumentsJson });
      });
    },
    [send],
  );

  return {
    state,
    connected,
    setFocus,
    triggerTurnBoundary,
    acknowledgeAttention,
    upsertConversationMessage,
    clearConversation,
    executeToolCall,
  };
}
