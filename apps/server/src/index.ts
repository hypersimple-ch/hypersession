import fs from "node:fs";
import path from "node:path";
import type { Server, ServerWebSocket } from "bun";
import {
  buildTurnBoundaryPrompt,
  type ClientMessage,
  type ConfiguredProject,
  type HypersessionState,
  type OrchestratorMessage,
  type OrchestratorMessageRole,
  type ServerMessage,
  type VoiceProvider,
} from "@hypersession/shared";
import { AttentionQueueService } from "./attention-queue.ts";
import { loadConfig, loadWorkspaceEnv, type ServerConfig } from "./config.ts";
import { HypersessionDb } from "./db.ts";
import { ORCHESTRATOR_TOOLS, OrchestratorToolExecutor } from "./orchestrator-tools.ts";
import { PaseoSidecar, type WorkerBackend } from "./paseo-sidecar.ts";
import { discoverProjects } from "./projects.ts";
import { TurnSummarizer } from "./summarizer.ts";
import {
  createVoiceSession,
  getVoiceProviderStatus,
  sanitizeConversationHistory,
} from "./voice.ts";

export interface HypersessionApp {
  config: ServerConfig;
  db: HypersessionDb;
  attentionQueue: AttentionQueueService;
  backend: WorkerBackend;
  toolExecutor: OrchestratorToolExecutor;
  getState: () => HypersessionState;
  start: () => Promise<Server<undefined>>;
  stop: () => Promise<void>;
}

export interface CreateAppOptions {
  config?: ServerConfig;
  backendFactory?: (deps: {
    config: ServerConfig;
    db: HypersessionDb;
    attentionQueue: AttentionQueueService;
    summarizer: TurnSummarizer;
    onStateChanged: () => void;
    onManualUserMessage: (worker: { id: string; name: string }, text: string) => void;
  }) => WorkerBackend;
  projectsOverride?: ConfiguredProject[];
  voiceFetchImpl?: typeof fetch;
}

function corsHeaders(): Record<string, string> {
  return {
    "Access-Control-Allow-Origin": "*",
    "Access-Control-Allow-Methods": "GET, POST, DELETE, OPTIONS",
    "Access-Control-Allow-Headers": "Content-Type, Authorization",
  };
}

const VALID_CONVERSATION_ROLES: Record<OrchestratorMessageRole, true> = {
  user: true,
  assistant: true,
  tool: true,
  system: true,
};

function normalizeIncomingConversationMessage(
  raw: Partial<OrchestratorMessage> | undefined,
): Omit<OrchestratorMessage, "streaming"> | null {
  if (!raw || typeof raw !== "object") return null;
  const id = typeof raw.id === "string" ? raw.id.trim() : "";
  const text = typeof raw.text === "string" ? raw.text.trim() : "";
  const role = raw.role;
  if (!id || !text || !role || !VALID_CONVERSATION_ROLES[role]) return null;
  const now = new Date().toISOString();
  return {
    id,
    role,
    text,
    toolName: typeof raw.toolName === "string" ? raw.toolName : null,
    toolOk: typeof raw.toolOk === "boolean" ? raw.toolOk : null,
    provider: raw.provider === "elevenlabs" || raw.provider === "openai" ? raw.provider : null,
    createdAt: typeof raw.createdAt === "string" && raw.createdAt ? raw.createdAt : now,
    updatedAt: typeof raw.updatedAt === "string" && raw.updatedAt ? raw.updatedAt : now,
  };
}

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: {
      "Content-Type": "application/json",
      ...corsHeaders(),
    },
  });
}

export function createHypersessionApp(options: CreateAppOptions = {}): HypersessionApp {
  const config = options.config ?? loadConfig();
  const db = new HypersessionDb(config.dbPath);
  const attentionQueue = new AttentionQueueService(db);
  const summarizer = new TurnSummarizer({
    apiUrl: config.summarizerApiUrl,
    apiKey: config.summarizerApiKey,
    model: config.summarizerModel,
  });

  const sockets = new Set<ServerWebSocket<unknown>>();
  let cachedProjects: ConfiguredProject[] =
    options.projectsOverride ?? discoverProjects(config.projectRoots);

  const broadcast = (message: ServerMessage): void => {
    const encoded = JSON.stringify(message);
    for (const ws of sockets) {
      try {
        ws.send(encoded);
      } catch {
        sockets.delete(ws);
      }
    }
  };

  let backend: WorkerBackend;

  const getState = (): HypersessionState => ({
    hypersessionId: db.getHypersessionId(),
    focus: db.getFocus(),
    workers: db.listWorkers(false),
    attentionQueue: attentionQueue.list(),
    conversation: db.listConversationMessages(),
    paseo: backend.getConnectionStatus(),
    voice: getVoiceProviderStatus(config),
    projects: cachedProjects,
  });

  const broadcastState = (): void => {
    broadcast({ type: "state", state: getState() });
  };

  const broadcastConversation = (): void => {
    broadcast({
      type: "conversation_updated",
      conversation: db.listConversationMessages(),
    });
  };

  const onManualUserMessage = (worker: { id: string; name: string }, text: string): void => {
    broadcast({
      type: "silent_context_sync",
      workerId: worker.id,
      workerName: worker.name,
      text,
      source: "manual_chat",
    });
  };

  backend = options.backendFactory
    ? options.backendFactory({
        config,
        db,
        attentionQueue,
        summarizer,
        onStateChanged: broadcastState,
        onManualUserMessage,
      })
    : new PaseoSidecar(config, db, attentionQueue, summarizer, {
        onStateChanged: broadcastState,
        onManualUserMessage,
      });

  const toolExecutor = new OrchestratorToolExecutor({
    db,
    attentionQueue,
    backend,
    getProjects: () => {
      if (!options.projectsOverride) {
        cachedProjects = discoverProjects(config.projectRoots);
      }
      return cachedProjects;
    },
    onStateChanged: broadcastState,
  });

  let server: Server<undefined> | null = null;
  const webDistDir = path.resolve(import.meta.dir, "../../web/dist");

  async function handleClientMessage(
    ws: ServerWebSocket<unknown>,
    raw: string | Buffer,
  ): Promise<void> {
    let msg: ClientMessage;
    try {
      msg = JSON.parse(typeof raw === "string" ? raw : raw.toString("utf8")) as ClientMessage;
    } catch {
      return;
    }

    switch (msg.type) {
      case "ping": {
        ws.send(JSON.stringify({ type: "pong" } satisfies ServerMessage));
        return;
      }

      case "set_focus": {
        if (msg.workerId) {
          const worker = db.getWorker(msg.workerId);
          if (!worker) return;
          db.setFocus(worker.id);
          attentionQueue.acknowledge(worker.id);
        } else {
          db.setFocus(null);
        }
        broadcastState();
        return;
      }

      case "acknowledge_attention": {
        attentionQueue.acknowledge(msg.workerId);
        broadcastState();
        return;
      }

      case "upsert_conversation_message": {
        const normalized = normalizeIncomingConversationMessage(msg.message);
        if (!normalized) return;
        db.upsertConversationMessage(normalized);
        broadcastConversation();
        return;
      }

      case "clear_conversation": {
        db.clearConversationMessages();
        broadcastConversation();
        return;
      }

      case "turn_boundary": {
        const decision = attentionQueue.evaluateTurnBoundary();
        const prompt = buildTurnBoundaryPrompt(decision);
        broadcastState();
        if (prompt) {
          ws.send(
            JSON.stringify({
              type: "turn_boundary_decision",
              decision,
              prompt,
            } satisfies ServerMessage),
          );
        }
        return;
      }

      case "tool_call": {
        try {
          const parsedArgs = msg.argumentsJson
            ? (JSON.parse(msg.argumentsJson) as Record<string, unknown>)
            : {};
          const result = await toolExecutor.execute(msg.name, parsedArgs);
          ws.send(
            JSON.stringify({
              type: "tool_result",
              callId: msg.callId,
              ok: true,
              result,
            } satisfies ServerMessage),
          );
        } catch (err) {
          const message = err instanceof Error ? err.message : String(err);
          console.error(`[hypersession] tool_call "${msg.name}" failed:`, message);
          ws.send(
            JSON.stringify({
              type: "tool_result",
              callId: msg.callId,
              ok: false,
              result: null,
              error: message,
            } satisfies ServerMessage),
          );
        }
      }
    }
  }

  return {
    config,
    db,
    attentionQueue,
    backend,
    toolExecutor,
    getState,
    async start() {
      server = Bun.serve<undefined>({
        hostname: config.host,
        port: config.port,
        async fetch(req, srv) {
          const url = new URL(req.url);

          if (req.method === "OPTIONS") {
            return new Response(null, { status: 204, headers: corsHeaders() });
          }

          if (url.pathname === "/ws") {
            if (srv.upgrade(req, { data: undefined })) {
              return undefined;
            }
            return new Response("WebSocket upgrade failed", { status: 400 });
          }

          if (url.pathname === "/api/health" && req.method === "GET") {
            return jsonResponse({
              ok: true,
              paseo: backend.getConnectionStatus(),
              voice: getVoiceProviderStatus(config),
            });
          }

          if (url.pathname === "/api/state" && req.method === "GET") {
            return jsonResponse(getState());
          }

          if (url.pathname === "/api/models" && req.method === "GET") {
            try {
              const provider = url.searchParams.get("provider") ?? undefined;
              const query = url.searchParams.get("q") ?? undefined;
              const rawLimit = Number(url.searchParams.get("limit") ?? "100");
              const limit =
                Number.isFinite(rawLimit) && rawLimit > 0 ? Math.min(rawLimit, 500) : 100;
              const models = await backend.listModels({ provider, query, limit });
              return jsonResponse({ models });
            } catch (err) {
              return jsonResponse(
                { error: err instanceof Error ? err.message : String(err) },
                500,
              );
            }
          }

          if (url.pathname === "/api/conversation" && req.method === "GET") {
            return jsonResponse({ conversation: db.listConversationMessages() });
          }

          if (url.pathname === "/api/conversation" && req.method === "POST") {
            const body = (await req.json().catch(() => null)) as
              | Partial<OrchestratorMessage>
              | null;
            const normalized = normalizeIncomingConversationMessage(body ?? undefined);
            if (!normalized) {
              return jsonResponse(
                { error: "Valid id, role, and non-empty text are required" },
                400,
              );
            }
            const saved = db.upsertConversationMessage(normalized);
            broadcastConversation();
            return jsonResponse({ message: saved }, 201);
          }

          if (url.pathname === "/api/conversation" && req.method === "DELETE") {
            db.clearConversationMessages();
            broadcastConversation();
            return jsonResponse({ ok: true, conversation: [] });
          }

          if (url.pathname === "/api/voice/session" && req.method === "POST") {
            try {
              const body = (await req.json().catch(() => ({}))) as {
                provider?: string;
                resumedFromSleep?: unknown;
                conversationHistory?: unknown;
              };
              const requestedProvider: VoiceProvider | undefined =
                body.provider === "elevenlabs" || body.provider === "openai"
                  ? body.provider
                  : undefined;
              const session = await createVoiceSession({
                provider: requestedProvider,
                config,
                workers: db.listWorkers(false),
                focusedWorkerId: db.getFocus().workerId,
                tools: ORCHESTRATOR_TOOLS,
                attentionQueue: attentionQueue.list(),
                resumedFromSleep: body.resumedFromSleep === true,
                conversationHistory: sanitizeConversationHistory(body.conversationHistory),
                fetchImpl: options.voiceFetchImpl,
              });
              return jsonResponse(session);
            } catch (err) {
              return jsonResponse(
                { error: err instanceof Error ? err.message : String(err) },
                500,
              );
            }
          }

          if (url.pathname === "/api/tools/execute" && req.method === "POST") {
            try {
              const body = (await req.json()) as {
                name?: string;
                arguments?: Record<string, unknown>;
              };
              if (!body.name) {
                return jsonResponse({ error: "Tool name is required" }, 400);
              }
              const result = await toolExecutor.execute(body.name, body.arguments ?? {});
              return jsonResponse({ ok: true, result });
            } catch (err) {
              return jsonResponse(
                { ok: false, error: err instanceof Error ? err.message : String(err) },
                400,
              );
            }
          }

          if (url.pathname === "/api/focus" && req.method === "POST") {
            const body = (await req.json()) as { workerId?: string | null };
            const focus = db.setFocus(body.workerId ?? null);
            if (body.workerId) attentionQueue.acknowledge(body.workerId);
            broadcastState();
            return jsonResponse({ focus });
          }

          if (url.pathname === "/api/turn-boundary" && req.method === "POST") {
            const decision = attentionQueue.evaluateTurnBoundary();
            broadcastState();
            return jsonResponse({
              decision,
              prompt: buildTurnBoundaryPrompt(decision),
            });
          }

          if (url.pathname === "/api/workers" && req.method === "POST") {
            try {
              const body = (await req.json()) as Record<string, unknown>;
              const result = await toolExecutor.execute("create_worker", body);
              return jsonResponse(result, 201);
            } catch (err) {
              const message = err instanceof Error ? err.message : String(err);
              console.error("[hypersession] POST /api/workers failed:", message);
              return jsonResponse({ error: message }, 400);
            }
          }

          const workerActionMatch = url.pathname.match(
            /^\/api\/workers\/([^/]+)\/(dispatch|cancel|archive)$/,
          );
          if (workerActionMatch && req.method === "POST") {
            const workerId = decodeURIComponent(workerActionMatch[1]!);
            const action = workerActionMatch[2]!;
            const body = (await req.json().catch(() => ({}))) as Record<string, unknown>;
            try {
              const toolName =
                action === "dispatch"
                  ? "dispatch_to_worker"
                  : action === "cancel"
                    ? "cancel_worker"
                    : "archive_worker";
              const result = await toolExecutor.execute(toolName, {
                ...body,
                worker: workerId,
              });
              return jsonResponse(result);
            } catch (err) {
              return jsonResponse(
                { error: err instanceof Error ? err.message : String(err) },
                400,
              );
            }
          }

          // Production static web shell serving when apps/web/dist exists
          if (
            (req.method === "GET" || req.method === "HEAD") &&
            !url.pathname.startsWith("/api/") &&
            url.pathname !== "/ws" &&
            fs.existsSync(webDistDir)
          ) {
            let decodedPath: string;
            try {
              decodedPath = decodeURIComponent(url.pathname);
            } catch {
              return jsonResponse({ error: "Bad request" }, 400);
            }
            const safeRel = decodedPath === "/" ? "index.html" : decodedPath.replace(/^\/+/, "");
            const candidate = path.resolve(webDistDir, safeRel);
            if (
              candidate.startsWith(webDistDir + path.sep) &&
              fs.existsSync(candidate) &&
              fs.statSync(candidate).isFile()
            ) {
              return new Response(Bun.file(candidate));
            }
            const indexPath = path.join(webDistDir, "index.html");
            if (fs.existsSync(indexPath)) {
              return new Response(Bun.file(indexPath));
            }
          }

          return jsonResponse({ error: "Not found" }, 404);
        },
        websocket: {
          open(ws) {
            sockets.add(ws);
            ws.send(JSON.stringify({ type: "state", state: getState() } satisfies ServerMessage));
          },
          message(ws, message) {
            void handleClientMessage(ws, message);
          },
          close(ws) {
            sockets.delete(ws);
          },
        },
      });

      try {
        await backend.start();
      } catch (err) {
        server.stop(true);
        server = null;
        throw err;
      }

      return server;
    },
    async stop() {
      server?.stop(true);
      server = null;
      await backend.stop();
      db.close();
    },
  };
}

if (import.meta.main) {
  loadWorkspaceEnv();
  const app = createHypersessionApp();
  const srv = await app.start();
  console.log(
    `[hypersession] listening on http://${srv.hostname}:${srv.port} (paseo=${app.config.paseoUrl})`,
  );

  let stopping = false;
  const shutdown = async (): Promise<void> => {
    if (stopping) return;
    stopping = true;
    await app.stop();
    process.exit(0);
  };
  process.on("SIGINT", () => void shutdown());
  process.on("SIGTERM", () => void shutdown());
}
