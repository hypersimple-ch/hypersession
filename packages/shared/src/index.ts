export type WorkerStatus =
  | "idle"
  | "running"
  | "needs_input"
  | "completed"
  | "failed"
  | "archived";

export type AttentionReason = "completed" | "needs_input" | "failed";

export type VoiceProvider = "elevenlabs" | "openai";

export interface VoiceProviderStatus {
  defaultProvider: VoiceProvider;
  idleSleepMs: number;
  elevenlabs: {
    configured: boolean;
    model: string;
    voice: string;
  };
  openai: {
    configured: boolean;
    model: string;
  };
}

export type VoiceConversationRole = "user" | "assistant" | "tool" | "context";

export interface VoiceConversationTurn {
  role: VoiceConversationRole;
  text: string;
  timestamp?: string;
}

export interface VoiceSessionRequest {
  provider?: VoiceProvider;
  resumedFromSleep?: boolean;
  conversationHistory?: VoiceConversationTurn[];
}

export interface PendingQuestionOption {
  id: string;
  label: string;
  description?: string;
}

export interface PendingQuestionItem {
  header: string;
  question: string;
  options?: PendingQuestionOption[];
  multiSelect?: boolean;
}

export interface PendingQuestion {
  requestId: string;
  kind: "question" | "plan" | "mode" | "tool" | "other";
  title?: string;
  description?: string;
  questions?: PendingQuestionItem[];
  actions?: Array<{
    id: string;
    label: string;
    behavior: "allow" | "deny";
  }>;
  createdAt: string;
}

export interface WorkerSummary {
  status: AttentionReason;
  summary: string;
  needsFromUser: string | null;
  updatedAt: string;
}

export interface Worker {
  id: string;
  paseoAgentId: string;
  workspaceId: string | null;
  name: string;
  repoPath: string;
  worktreePath: string | null;
  branchName: string | null;
  provider: string;
  status: WorkerStatus;
  lastSummary: string | null;
  needsFromUser: string | null;
  pendingQuestion: PendingQuestion | null;
  lastCursor: string | null;
  createdAt: string;
  updatedAt: string;
}

export interface AttentionItem {
  id: string;
  workerId: string;
  workerName: string;
  reason: AttentionReason;
  summary: string;
  needsFromUser: string | null;
  createdAt: string;
  updatedAt: string;
}

export type TurnBoundaryDecision =
  | { kind: "none" }
  | { kind: "auto_focus"; item: AttentionItem }
  | { kind: "briefing"; items: AttentionItem[] };

export interface FocusState {
  workerId: string | null;
  updatedAt: string | null;
}

export interface ConfiguredProject {
  name: string;
  path: string;
  isGitRepo: boolean;
}

export interface AvailableModel {
  id: string;
  provider: string;
  fullId: string;
  label: string;
  isDefault?: boolean;
}

export interface PaseoConnectionStatus {
  connected: boolean;
  url: string;
  serverId: string | null;
  error: string | null;
}

export type OrchestratorMessageRole = "user" | "assistant" | "tool" | "system";

export interface OrchestratorMessage {
  id: string;
  role: OrchestratorMessageRole;
  text: string;
  streaming?: boolean;
  toolName?: string | null;
  toolOk?: boolean | null;
  provider?: VoiceProvider | null;
  createdAt: string;
  updatedAt: string;
}

export interface HypersessionState {
  hypersessionId: string;
  focus: FocusState;
  workers: Worker[];
  attentionQueue: AttentionItem[];
  conversation: OrchestratorMessage[];
  paseo: PaseoConnectionStatus;
  voice: VoiceProviderStatus;
  projects: ConfiguredProject[];
}

export interface OrchestratorToolDefinition {
  type: "function";
  name: string;
  description: string;
  parameters: {
    type: "object";
    properties: Record<string, unknown>;
    required?: string[];
  };
}

export interface ElevenLabsVoiceSessionResponse {
  provider: "elevenlabs";
  transport: "websocket";
  wsUrl: string;
  clientSecret: string;
  expiresAt: number | null;
  model: string;
  voice: string;
  instructions: string;
  tools: OrchestratorToolDefinition[];
}

export interface OpenAiVoiceSessionResponse {
  provider: "openai";
  transport: "webrtc";
  clientSecret: string;
  expiresAt: number | null;
  model: string;
  voice: string;
  instructions: string;
  tools: OrchestratorToolDefinition[];
}

export type VoiceSessionResponse =
  | ElevenLabsVoiceSessionResponse
  | OpenAiVoiceSessionResponse;

export type DispatchMode = "steer" | "queue" | "interrupt";

export type ClientMessage =
  | { type: "ping" }
  | { type: "set_focus"; workerId: string | null }
  | { type: "turn_boundary" }
  | { type: "acknowledge_attention"; workerId: string }
  | { type: "upsert_conversation_message"; message: OrchestratorMessage }
  | { type: "clear_conversation" }
  | {
      type: "tool_call";
      callId: string;
      name: string;
      argumentsJson: string;
    };

export type ServerMessage =
  | { type: "state"; state: HypersessionState }
  | { type: "focus_changed"; focus: FocusState }
  | { type: "attention_updated"; attentionQueue: AttentionItem[] }
  | { type: "conversation_updated"; conversation: OrchestratorMessage[] }
  | {
      type: "silent_context_sync";
      workerId: string;
      workerName: string;
      text: string;
      source: "manual_chat" | "worker_update";
    }
  | {
      type: "turn_boundary_decision";
      decision: TurnBoundaryDecision;
      prompt: string;
    }
  | {
      type: "tool_result";
      callId: string;
      ok: boolean;
      result: unknown;
      error?: string;
    }
  | { type: "pong" };

export function buildPaseoAgentUrl(
  baseUrl: string,
  serverId: string,
  paseoAgentId: string,
  workspaceId?: string | null,
): string {
  const normalizedBase = baseUrl.replace(/\/+$/, "");
  const trimmedWorkspaceId = workspaceId?.trim();
  if (trimmedWorkspaceId) {
    const openParam = encodeURIComponent(`agent:${paseoAgentId}`);
    return `${normalizedBase}/h/${encodeURIComponent(serverId)}/workspace/${encodeURIComponent(trimmedWorkspaceId)}?open=${openParam}`;
  }
  return `${normalizedBase}/h/${encodeURIComponent(serverId)}/agent/${encodeURIComponent(paseoAgentId)}`;
}

export function buildTurnBoundaryPrompt(decision: TurnBoundaryDecision): string | null {
  if (decision.kind === "none") return null;

  if (decision.kind === "auto_focus") {
    const { item } = decision;
    const needs = item.needsFromUser
      ? ` Besoin pour avancer : ${item.needsFromUser}`
      : "";
    return `[TURN_BOUNDARY:AUTO_FOCUS] Focus basculé sur "${item.workerName}" (${item.reason}). Résumé : ${item.summary}.${needs} Annonce-le en 1 phrase très courte (max 15 mots), sans préambule.`;
  }

  const lines = decision.items.map((item) => {
    const needs = item.needsFromUser ? ` — besoin : ${item.needsFromUser}` : "";
    return `- ${item.workerName} [${item.reason}]: ${item.summary}${needs}`;
  });
  return `[TURN_BOUNDARY:BRIEFING] Plusieurs Workers attendent (Focus inchangé). Briefing ultra-court : 1 bribe par Worker (nom + besoin), puis demande en 3-5 mots sur lequel passer :\n${lines.join("\n")}`;
}
