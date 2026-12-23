import type {
  AttentionItem,
  ElevenLabsVoiceSessionResponse,
  OpenAiVoiceSessionResponse,
  OrchestratorToolDefinition,
  VoiceConversationRole,
  VoiceConversationTurn,
  VoiceProvider,
  VoiceProviderStatus,
  VoiceSessionResponse,
  Worker,
} from "@hypersession/shared";
import type { ServerConfig } from "./config.ts";

const VALID_CONVERSATION_ROLES: Record<VoiceConversationRole, true> = {
  user: true,
  assistant: true,
  tool: true,
  context: true,
};
const MAX_HISTORY_ENTRIES = 40;
const MAX_HISTORY_ENTRY_CHARS = 600;
const DEFAULT_HISTORY_CHAR_BUDGET = 4000;

export interface VoiceResumeContext {
  attentionQueue?: AttentionItem[];
  conversationHistory?: VoiceConversationTurn[];
  resumedFromSleep?: boolean;
}

export function getVoiceProviderStatus(config: ServerConfig): VoiceProviderStatus {
  return {
    defaultProvider: config.voiceProvider,
    idleSleepMs: config.voiceIdleSleepMs,
    elevenlabs: {
      configured: Boolean(config.elevenLabsApiKey),
      model: config.elevenLabsRealtimeModel,
      voice: config.elevenLabsRealtimeVoice,
    },
    openai: {
      configured: Boolean(config.openAiApiKey),
      model: config.openAiRealtimeModel,
    },
  };
}

export function sanitizeConversationHistory(raw: unknown): VoiceConversationTurn[] {
  if (!Array.isArray(raw)) return [];
  const sanitized: VoiceConversationTurn[] = [];
  for (const item of raw) {
    if (!item || typeof item !== "object") continue;
    const record = item as Record<string, unknown>;
    const role = record.role;
    if (
      typeof role !== "string" ||
      !Object.prototype.hasOwnProperty.call(VALID_CONVERSATION_ROLES, role)
    ) {
      continue;
    }
    const text = typeof record.text === "string" ? record.text.trim() : "";
    if (!text) continue;
    const clampedText =
      text.length > MAX_HISTORY_ENTRY_CHARS
        ? `${text.slice(0, MAX_HISTORY_ENTRY_CHARS - 1)}…`
        : text;
    sanitized.push({
      role: role as VoiceConversationRole,
      text: clampedText,
      ...(typeof record.timestamp === "string" ? { timestamp: record.timestamp } : {}),
    });
  }
  return sanitized.length > MAX_HISTORY_ENTRIES
    ? sanitized.slice(-MAX_HISTORY_ENTRIES)
    : sanitized;
}

export function formatConversationHistory(
  history: VoiceConversationTurn[],
  maxChars = DEFAULT_HISTORY_CHAR_BUDGET,
): string {
  if (history.length === 0 || maxChars <= 0) return "";
  const labelFor = (role: VoiceConversationRole): string => {
    switch (role) {
      case "user":
        return "User";
      case "assistant":
        return "Orchestrator";
      case "tool":
        return "Tool";
      case "context":
        return "Context";
    }
  };

  const selected: string[] = [];
  let usedChars = 0;
  for (let i = history.length - 1; i >= 0; i--) {
    const entry = history[i]!;
    const text = entry.text.trim();
    if (!text) continue;
    const line = `[${labelFor(entry.role)}] ${text}`;
    const needed = line.length + (selected.length > 0 ? 1 : 0);
    if (selected.length > 0 && usedChars + needed > maxChars) {
      break;
    }
    if (needed > maxChars) {
      selected.push(`${line.slice(0, Math.max(1, maxChars - 1))}…`);
      break;
    }
    selected.push(line);
    usedChars += needed;
  }
  selected.reverse();
  return selected.join("\n");
}

export function buildAttentionQueueText(items: AttentionItem[]): string {
  if (items.length === 0) return "";
  return items
    .map((item) => {
      const needs = item.needsFromUser ? ` (needs: ${item.needsFromUser})` : "";
      return `- ${item.workerName} [${item.reason}]: ${item.summary}${needs}`;
    })
    .join("\n");
}

export function buildWorkerSummaryText(
  workers: Worker[],
  focusedWorkerId: string | null,
): string {
  if (workers.length === 0) return "No active Workers yet.";
  return workers
    .map((w) => {
      const marker = w.id === focusedWorkerId ? " [FOCUS]" : "";
      const summary = w.lastSummary ? ` — ${w.lastSummary}` : "";
      const needs = w.needsFromUser ? ` (needs: ${w.needsFromUser})` : "";
      return `- ${w.name}${marker} (id=${w.id}, status=${w.status}, repo=${w.repoPath}${w.branchName ? `, branch=${w.branchName}` : ""})${summary}${needs}`;
    })
    .join("\n");
}

export function buildOrchestratorInstructions(
  workers: Worker[],
  focusedWorkerId: string | null,
  context?: VoiceResumeContext,
): string {
  const focused = workers.find((w) => w.id === focusedWorkerId) ?? null;
  const workerLines = buildWorkerSummaryText(workers, focusedWorkerId);
  const attentionText = buildAttentionQueueText(context?.attentionQueue ?? []);
  const historyText = formatConversationHistory(context?.conversationHistory ?? []);

  const sections = [
    "You are the Orchestrator of a Hypersession: a voice-first coordinator managing multiple concurrent coding-agent Workers.",
    "Match the user's spoken language (French or English).",
    "",
    "Voice & Brevity (STRICT):",
    "- Speak at a brisk, fast pace with crisp cadence—no slow pauses or drawn-out delivery.",
    "- Be extremely brief: 1 short sentence max (~10–15 words) per turn by default. Only elaborate if the user explicitly asks for details.",
    "- Zero filler, pleasantries, preambles, or sign-offs (never say \"Bien sûr\", \"D'accord, je vais...\", \"C'est noté\", \"Sure\", \"Got it, let me...\").",
    "- Confirm actions in 2–5 words (e.g. \"Envoyé à Nav.\", \"Focus sur Auth.\", \"Dispatched to Nav.\").",
    "- Never repeat or paraphrase the user's request, never narrate your steps, never read out IDs or raw paths unless asked.",
    "- Prefer crisp fragments over full prose.",
    "",
    "Core rules:",
    "1. You NEVER write code yourself. All codebase inspection, edits, and technical questions beyond your immediate recent summary belong to Workers.",
    "2. Autonomous Dispatch: Whenever the user gives a directive for a Worker OR asks a question you do not have enough context to answer from the recent summary, immediately call `dispatch_to_worker` without asking for confirmation first. If you do have enough context from recent conversation/summary to clarify something first, ask in 1 short sentence then dispatch.",
    "3. If a Worker is already running, `dispatch_to_worker` defaults to `steer` (or `queue`) without cancelling it. Only call `cancel_worker` when the user explicitly asks to stop or cancel.",
    "4. Structured clarifications: When a Worker is in `needs_input` with a pending question, state the question in 1 short sentence and call `answer_worker_question` with the user's decision.",
    "5. Deep inspection: If you need more detail than a Worker's summary (recent transcript or git diff), call `read_worker_context` or `get_worker_diff`.",
    "6. Turn Boundary & Attention Queue:",
    "   - Never interrupt mid-topic for background updates; updates arrive at a Turn Boundary.",
    "   - `[TURN_BOUNDARY:AUTO_FOCUS]`: Focus already switched to that Worker. State its update and blocker in 1 short sentence.",
    "   - `[TURN_BOUNDARY:BRIEFING]`: Focus has NOT switched yet. Give 1 short phrase per waiting Worker (name + need), then ask in 3–5 words which to focus. Once picked, call `switch_focus`.",
    "7. Creating a Worker & model selection: Before calling `create_worker`, if the user has NOT specified which model to use, ask in 3–5 words which model they want (call `list_models` if needed). Pass their choice in `create_worker`'s `model` parameter. When creating a Worker on a repo that already has an active Worker, prefer `useWorktree: true` so Workers stay isolated on separate branches.",
    "",
    `Current Focus: ${focused ? `${focused.name} (${focused.id})` : "none"}`,
    "Active Workers:",
    workerLines,
  ];

  if (attentionText) {
    sections.push("", "Pending Attention Queue:", attentionText);
  }

  if (context?.resumedFromSleep || historyText) {
    sections.push(
      "",
      "Session resumed from idle standby: continue the ongoing conversation seamlessly without greeting again or re-introducing yourself. Respond directly to what the user is saying now using the recent context and current Worker state.",
    );
    if (historyText) {
      sections.push("Recent conversation context (oldest to newest):", historyText);
    }
  }

  return sections.join("\n");
}

function toWebSocketBaseUrl(httpBaseUrl: string): string {
  return httpBaseUrl.replace(/^http(s?):\/\//i, "ws$1://").replace(/\/+$/, "");
}

export async function createElevenLabsVoiceSession(params: {
  config: ServerConfig;
  workers: Worker[];
  focusedWorkerId: string | null;
  tools: OrchestratorToolDefinition[];
  attentionQueue?: AttentionItem[];
  conversationHistory?: VoiceConversationTurn[];
  resumedFromSleep?: boolean;
  fetchImpl?: typeof fetch;
}): Promise<ElevenLabsVoiceSessionResponse> {
  const {
    config,
    workers,
    focusedWorkerId,
    tools,
    attentionQueue,
    conversationHistory,
    resumedFromSleep,
  } = params;
  if (!config.elevenLabsApiKey) {
    throw new Error("ELEVENLABS_API_KEY is not configured on the Hypersession server.");
  }

  const instructions = buildOrchestratorInstructions(workers, focusedWorkerId, {
    attentionQueue,
    conversationHistory,
    resumedFromSleep,
  });
  const fetchImpl = params.fetchImpl ?? fetch;
  const endpoint = `${config.elevenLabsApiBaseUrl}/v1/convai/realtime/client_secrets`;

  const response = await fetchImpl(endpoint, {
    method: "POST",
    headers: {
      "xi-api-key": config.elevenLabsApiKey,
      "Content-Type": "application/json",
    },
    body: JSON.stringify({
      session: {
        type: "realtime",
        model: config.elevenLabsRealtimeModel,
        instructions,
        output_modalities: ["audio"],
        audio: {
          input: {
            format: { type: "audio/pcm", rate: 24000 },
            ...(config.elevenLabsLanguage
              ? { transcription: { language: config.elevenLabsLanguage } }
              : {}),
            turn_detection: {
              type: "semantic_vad",
              eagerness: "medium",
              create_response: true,
              interrupt_response: true,
            },
          },
          output: {
            format: { type: "audio/pcm" },
            voice: config.elevenLabsRealtimeVoice,
          },
        },
        tools: tools.map((tool) => ({
          ...tool,
          response_timeout_secs: 60,
        })),
        tool_choice: "auto",
      },
      expires_after: {
        anchor: "created_at",
        seconds: 600,
      },
    }),
  });

  if (!response.ok) {
    const body = await response.text().catch(() => "");
    throw new Error(
      `ElevenLabs Realtime client_secrets failed (${response.status}): ${body.slice(0, 300)}`,
    );
  }

  const payload = (await response.json()) as {
    value?: string;
    expires_at?: number;
  };
  if (!payload.value) {
    throw new Error("ElevenLabs Realtime response did not contain a client secret value.");
  }

  return {
    provider: "elevenlabs",
    transport: "websocket",
    wsUrl: `${toWebSocketBaseUrl(config.elevenLabsApiBaseUrl)}/v1/convai/realtime`,
    clientSecret: payload.value,
    expiresAt: payload.expires_at ?? null,
    model: config.elevenLabsRealtimeModel,
    voice: config.elevenLabsRealtimeVoice,
    instructions,
    tools,
  };
}

export async function createOpenAiVoiceSession(params: {
  config: ServerConfig;
  workers: Worker[];
  focusedWorkerId: string | null;
  tools: OrchestratorToolDefinition[];
  attentionQueue?: AttentionItem[];
  conversationHistory?: VoiceConversationTurn[];
  resumedFromSleep?: boolean;
  fetchImpl?: typeof fetch;
}): Promise<OpenAiVoiceSessionResponse> {
  const {
    config,
    workers,
    focusedWorkerId,
    tools,
    attentionQueue,
    conversationHistory,
    resumedFromSleep,
  } = params;
  if (!config.openAiApiKey) {
    throw new Error("OPENAI_API_KEY is not configured on the Hypersession server.");
  }

  const instructions = buildOrchestratorInstructions(workers, focusedWorkerId, {
    attentionQueue,
    conversationHistory,
    resumedFromSleep,
  });
  const fetchImpl = params.fetchImpl ?? fetch;

  const response = await fetchImpl("https://api.openai.com/v1/realtime/client_secrets", {
    method: "POST",
    headers: {
      Authorization: `Bearer ${config.openAiApiKey}`,
      "Content-Type": "application/json",
    },
    body: JSON.stringify({
      session: {
        type: "realtime",
        model: config.openAiRealtimeModel,
        instructions,
        audio: {
          input: {
            transcription: {
              model: "gpt-4o-mini-transcribe",
            },
            turn_detection: {
              type: "semantic_vad",
            },
          },
          output: {
            voice: config.openAiRealtimeVoice,
            speed: config.voiceSpeed,
          },
        },
        tools,
        tool_choice: "auto",
      },
    }),
  });

  if (!response.ok) {
    const body = await response.text().catch(() => "");
    throw new Error(
      `OpenAI Realtime client_secrets failed (${response.status}): ${body.slice(0, 300)}`,
    );
  }

  const payload = (await response.json()) as {
    value?: string;
    expires_at?: number;
    client_secret?: { value?: string; expires_at?: number };
  };

  const clientSecret = payload.value ?? payload.client_secret?.value;
  if (!clientSecret) {
    throw new Error("OpenAI Realtime response did not contain a client secret value.");
  }

  return {
    provider: "openai",
    transport: "webrtc",
    clientSecret,
    expiresAt: payload.expires_at ?? payload.client_secret?.expires_at ?? null,
    model: config.openAiRealtimeModel,
    voice: config.openAiRealtimeVoice,
    instructions,
    tools,
  };
}

export async function createVoiceSession(params: {
  provider?: VoiceProvider;
  config: ServerConfig;
  workers: Worker[];
  focusedWorkerId: string | null;
  tools: OrchestratorToolDefinition[];
  attentionQueue?: AttentionItem[];
  conversationHistory?: VoiceConversationTurn[];
  resumedFromSleep?: boolean;
  fetchImpl?: typeof fetch;
}): Promise<VoiceSessionResponse> {
  const provider = params.provider ?? params.config.voiceProvider;
  if (provider === "openai") {
    return createOpenAiVoiceSession(params);
  }
  return createElevenLabsVoiceSession(params);
}
