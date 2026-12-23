import { describe, expect, test } from "bun:test";
import { buildPaseoAgentUrl } from "@hypersession/shared";
import type {
  AvailableModel,
  DispatchMode,
  PaseoConnectionStatus,
  Worker,
} from "@hypersession/shared";
import { AttentionQueueService } from "../src/attention-queue.ts";
import { loadConfig, type ServerConfig } from "../src/config.ts";
import { HypersessionDb } from "../src/db.ts";
import { createHypersessionApp } from "../src/index.ts";
import { OrchestratorToolExecutor } from "../src/orchestrator-tools.ts";
import {
  filterAvailableModels,
  resolveModelFromList,
  type AnswerQuestionRequest,
  type ArchiveWorkerResult,
  type CreateWorkerRequest,
  type ListModelsOptions,
  type WorkerBackend,
} from "../src/paseo-sidecar.ts";
import { TurnSummarizer } from "../src/summarizer.ts";
import {
  buildOrchestratorInstructions,
  createVoiceSession,
  formatConversationHistory,
  sanitizeConversationHistory,
} from "../src/voice.ts";

const STUB_MODELS: AvailableModel[] = [
  {
    id: "codingpass-openai/claude-sonnet-5-6",
    provider: "omp",
    fullId: "omp/codingpass-openai/claude-sonnet-5-6",
    label: "Claude Sonnet 5.6",
  },
  {
    id: "openrouter/anthropic/claude-sonnet-5.6:batch",
    provider: "omp",
    fullId: "omp/openrouter/anthropic/claude-sonnet-5.6:batch",
    label: "Claude Sonnet 5.6 (batch)",
  },
  {
    id: "codingpass-openai/gemini-4-neon",
    provider: "omp",
    fullId: "omp/codingpass-openai/gemini-4-neon",
    label: "Gemini 4 Neon",
  },
];

class StubWorkerBackend implements WorkerBackend {
  dispatches: Array<{ workerId: string; message: string; mode: DispatchMode }> = [];
  answers: AnswerQuestionRequest[] = [];
  cancelled: string[] = [];
  archived: Array<{ workerId: string; force: boolean }> = [];

  constructor(
    private readonly db: HypersessionDb,
    private readonly attentionQueue: AttentionQueueService,
    private readonly onStateChanged: () => void,
  ) {}

  async start(): Promise<void> {}
  async stop(): Promise<void> {}

  getConnectionStatus(): PaseoConnectionStatus {
    return {
      connected: true,
      url: "http://127.0.0.1:6767",
      serverId: "srv-local",
      error: null,
    };
  }

  async listModels(options: ListModelsOptions = {}): Promise<AvailableModel[]> {
    return filterAvailableModels(STUB_MODELS, options.query, options.limit);
  }

  async createWorker(input: CreateWorkerRequest): Promise<Worker> {
    const existingOnRepo = this.db
      .listWorkers(false)
      .some((w) => w.repoPath === input.repoPath);
    const useWorktree = input.useWorktree ?? existingOnRepo;
    const baseProvider = input.provider ?? "omp";
    const resolvedProvider = resolveModelFromList(baseProvider, STUB_MODELS, input.model);
    const resolvedName = input.name?.trim() || input.repoPath.split("/").pop() || "worker";
    const worker = this.db.upsertWorker({
      paseoAgentId: `paseo-${crypto.randomUUID().slice(0, 8)}`,
      workspaceId: `ws-${crypto.randomUUID().slice(0, 6)}`,
      name: resolvedName,
      repoPath: input.repoPath,
      worktreePath: useWorktree ? `/tmp/wt/${resolvedName}` : null,
      branchName: useWorktree ? input.branchName ?? `hs/${resolvedName}` : null,
      provider: resolvedProvider,
      status: input.prompt ? "running" : "idle",
    });
    this.onStateChanged();
    return worker;
  }

  async dispatchToWorker(
    worker: Worker,
    message: string,
    mode: DispatchMode = "steer",
  ): Promise<void> {
    this.dispatches.push({ workerId: worker.id, message, mode });
    this.db.updateWorkerPatch(worker.id, { status: "running", needsFromUser: null });
    this.attentionQueue.acknowledge(worker.id);
    this.onStateChanged();
  }

  async answerWorkerQuestion(input: AnswerQuestionRequest): Promise<void> {
    this.answers.push(input);
    this.db.updateWorkerPatch(input.worker.id, {
      status: "running",
      pendingQuestion: null,
      needsFromUser: null,
    });
    this.attentionQueue.acknowledge(input.worker.id);
    this.onStateChanged();
  }

  async cancelWorker(worker: Worker): Promise<void> {
    this.cancelled.push(worker.id);
    this.db.updateWorkerPatch(worker.id, { status: "idle" });
    this.onStateChanged();
  }

  async archiveWorker(worker: Worker, force = false): Promise<ArchiveWorkerResult> {
    this.archived.push({ workerId: worker.id, force });
    this.db.updateWorkerPatch(worker.id, { status: "archived" });
    this.attentionQueue.acknowledge(worker.id);
    if (this.db.getFocus().workerId === worker.id) {
      this.db.setFocus(null);
    }
    this.onStateChanged();
    return { archived: true };
  }

  async readWorkerContext(worker: Worker): Promise<string> {
    return `[assistant] Context for ${worker.name}`;
  }

  async getWorkerDiff(worker: Worker): Promise<string> {
    return `diff --git a/${worker.name}.ts b/${worker.name}.ts`;
  }
}

describe("AttentionQueueService Turn Boundary", () => {
  test("auto-focuses and dequeues when exactly one Worker is waiting", () => {
    const db = new HypersessionDb(":memory:");
    const queue = new AttentionQueueService(db);

    const wA = db.upsertWorker({
      paseoAgentId: "agent-a",
      name: "Agent A",
      repoPath: "/repo/app",
      provider: "omp",
      status: "completed",
    });
    const wB = db.upsertWorker({
      paseoAgentId: "agent-b",
      name: "Agent B",
      repoPath: "/repo/app",
      provider: "omp",
      status: "idle",
    });
    db.setFocus(wB.id);

    queue.enqueue({
      workerId: wA.id,
      workerName: wA.name,
      reason: "completed",
      summary: "Button implemented and tested.",
      needsFromUser: "Review button styling.",
    });

    const decision = queue.evaluateTurnBoundary();
    expect(decision.kind).toBe("auto_focus");
    if (decision.kind === "auto_focus") {
      expect(decision.item.workerId).toBe(wA.id);
    }
    expect(db.getFocus().workerId).toBe(wA.id);
    expect(queue.list()).toHaveLength(0);
    db.close();
  });

  test("delivers a Briefing without changing Focus when multiple Workers wait, prioritizing needs_input", () => {
    const db = new HypersessionDb(":memory:");
    const queue = new AttentionQueueService(db);

    const wA = db.upsertWorker({
      paseoAgentId: "agent-a",
      name: "Agent A",
      repoPath: "/repo/app",
      provider: "omp",
      status: "completed",
    });
    const wB = db.upsertWorker({
      paseoAgentId: "agent-b",
      name: "Agent B",
      repoPath: "/repo/app",
      provider: "omp",
      status: "idle",
    });
    const wC = db.upsertWorker({
      paseoAgentId: "agent-c",
      name: "Agent C",
      repoPath: "/repo/app",
      provider: "omp",
      status: "needs_input",
    });
    db.setFocus(wB.id);

    queue.enqueue({
      workerId: wA.id,
      workerName: wA.name,
      reason: "completed",
      summary: "Button done.",
      needsFromUser: "Review PR diff.",
    });
    queue.enqueue({
      workerId: wC.id,
      workerName: wC.name,
      reason: "needs_input",
      summary: "Clarify OAuth callback path.",
      needsFromUser: "Pick /auth/callback vs /oauth/callback.",
    });

    const decision = queue.evaluateTurnBoundary();
    expect(decision.kind).toBe("briefing");
    if (decision.kind === "briefing") {
      expect(decision.items.map((i) => i.workerName)).toEqual(["Agent C", "Agent A"]);
    }
    // Focus stays on B until user chooses.
    expect(db.getFocus().workerId).toBe(wB.id);
    expect(queue.list()).toHaveLength(2);
    db.close();
  });
});

describe("OrchestratorToolExecutor", () => {
  test("creates isolated worktrees on same repo, dispatches autonomously, and switches Focus", async () => {
    const db = new HypersessionDb(":memory:");
    const queue = new AttentionQueueService(db);
    const backend = new StubWorkerBackend(db, queue, () => {});
    const executor = new OrchestratorToolExecutor({
      db,
      attentionQueue: queue,
      backend,
      getProjects: () => [{ name: "hypersession", path: "/repo/hypersession", isGitRepo: true }],
      onStateChanged: () => {},
    });

    const listed = (await executor.execute("list_models", { query: "gemini" })) as {
      models: AvailableModel[];
    };
    expect(listed.models).toHaveLength(1);
    expect(listed.models[0]!.id).toBe("codingpass-openai/gemini-4-neon");

    const createdA = (await executor.execute("create_worker", {
      name: "Button",
      project: "hypersession",
      model: "Gemini 4 Neon",
      prompt: "Build primary button",
    })) as { worker: Worker };
    expect(createdA.worker.worktreePath).toBeNull();
    expect(createdA.worker.provider).toBe("omp/codingpass-openai/gemini-4-neon");
    expect(db.getFocus().workerId).toBe(createdA.worker.id);

    const createdB = (await executor.execute("create_worker", {
      name: "Auth",
      project: "hypersession",
      prompt: "Add OAuth",
    })) as { worker: Worker };
    // Second worker on same repo auto-gets a worktree.
    expect(createdB.worker.worktreePath).not.toBeNull();
    expect(db.getFocus().workerId).toBe(createdB.worker.id);

    // Dispatch with omitted worker targets focused Worker (Auth) using steer.
    await executor.execute("dispatch_to_worker", { message: "Use PKCE flow" });
    expect(backend.dispatches).toEqual([
      { workerId: createdB.worker.id, message: "Use PKCE flow", mode: "steer" },
    ]);

    // Switch Focus back to Button acknowledges any queued update.
    queue.enqueue({
      workerId: createdA.worker.id,
      workerName: createdA.worker.name,
      reason: "completed",
      summary: "Button done",
      needsFromUser: "Check padding",
    });
    await executor.execute("switch_focus", { worker: "Button" });
    expect(db.getFocus().workerId).toBe(createdA.worker.id);
    expect(queue.list()).toHaveLength(0);

    db.close();
  });

  test("resolves provider/model preferring non-openrouter non-batch models and errors on unknown model", () => {
    expect(resolveModelFromList("omp", STUB_MODELS)).toBe(
      "omp/codingpass-openai/claude-sonnet-5-6",
    );
    expect(resolveModelFromList("omp", STUB_MODELS, "claude sonnet 5.6")).toBe(
      "omp/codingpass-openai/claude-sonnet-5-6",
    );
    expect(
      resolveModelFromList("omp", STUB_MODELS, "omp/codingpass-openai/gemini-4-neon"),
    ).toBe("omp/codingpass-openai/gemini-4-neon");
    expect(() => resolveModelFromList("omp", STUB_MODELS, "nonexistent-model-xyz")).toThrow(
      /No model matching/,
    );
  });
});

describe("TurnSummarizer", () => {
  test("uses structured JSON output when API responds and falls back deterministically without key", async () => {
    const offline = new TurnSummarizer({ apiKey: null, model: "gpt-4.1-mini" });
    const fallback = await offline.summarize({
      workerName: "Button",
      reason: "needs_input",
      recentMessages: [],
      pendingQuestionText: "Should the button be blue or green?",
    });
    expect(fallback.status).toBe("needs_input");
    expect(fallback.needsFromUser).toContain("blue or green");

    const online = new TurnSummarizer({
      apiKey: "test-key",
      model: "gpt-4.1-mini",
      fetchImpl: (async () =>
        new Response(
          JSON.stringify({
            choices: [
              {
                message: {
                  content: JSON.stringify({
                    status: "completed",
                    summary: "Updated button hover state and added tests.",
                    needs_from_user: "Inspect the visual hover transition.",
                  }),
                },
              },
            ],
          }),
          { status: 200, headers: { "Content-Type": "application/json" } },
        )) as unknown as typeof fetch,
    });
    const structured = await online.summarize({
      workerName: "Button",
      reason: "completed",
      recentMessages: [{ role: "assistant", text: "Done updating hover state." }],
    });
    expect(structured.summary).toBe("Updated button hover state and added tests.");
    expect(structured.needsFromUser).toBe("Inspect the visual hover transition.");
  });
});

describe("Voice session providers (ElevenLabs + OpenAI)", () => {
  const baseConfig: ServerConfig = {
    port: 0,
    host: "127.0.0.1",
    dbPath: ":memory:",
    voiceProvider: "elevenlabs",
    voiceSpeed: 1.15,
    voiceIdleSleepMs: 30000,
    elevenLabsApiKey: "xi-test-key",
    elevenLabsRealtimeModel: "eleven_realtime_v1_max",
    elevenLabsRealtimeVoice: "brian",
    elevenLabsLanguage: "fr",
    elevenLabsApiBaseUrl: "https://api.elevenlabs.io",
    openAiApiKey: "oa-test-key",
    openAiRealtimeModel: "gpt-realtime",
    openAiRealtimeVoice: "marin",
    summarizerApiUrl: "https://api.openai.com/v1/chat/completions",
    summarizerApiKey: null,
    summarizerModel: "gpt-4.1-mini",
    paseoUrl: "http://127.0.0.1:6767",
    paseoPassword: null,
    paseoDefaultProvider: "omp",
    projectRoots: [],
    autoApproveTools: true,
  };

  test("mints ElevenLabs Realtime ephemeral client secret with tools and WebSocket URL", async () => {
    let seenUrl = "";
    let seenHeader = "";
    let seenBody: Record<string, unknown> = {};
    const session = await createVoiceSession({
      provider: "elevenlabs",
      config: baseConfig,
      workers: [],
      focusedWorkerId: null,
      tools: [],
      fetchImpl: (async (url: string | URL | Request, init?: RequestInit) => {
        seenUrl = String(url);
        seenHeader = String((init?.headers as Record<string, string>)?.["xi-api-key"] ?? "");
        seenBody = JSON.parse(String(init?.body ?? "{}")) as Record<string, unknown>;
        return new Response(
          JSON.stringify({ value: "el_ek_test", expires_at: 9999 }),
          { status: 200, headers: { "Content-Type": "application/json" } },
        );
      }) as unknown as typeof fetch,
    });

    expect(seenUrl).toBe("https://api.elevenlabs.io/v1/convai/realtime/client_secrets");
    expect(seenHeader).toBe("xi-test-key");
    expect((seenBody.session as { model?: string })?.model).toBe("eleven_realtime_v1_max");
    expect(session.provider).toBe("elevenlabs");
    if (session.provider === "elevenlabs") {
      expect(session.transport).toBe("websocket");
      expect(session.wsUrl).toBe("wss://api.elevenlabs.io/v1/convai/realtime");
      expect(session.clientSecret).toBe("el_ek_test");
    }
  });

  test("mints OpenAI Realtime ephemeral client secret with speed and input audio transcription enabled", async () => {
    interface OpenAiSessionRequestBody {
      session?: {
        audio?: {
          input?: { transcription?: { model?: string } };
          output?: { speed?: number };
        };
      };
    }
    let seenBody: OpenAiSessionRequestBody = {};
    const session = await createVoiceSession({
      provider: "openai",
      config: baseConfig,
      workers: [],
      focusedWorkerId: null,
      tools: [],
      fetchImpl: (async (_url: string | URL | Request, init?: RequestInit) => {
        seenBody = JSON.parse(String(init?.body ?? "{}")) as OpenAiSessionRequestBody;
        return new Response(JSON.stringify({ value: "ek_test_secret", expires_at: 9999 }), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }) as unknown as typeof fetch,
    });

    expect(seenBody).toMatchObject({
      session: {
        audio: {
          output: {
            speed: 1.15,
          },
        },
      },
    });
    expect(session.provider).toBe("openai");
    if (session.provider === "openai") {
      expect(session.clientSecret).toBe("ek_test_secret");
    }
    expect(seenBody.session?.audio?.input?.transcription?.model).toBe("gpt-4o-mini-transcribe");
  });

  test("restores conversation history and attention queue into instructions when resuming from sleep", () => {
    const instructions = buildOrchestratorInstructions([], null, {
      resumedFromSleep: true,
      attentionQueue: [
        {
          id: "att-1",
          workerId: "w-1",
          workerName: "Auth",
          reason: "needs_input",
          summary: "Waiting on OAuth redirect URI.",
          needsFromUser: "Confirm callback URL",
          createdAt: "2026-12-23T10:00:00.000Z",
          updatedAt: "2026-12-23T10:00:00.000Z",
        },
      ],
      conversationHistory: [
        { role: "user", text: "Lance les tests sur Auth" },
        { role: "tool", text: 'dispatch_to_worker({"worker":"Auth"}) => {"ok":true}' },
        { role: "assistant", text: "C'est parti, Auth lance les tests." },
      ],
    });

    expect(instructions).toContain("Pending Attention Queue:");
    expect(instructions).toContain("Auth [needs_input]");
    expect(instructions).toContain("Session resumed from idle standby");
    expect(instructions).toContain("[User] Lance les tests sur Auth");
    expect(instructions).toContain("[Orchestrator] C'est parti, Auth lance les tests.");
  });

  test("sanitizes and bounds conversation history keeping the most recent turns", () => {
    const sanitized = sanitizeConversationHistory([
      { role: "user", text: "  first  " },
      { role: "invalid", text: "should drop" },
      { role: "assistant", text: "   " },
      { role: "assistant", text: "second" },
    ]);
    expect(sanitized).toHaveLength(2);
    expect(sanitized[0]?.text).toBe("first");
    expect(sanitized[1]?.text).toBe("second");

    const formatted = formatConversationHistory(
      [
        { role: "user", text: "very old turn that should be dropped" },
        { role: "assistant", text: "recent reply" },
      ],
      30,
    );
    expect(formatted).toBe("[Orchestrator] recent reply");
  });

  test("parses VOICE_IDLE_SLEEP_MS with default, custom, and disabled (0) values", () => {
    expect(loadConfig({}).voiceIdleSleepMs).toBe(30000);
    expect(loadConfig({ VOICE_IDLE_SLEEP_MS: "45000" }).voiceIdleSleepMs).toBe(45000);
    expect(loadConfig({ VOICE_IDLE_SLEEP_MS: "0" }).voiceIdleSleepMs).toBe(0);
    expect(loadConfig({ VOICE_IDLE_SLEEP_MS: "-10" }).voiceIdleSleepMs).toBe(30000);
  });
});

describe("Hypersession HTTP + WS Server", () => {
  test("serves state, executes tool calls, and restores context on /api/voice/session resume", async () => {
    let lastVoiceBody: Record<string, unknown> = {};
    const testConfig: ServerConfig = {
      port: 0,
      host: "127.0.0.1",
      dbPath: ":memory:",
      voiceProvider: "elevenlabs",
      voiceSpeed: 1.15,
      voiceIdleSleepMs: 25000,
      elevenLabsApiKey: "xi-demo",
      elevenLabsRealtimeModel: "eleven_realtime_v1_max",
      elevenLabsRealtimeVoice: "brian",
      elevenLabsLanguage: "fr",
      elevenLabsApiBaseUrl: "https://api.elevenlabs.io",
      openAiApiKey: null,
      openAiRealtimeModel: "gpt-realtime",
      openAiRealtimeVoice: "marin",
      summarizerApiUrl: "https://api.openai.com/v1/chat/completions",
      summarizerApiKey: null,
      summarizerModel: "gpt-4.1-mini",
      paseoUrl: "http://127.0.0.1:6767",
      paseoPassword: null,
      paseoDefaultProvider: "omp",
      projectRoots: [],
      autoApproveTools: true,
    };

    const app = createHypersessionApp({
      config: testConfig,
      projectsOverride: [{ name: "demo", path: "/repo/demo", isGitRepo: true }],
      backendFactory: ({ db, attentionQueue, onStateChanged }) =>
        new StubWorkerBackend(db, attentionQueue, onStateChanged),
      voiceFetchImpl: (async (_url: string | URL | Request, init?: RequestInit) => {
        lastVoiceBody = JSON.parse(String(init?.body ?? "{}")) as Record<string, unknown>;
        return new Response(
          JSON.stringify({ value: "el_ek_resumed", expires_at: 9999 }),
          { status: 200, headers: { "Content-Type": "application/json" } },
        );
      }) as unknown as typeof fetch,
    });

    const srv = await app.start();
    try {
      const base = `http://${srv.hostname}:${srv.port}`;
      const health = await fetch(`${base}/api/health`).then((r) => r.json());
      expect(health).toMatchObject({
        ok: true,
        voice: {
          defaultProvider: "elevenlabs",
          idleSleepMs: 25000,
          elevenlabs: { configured: true, model: "eleven_realtime_v1_max", voice: "brian" },
          openai: { configured: false },
        },
      });

      const modelsResp = (await fetch(`${base}/api/models?q=claude`).then((r) => r.json())) as {
        models: AvailableModel[];
      };
      expect(modelsResp.models[0]?.id).toBe("codingpass-openai/claude-sonnet-5-6");

      const created = await fetch(`${base}/api/workers`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          project: "demo",
          model: "Claude Sonnet 5.6",
          prompt: "Fix nav",
        }),
      });
      expect(created.status).toBe(201);
      const createdJson = (await created.json()) as { worker: Worker };
      expect(createdJson.worker.name).toBe("demo");
      expect(createdJson.worker.provider).toBe("omp/codingpass-openai/claude-sonnet-5-6");

      const state = (await fetch(`${base}/api/state`).then((r) => r.json())) as {
        workers: Worker[];
        focus: { workerId: string | null };
        conversation: Array<{ id: string; role: string; text: string }>;
      };
      expect(state.workers).toHaveLength(1);
      expect(state.focus.workerId).toBe(state.workers[0]!.id);
      expect(state.conversation).toEqual([]);

      // Persist user + assistant + tool turns and verify chronological order and upsert preservation
      const postUser = await fetch(`${base}/api/conversation`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          id: "item-1",
          role: "user",
          text: "Lance un worker sur demo",
          createdAt: "2026-12-24T10:00:00.000Z",
          updatedAt: "2026-12-24T10:00:00.000Z",
        }),
      });
      expect(postUser.status).toBe(201);

      const postAssistant = await fetch(`${base}/api/conversation`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          id: "item-2",
          role: "assistant",
          text: "Je lance le worker Nav sur demo.",
          createdAt: "2026-12-24T10:00:02.000Z",
          updatedAt: "2026-12-24T10:00:02.000Z",
        }),
      });
      expect(postAssistant.status).toBe(201);

      // Update existing message should preserve original createdAt
      await fetch(`${base}/api/conversation`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          id: "item-1",
          role: "user",
          text: "Lance un worker sur demo s'il te plaît",
          createdAt: "2026-12-24T10:00:05.000Z",
          updatedAt: "2026-12-24T10:00:05.000Z",
        }),
      });

      const convResp = (await fetch(`${base}/api/conversation`).then((r) => r.json())) as {
        conversation: Array<{ id: string; role: string; text: string; createdAt: string }>;
      };
      expect(convResp.conversation.map((m) => m.id)).toEqual(["item-1", "item-2"]);
      expect(convResp.conversation[0]!.text).toBe("Lance un worker sur demo s'il te plaît");
      expect(convResp.conversation[0]!.createdAt).toBe("2026-12-24T10:00:00.000Z");

      const cleared = await fetch(`${base}/api/conversation`, { method: "DELETE" });
      expect(cleared.status).toBe(200);
      const afterClear = (await fetch(`${base}/api/conversation`).then((r) => r.json())) as {
        conversation: unknown[];
      };
      expect(afterClear.conversation).toEqual([]);

      const resumedResp = await fetch(`${base}/api/voice/session`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          provider: "elevenlabs",
          resumedFromSleep: true,
          conversationHistory: [
            { role: "user", text: "Où en est Nav ?" },
            { role: "assistant", text: "Nav travaille sur le fix." },
          ],
        }),
      });
      expect(resumedResp.status).toBe(200);
      const resumedSession = (await resumedResp.json()) as {
        clientSecret: string;
        instructions: string;
      };
      expect(resumedSession.clientSecret).toBe("el_ek_resumed");
      expect(resumedSession.instructions).toContain("Session resumed from idle standby");
      expect(resumedSession.instructions).toContain("[User] Où en est Nav ?");
      expect(resumedSession.instructions).toContain("demo");
      expect((lastVoiceBody.session as { instructions?: string })?.instructions).toContain(
        "[Orchestrator] Nav travaille sur le fix.",
      );
    } finally {
      await app.stop();
    }
  });

  test("buildPaseoAgentUrl prefers direct workspace+agent route when workspaceId is present", () => {
    expect(
      buildPaseoAgentUrl("http://127.0.0.1:6767/", "srv_1", "agent-42", "wks_99"),
    ).toBe("http://127.0.0.1:6767/h/srv_1/workspace/wks_99?open=agent%3Aagent-42");

    expect(buildPaseoAgentUrl("http://127.0.0.1:6767", "srv_1", "agent-42", null)).toBe(
      "http://127.0.0.1:6767/h/srv_1/agent/agent-42",
    );
  });
});
