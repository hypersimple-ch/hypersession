import type {
  ElevenLabsVoiceSessionResponse,
  OpenAiVoiceSessionResponse,
  OrchestratorToolDefinition,
  VoiceProvider,
  VoiceProviderStatus,
  VoiceSessionResponse,
  Worker,
} from "@hypersession/shared";
import type { ServerConfig } from "./config.ts";

export function getVoiceProviderStatus(config: ServerConfig): VoiceProviderStatus {
  return {
    defaultProvider: config.voiceProvider,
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
): string {
  const focused = workers.find((w) => w.id === focusedWorkerId) ?? null;
  const workerLines = buildWorkerSummaryText(workers, focusedWorkerId);

  return [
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
  ].join("\n");
}

function toWebSocketBaseUrl(httpBaseUrl: string): string {
  return httpBaseUrl.replace(/^http(s?):\/\//i, "ws$1://").replace(/\/+$/, "");
}

export async function createElevenLabsVoiceSession(params: {
  config: ServerConfig;
  workers: Worker[];
  focusedWorkerId: string | null;
  tools: OrchestratorToolDefinition[];
  fetchImpl?: typeof fetch;
}): Promise<ElevenLabsVoiceSessionResponse> {
  const { config, workers, focusedWorkerId, tools } = params;
  if (!config.elevenLabsApiKey) {
    throw new Error("ELEVENLABS_API_KEY is not configured on the Hypersession server.");
  }

  const instructions = buildOrchestratorInstructions(workers, focusedWorkerId);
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
  fetchImpl?: typeof fetch;
}): Promise<OpenAiVoiceSessionResponse> {
  const { config, workers, focusedWorkerId, tools } = params;
  if (!config.openAiApiKey) {
    throw new Error("OPENAI_API_KEY is not configured on the Hypersession server.");
  }

  const instructions = buildOrchestratorInstructions(workers, focusedWorkerId);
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
  fetchImpl?: typeof fetch;
}): Promise<VoiceSessionResponse> {
  const provider = params.provider ?? params.config.voiceProvider;
  if (provider === "openai") {
    return createOpenAiVoiceSession(params);
  }
  return createElevenLabsVoiceSession(params);
}
