import path from "node:path";
import {
  createPaseoApi,
  type PaseoAgentHandle,
  type PaseoAgentTimelineEvent,
  type PaseoApi,
} from "@getpaseo/client";
import { DaemonClient } from "@getpaseo/client/internal/daemon-client";
import type {
  AvailableModel,
  DispatchMode,
  PaseoConnectionStatus,
  PendingQuestion,
  PendingQuestionItem,
  Worker,
  WorkerStatus,
} from "@hypersession/shared";
import type { AttentionQueueService } from "./attention-queue.ts";
import type { ServerConfig } from "./config.ts";
import type { HypersessionDb } from "./db.ts";
import type { TurnSummarizer } from "./summarizer.ts";

export interface CreateWorkerRequest {
  name?: string;
  repoPath: string;
  prompt?: string;
  provider?: string;
  model?: string;
  useWorktree?: boolean;
  branchName?: string;
}

export interface ListModelsOptions {
  provider?: string;
  query?: string;
  limit?: number;
}

export interface AnswerQuestionRequest {
  worker: Worker;
  answerText: string;
  approve?: boolean;
  selectedActionId?: string;
  answersByHeader?: Record<string, string>;
}

export interface ArchiveWorkerResult {
  archived: boolean;
  warnings?: string[];
}

export interface WorkerBackendCallbacks {
  onStateChanged: () => void;
  onManualUserMessage: (worker: Worker, text: string) => void;
}

export interface WorkerBackend {
  start(): Promise<void>;
  stop(): Promise<void>;
  getConnectionStatus(): PaseoConnectionStatus;
  listModels(options?: ListModelsOptions): Promise<AvailableModel[]>;
  createWorker(input: CreateWorkerRequest): Promise<Worker>;
  dispatchToWorker(worker: Worker, message: string, mode?: DispatchMode): Promise<void>;
  answerWorkerQuestion(input: AnswerQuestionRequest): Promise<void>;
  cancelWorker(worker: Worker): Promise<void>;
  archiveWorker(worker: Worker, force?: boolean): Promise<ArchiveWorkerResult>;
  readWorkerContext(worker: Worker, limit?: number): Promise<string>;
  getWorkerDiff(worker: Worker): Promise<string>;
}

function toPaseoWsUrl(httpUrl: string): string {
  const url = new URL(httpUrl);
  url.protocol = url.protocol === "https:" ? "wss:" : "ws:";
  if (!url.pathname.endsWith("/ws")) {
    url.pathname = `${url.pathname.replace(/\/+$/, "")}/ws`;
  }
  return url.toString();
}

function mapPaseoStatus(status: string | null | undefined): WorkerStatus {
  switch (status) {
    case "running":
    case "starting":
      return "running";
    case "error":
    case "failed":
      return "failed";
    case "archived":
      return "archived";
    default:
      return "idle";
  }
}

function slugifyBranch(name: string): string {
  const slug = name
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "")
    .slice(0, 40);
  return `hs/${slug || "worker"}-${Date.now().toString(36).slice(-4)}`;
}

function modelPriorityScore(model: AvailableModel): number {
  let score = 0;
  if (model.isDefault) score -= 100;
  if (model.id.includes(":batch") || model.id.includes(":tee")) score += 50;
  if (model.id.startsWith("openrouter/")) score += 20;
  return score;
}

function normalizeModelQuery(text: string): string[] {
  return text
    .toLowerCase()
    .split(/[^a-z0-9]+/)
    .filter(Boolean);
}

export function sortAvailableModels(models: AvailableModel[]): AvailableModel[] {
  return [...models].sort((a, b) => modelPriorityScore(a) - modelPriorityScore(b));
}

export function filterAvailableModels(
  models: AvailableModel[],
  query?: string,
  limit?: number,
): AvailableModel[] {
  const sorted = sortAvailableModels(models);
  const trimmed = query?.trim().toLowerCase();
  let matched = sorted;
  if (trimmed) {
    const tokens = normalizeModelQuery(trimmed);
    matched = sorted.filter((m) => {
      const hay = `${m.id} ${m.label} ${m.fullId}`.toLowerCase();
      if (hay.includes(trimmed)) return true;
      if (tokens.length === 0) return false;
      const hayNorm = normalizeModelQuery(hay).join(" ");
      return tokens.every((t) => hay.includes(t) || hayNorm.includes(t));
    });
  }
  return typeof limit === "number" && limit > 0 ? matched.slice(0, limit) : matched;
}

export function resolveModelFromList(
  baseProvider: string,
  models: AvailableModel[],
  requestedModel?: string,
): string {
  const sorted = sortAvailableModels(models);
  const trimmed = requestedModel?.trim();

  if (!trimmed) {
    const fallback = sorted[0];
    if (!fallback) {
      throw new Error(`No models available for Paseo provider "${baseProvider}".`);
    }
    return fallback.fullId;
  }

  const lower = trimmed.toLowerCase();
  const prefix = `${baseProvider.toLowerCase()}/`;
  const withoutProvider = lower.startsWith(prefix) ? trimmed.slice(prefix.length) : trimmed;
  const withoutProviderLower = withoutProvider.toLowerCase();

  const exactId = sorted.find(
    (m) => m.fullId.toLowerCase() === lower || m.id.toLowerCase() === withoutProviderLower,
  );
  if (exactId) return exactId.fullId;

  const exactLabel = sorted.find((m) => m.label.toLowerCase() === withoutProviderLower);
  if (exactLabel) return exactLabel.fullId;

  const fuzzy = filterAvailableModels(sorted, withoutProvider, 1)[0];
  if (fuzzy) return fuzzy.fullId;

  if (sorted.length === 0 && withoutProvider.includes("/")) {
    return `${baseProvider}/${withoutProvider}`;
  }

  const examples = sorted
    .slice(0, 5)
    .map((m) => `${m.label} (${m.id})`)
    .join(", ");
  throw new Error(
    `No model matching "${trimmed}" for provider "${baseProvider}".${examples ? ` Available examples: ${examples}` : ""}`,
  );
}

function extractTextFromTimelineItem(item: Record<string, unknown>): string | null {
  if (typeof item.text === "string" && item.text.trim()) return item.text;
  if (typeof item.message === "string" && item.message.trim()) return item.message;
  if (typeof item.content === "string" && item.content.trim()) return item.content;
  if (typeof item.title === "string" && item.title.trim()) return item.title;
  return null;
}

function parsePendingQuestion(rawRequest: Record<string, unknown>): PendingQuestion {
  const kindRaw = String(rawRequest.kind ?? "other");
  const kind: PendingQuestion["kind"] =
    kindRaw === "question" ||
    kindRaw === "plan" ||
    kindRaw === "mode" ||
    kindRaw === "tool"
      ? kindRaw
      : "other";

  const input = rawRequest.input as Record<string, unknown> | undefined;
  const rawQuestions = Array.isArray(input?.questions) ? input.questions : [];
  const questions: PendingQuestionItem[] = rawQuestions
    .filter((q): q is Record<string, unknown> => typeof q === "object" && q !== null)
    .map((q) => ({
      header: String(q.header ?? q.id ?? "Question"),
      question: String(q.question ?? q.label ?? q.prompt ?? ""),
      multiSelect: Boolean(q.multiSelect),
      options: Array.isArray(q.options)
        ? q.options
            .filter((o): o is Record<string, unknown> => typeof o === "object" && o !== null)
            .map((o) => ({
              id: String(o.id ?? o.value ?? o.label ?? ""),
              label: String(o.label ?? o.value ?? ""),
              description: typeof o.description === "string" ? o.description : undefined,
            }))
        : undefined,
    }));

  const rawActions = Array.isArray(rawRequest.actions) ? rawRequest.actions : [];
  const actions = rawActions
    .filter((a): a is Record<string, unknown> => typeof a === "object" && a !== null)
    .map((a) => ({
      id: String(a.id ?? ""),
      label: String(a.label ?? a.id ?? ""),
      behavior: (a.behavior === "deny" ? "deny" : "allow") as "allow" | "deny",
    }));

  return {
    requestId: String(rawRequest.id ?? crypto.randomUUID()),
    kind,
    title: typeof rawRequest.title === "string" ? rawRequest.title : undefined,
    description: typeof rawRequest.description === "string" ? rawRequest.description : undefined,
    questions: questions.length > 0 ? questions : undefined,
    actions: actions.length > 0 ? actions : undefined,
    createdAt: new Date().toISOString(),
  };
}

function formatPendingQuestionText(q: PendingQuestion): string {
  const parts: string[] = [];
  if (q.title) parts.push(q.title);
  if (q.description) parts.push(q.description);
  if (q.questions?.length) {
    for (const item of q.questions) {
      const opts = item.options?.length
        ? ` [${item.options.map((o) => o.label).join(" | ")}]`
        : "";
      parts.push(`${item.header}: ${item.question}${opts}`);
    }
  }
  return parts.join(" — ") || "Worker needs your input.";
}

export class PaseoSidecar implements WorkerBackend {
  private daemon: DaemonClient | null = null;
  private api: PaseoApi | null = null;
  private connected = false;
  private serverId: string | null = null;
  private lastError: string | null = null;
  private reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  private stopping = false;

  private readonly timelineUnsubs = new Map<string, () => void>();
  private readonly ownClientMessageIds = new Set<string>();
  private readonly recentTranscript = new Map<
    string,
    Array<{ role: "user" | "assistant" | "system"; text: string }>
  >();
  private readonly modelCache = new Map<
    string,
    { fetchedAt: number; models: AvailableModel[] }
  >();

  constructor(
    private readonly config: ServerConfig,
    private readonly db: HypersessionDb,
    private readonly attentionQueue: AttentionQueueService,
    private readonly summarizer: TurnSummarizer,
    private readonly callbacks: WorkerBackendCallbacks,
  ) {}

  getConnectionStatus(): PaseoConnectionStatus {
    return {
      connected: this.connected,
      url: this.config.paseoUrl,
      serverId: this.serverId,
      error: this.lastError,
    };
  }

  async start(): Promise<void> {
    this.stopping = false;
    const connectPromise = this.connectOnce();
    // Bound startup wait so HTTP/WS control plane comes up even when Paseo is offline;
    // DaemonClient continues connecting/reconnecting in the background.
    const { promise: timeoutPromise, resolve } = Promise.withResolvers<void>();
    const timer = setTimeout(resolve, 500);
    await Promise.race([connectPromise, timeoutPromise]);
    clearTimeout(timer);
  }

  async stop(): Promise<void> {
    this.stopping = true;
    if (this.reconnectTimer) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
    for (const unsub of this.timelineUnsubs.values()) {
      try {
        unsub();
      } catch {
        // Ignore teardown errors
      }
    }
    this.timelineUnsubs.clear();
    if (this.api) {
      await this.api.dispose().catch(() => {});
      this.api = null;
    }
    if (this.daemon) {
      await this.daemon.close().catch(() => {});
      this.daemon = null;
    }
    this.connected = false;
  }

  private scheduleReconnect(): void {
    if (this.stopping || this.reconnectTimer) return;
    this.reconnectTimer = setTimeout(() => {
      this.reconnectTimer = null;
      void this.connectOnce();
    }, 5_000);
  }

  private async connectOnce(): Promise<void> {
    try {
      const wsUrl = toPaseoWsUrl(this.config.paseoUrl);
      const daemon = new DaemonClient({
        url: wsUrl,
        clientId: `hypersession-${crypto.randomUUID().slice(0, 8)}`,
        clientType: "cli",
        password: this.config.paseoPassword ?? undefined,
        connectTimeoutMs: 5_000,
        reconnect: {
          enabled: true,
          baseDelayMs: 1_000,
          maxDelayMs: 10_000,
        },
      });

      this.daemon = daemon;
      await daemon.connect();
      if (this.stopping) {
        await daemon.close().catch(() => {});
        return;
      }
      const api = createPaseoApi(daemon);
      this.api = api;
      this.connected = true;
      this.lastError = null;

      await this.refreshServerId();
      await this.syncExistingAgents();
      this.callbacks.onStateChanged();
    } catch (err) {
      if (this.stopping) return;
      this.connected = false;
      this.lastError = err instanceof Error ? err.message : String(err);
      this.callbacks.onStateChanged();
      this.scheduleReconnect();
    }
  }

  private async refreshServerId(): Promise<void> {
    if (!this.api) return;
    try {
      const directory = await this.api.hosts.list();
      const self = (directory as unknown as { self?: { serverId?: string | null } }).self;
      if (self?.serverId) {
        this.serverId = self.serverId;
      }
    } catch {
      // Fallback: check daemon server info if available
      const info = (
        this.daemon as unknown as {
          getLastServerInfoMessage?: () => { payload?: { serverId?: string } } | null;
        }
      )?.getLastServerInfoMessage?.();
      if (info?.payload?.serverId) {
        this.serverId = info.payload.serverId;
      }
    }
  }

  private async syncExistingAgents(): Promise<void> {
    if (!this.api) return;
    const result = await this.api.agents.list({ subscribe: {} });
    for (const entry of result.entries) {
      const agent = (entry as unknown as { agent?: Record<string, unknown> }).agent ??
        (entry as unknown as Record<string, unknown>);
      const paseoAgentId = String(agent.id ?? "");
      if (!paseoAgentId) continue;
      const archivedAt = agent.archivedAt ?? null;
      const cwd = String(agent.cwd ?? process.cwd());
      const title =
        typeof agent.title === "string" && agent.title.trim()
          ? agent.title.trim()
          : path.basename(cwd);
      const workspaceId = typeof agent.workspaceId === "string" ? agent.workspaceId : null;
      const provider =
        typeof agent.provider === "string" ? agent.provider : this.config.paseoDefaultProvider;
      const status: WorkerStatus = archivedAt
        ? "archived"
        : mapPaseoStatus(typeof agent.status === "string" ? agent.status : null);

      const worker = this.db.upsertWorker({
        paseoAgentId,
        workspaceId,
        name: title,
        repoPath: cwd,
        provider,
        status,
      });

      if (worker.status !== "archived") {
        void this.ensureTimelineSubscription(worker.paseoAgentId);
      }
    }

    this.api.agents.subscribe((update) => {
      const payload = update as unknown as {
        agent?: Record<string, unknown>;
        agentId?: string;
      };
      const agent = payload.agent;
      const paseoAgentId = String(agent?.id ?? payload.agentId ?? "");
      if (!paseoAgentId || !agent) return;

      const existing = this.db.getWorkerByPaseoAgentId(paseoAgentId);
      const cwd = String(agent.cwd ?? existing?.repoPath ?? process.cwd());
      const title =
        typeof agent.title === "string" && agent.title.trim()
          ? agent.title.trim()
          : existing?.name ?? path.basename(cwd);
      const status: WorkerStatus = agent.archivedAt
        ? "archived"
        : existing?.status === "needs_input"
          ? "needs_input"
          : mapPaseoStatus(typeof agent.status === "string" ? agent.status : null);

      const worker = this.db.upsertWorker({
        paseoAgentId,
        workspaceId: typeof agent.workspaceId === "string" ? agent.workspaceId : existing?.workspaceId,
        name: title,
        repoPath: cwd,
        provider:
          typeof agent.provider === "string"
            ? agent.provider
            : existing?.provider ?? this.config.paseoDefaultProvider,
        status,
      });

      if (worker.status !== "archived") {
        void this.ensureTimelineSubscription(worker.paseoAgentId);
      }
      this.callbacks.onStateChanged();
    });
  }

  private requireConnected(): { api: PaseoApi; daemon: DaemonClient } {
    if (!this.api || !this.daemon || !this.connected) {
      throw new Error(
        `Paseo daemon is not connected (${this.config.paseoUrl})${this.lastError ? `: ${this.lastError}` : ""}`,
      );
    }
    return { api: this.api, daemon: this.daemon };
  }

  private appendTranscript(
    workerId: string,
    role: "user" | "assistant" | "system",
    text: string,
  ): void {
    const trimmed = text.trim();
    if (!trimmed) return;
    const list = this.recentTranscript.get(workerId) ?? [];
    list.push({ role, text: trimmed });
    if (list.length > 24) list.splice(0, list.length - 24);
    this.recentTranscript.set(workerId, list);
  }

  private async ensureTimelineSubscription(paseoAgentId: string): Promise<void> {
    if (!this.api || this.timelineUnsubs.has(paseoAgentId)) return;
    const handle = this.api.agents.ref(paseoAgentId);
    const sub = handle.timeline.subscribe((event) => {
      void this.handleTimelineEvent(paseoAgentId, handle, event);
    });
    const unsubFn =
      typeof sub === "function"
        ? (sub as () => void)
        : () => {
            (sub as { unsubscribe?: () => void })?.unsubscribe?.();
          };
    this.timelineUnsubs.set(paseoAgentId, unsubFn);

    const ready = (sub as unknown as { ready?: Promise<void> })?.ready;
    if (ready) {
      await ready.catch(() => {
        this.timelineUnsubs.delete(paseoAgentId);
      });
    }
  }

  private async handleTimelineEvent(
    paseoAgentId: string,
    handle: PaseoAgentHandle,
    event: PaseoAgentTimelineEvent,
  ): Promise<void> {
    const worker = this.db.getWorkerByPaseoAgentId(paseoAgentId);
    if (!worker) return;

    const raw = event as unknown as {
      event?: Record<string, unknown>;
      payload?: Record<string, unknown>;
      seq?: number;
      epoch?: string;
    };
    const payload = raw.payload ?? raw.event;
    if (!payload) return;

    if (typeof raw.seq === "number") {
      this.db.updateWorkerPatch(worker.id, { lastCursor: String(raw.seq) });
    }

    const type = String(payload.type ?? "");
    if (type === "subscription_restored") {
      // ADR-0004: live timelines are not replayed across reconnects; refetch tail.
      await this.refetchTailIntoBuffer(worker, handle).catch(() => {});
      return;
    }

    if (type === "timeline") {
      const item = payload.item as Record<string, unknown> | undefined;
      if (!item) return;
      const itemType = String(item.type ?? "");
      const text = extractTextFromTimelineItem(item);

      if (itemType === "user_message" && text) {
        this.appendTranscript(worker.id, "user", text);
        const clientMessageId =
          typeof item.clientMessageId === "string" ? item.clientMessageId : null;
        if (clientMessageId && this.ownClientMessageIds.has(clientMessageId)) {
          this.ownClientMessageIds.delete(clientMessageId);
        } else {
          // Human typed directly into Paseo Web UI iframe → silently sync Orchestrator.
          this.db.recordEvent({ workerId: worker.id, eventType: "manual_user_message", payload: { text } });
          this.callbacks.onManualUserMessage(worker, text);
        }
      } else if (itemType === "assistant_message" && text) {
        this.appendTranscript(worker.id, "assistant", text);
      } else if (itemType === "error" && text) {
        this.appendTranscript(worker.id, "system", `Error: ${text}`);
      }
      return;
    }

    if (type === "turn_started") {
      this.db.updateWorkerPatch(worker.id, {
        status: "running",
        pendingQuestion: null,
      });
      this.attentionQueue.acknowledge(worker.id);
      this.callbacks.onStateChanged();
      return;
    }

    if (type === "turn_canceled") {
      this.db.updateWorkerPatch(worker.id, {
        status: "idle",
        pendingQuestion: null,
      });
      this.callbacks.onStateChanged();
      return;
    }

    if (type === "turn_completed") {
      const summary = await this.summarizer.summarize({
        workerName: worker.name,
        reason: "completed",
        recentMessages: this.recentTranscript.get(worker.id) ?? [],
      });
      this.db.updateWorkerPatch(worker.id, {
        status: summary.status === "needs_input" ? "needs_input" : "completed",
        lastSummary: summary.summary,
        needsFromUser: summary.needsFromUser,
        pendingQuestion: null,
      });
      this.db.recordEvent({ workerId: worker.id, eventType: "turn_completed", payload: summary });
      this.attentionQueue.enqueue({
        workerId: worker.id,
        workerName: worker.name,
        reason: summary.status,
        summary: summary.summary,
        needsFromUser: summary.needsFromUser,
      });
      this.callbacks.onStateChanged();
      return;
    }

    if (type === "turn_failed") {
      const errorMessage =
        typeof payload.error === "string"
          ? payload.error
          : typeof payload.message === "string"
            ? payload.message
            : "Worker turn failed";
      const summary = await this.summarizer.summarize({
        workerName: worker.name,
        reason: "failed",
        recentMessages: this.recentTranscript.get(worker.id) ?? [],
        errorMessage,
      });
      this.db.updateWorkerPatch(worker.id, {
        status: "failed",
        lastSummary: summary.summary,
        needsFromUser: summary.needsFromUser,
        pendingQuestion: null,
      });
      this.db.recordEvent({ workerId: worker.id, eventType: "turn_failed", payload: summary });
      this.attentionQueue.enqueue({
        workerId: worker.id,
        workerName: worker.name,
        reason: "failed",
        summary: summary.summary,
        needsFromUser: summary.needsFromUser,
      });
      this.callbacks.onStateChanged();
      return;
    }

    if (type === "permission_requested") {
      const request = payload.request as Record<string, unknown> | undefined;
      if (!request) return;
      const pending = parsePendingQuestion(request);

      // ADR-0001: auto-approve routine tool permissions; escalate clarifying questions/plans to voice.
      if (pending.kind === "tool" && this.config.autoApproveTools) {
        const allowAction = pending.actions?.find((a) => a.behavior === "allow");
        await handle
          .respondToPermission({
            requestId: pending.requestId,
            response: {
              behavior: "allow",
              ...(allowAction ? { selectedActionId: allowAction.id } : {}),
            } as Parameters<PaseoAgentHandle["respondToPermission"]>[0]["response"],
          })
          .catch(() => {});
        return;
      }

      const questionText = formatPendingQuestionText(pending);
      const summary = await this.summarizer.summarize({
        workerName: worker.name,
        reason: "needs_input",
        recentMessages: this.recentTranscript.get(worker.id) ?? [],
        pendingQuestionText: questionText,
      });

      this.db.updateWorkerPatch(worker.id, {
        status: "needs_input",
        lastSummary: summary.summary,
        needsFromUser: summary.needsFromUser ?? questionText,
        pendingQuestion: pending,
      });
      this.db.recordEvent({
        workerId: worker.id,
        eventType: "needs_input",
        payload: { pending, summary },
      });
      this.attentionQueue.enqueue({
        workerId: worker.id,
        workerName: worker.name,
        reason: "needs_input",
        summary: summary.summary,
        needsFromUser: summary.needsFromUser ?? questionText,
      });
      this.callbacks.onStateChanged();
      return;
    }

    if (type === "permission_resolved") {
      const requestId = String(payload.requestId ?? "");
      if (worker.pendingQuestion && worker.pendingQuestion.requestId === requestId) {
        this.db.updateWorkerPatch(worker.id, {
          pendingQuestion: null,
          status: "running",
        });
        this.attentionQueue.acknowledge(worker.id);
        this.callbacks.onStateChanged();
      }
    }
  }

  private async refetchTailIntoBuffer(
    worker: Worker,
    handle: PaseoAgentHandle,
  ): Promise<void> {
    const page = await handle.timeline.refetch({ direction: "tail", limit: 20 });
    const rows = ((page as unknown as { items?: unknown[]; entries?: unknown[] }).items ??
      (page as unknown as { entries?: unknown[] }).entries ??
      []) as Array<Record<string, unknown>>;
    for (const row of rows) {
      const item = (row.item as Record<string, unknown> | undefined) ?? row;
      const itemType = String(item.type ?? "");
      const text = extractTextFromTimelineItem(item);
      if (!text) continue;
      if (itemType === "user_message") this.appendTranscript(worker.id, "user", text);
      if (itemType === "assistant_message") this.appendTranscript(worker.id, "assistant", text);
    }
  }

  private extractBaseProvider(rawProvider?: string): string {
    const value = rawProvider?.trim() || this.config.paseoDefaultProvider;
    const slash = value.indexOf("/");
    return slash > 0 ? value.slice(0, slash) : value;
  }

  private async fetchModelsForProvider(baseProvider: string): Promise<AvailableModel[]> {
    const cached = this.modelCache.get(baseProvider);
    if (cached && Date.now() - cached.fetchedAt < 60_000) {
      return cached.models;
    }

    const { api } = this.requireConnected();
    const result = await api.providers.listModels(baseProvider);
    const rawModels = Array.isArray(result.models) ? result.models : [];
    const models: AvailableModel[] = rawModels
      .filter((m) => typeof m?.id === "string" && m.id.trim().length > 0)
      .map((m) => ({
        id: m.id,
        provider: baseProvider,
        fullId: `${baseProvider}/${m.id}`,
        label: typeof m.label === "string" && m.label.trim() ? m.label.trim() : m.id,
        isDefault: "isDefault" in m && Boolean(m.isDefault),
      }));

    this.modelCache.set(baseProvider, { fetchedAt: Date.now(), models });
    return models;
  }

  async listModels(options: ListModelsOptions = {}): Promise<AvailableModel[]> {
    const baseProvider = this.extractBaseProvider(options.provider);
    const models = await this.fetchModelsForProvider(baseProvider);
    return filterAvailableModels(models, options.query, options.limit);
  }

  private async resolveProviderModel(
    requestedProvider?: string,
    requestedModel?: string,
  ): Promise<string> {
    const rawProvider = requestedProvider?.trim() || this.config.paseoDefaultProvider;
    const trimmedModel = requestedModel?.trim();

    if (!trimmedModel && rawProvider.includes("/")) {
      return rawProvider;
    }

    const baseProvider = this.extractBaseProvider(rawProvider);
    const models = await this.fetchModelsForProvider(baseProvider);
    return resolveModelFromList(baseProvider, models, trimmedModel);
  }

  async createWorker(input: CreateWorkerRequest): Promise<Worker> {
    const { api } = this.requireConnected();
    const providerModel = await this.resolveProviderModel(input.provider, input.model);
    const explicitName = input.name?.trim() || undefined;
    const fallbackName = path.basename(input.repoPath) || "worker";

    // Automatically isolate with a git worktree if another active Worker already uses the same repo.
    const existingOnRepo = this.db
      .listWorkers(false)
      .some((w) => path.resolve(w.repoPath) === path.resolve(input.repoPath));
    const useWorktree = input.useWorktree ?? existingOnRepo;
    const branchName = useWorktree
      ? input.branchName || slugifyBranch(explicitName ?? fallbackName)
      : null;

    const clientMessageId = input.prompt ? `hs-${crypto.randomUUID()}` : undefined;
    if (clientMessageId) {
      this.ownClientMessageIds.add(clientMessageId);
    }

    const createOptions: Parameters<PaseoApi["agents"]["create"]>[0] = {
      cwd: input.repoPath,
      ...(explicitName ? { title: explicitName } : {}),
      config: {
        provider: providerModel,
      },
      ...(input.prompt ? { prompt: input.prompt, clientMessageId } : {}),
      ...(useWorktree && branchName
        ? {
            worktree: {
              mode: "branch-off" as const,
              newBranch: branchName,
            },
          }
        : {}),
    };

    const handle = await api.agents.create(createOptions);
    const worker = this.db.upsertWorker({
      paseoAgentId: handle.id,
      workspaceId: handle.workspaceId,
      name: explicitName ?? fallbackName,
      repoPath: input.repoPath,
      worktreePath: useWorktree ? handle.cwd : null,
      branchName,
      provider: providerModel,
      status: input.prompt ? "running" : "idle",
    });

    if (input.prompt) {
      this.appendTranscript(worker.id, "user", input.prompt);
    }
    await this.ensureTimelineSubscription(worker.paseoAgentId);
    this.callbacks.onStateChanged();
    return worker;
  }

  async dispatchToWorker(
    worker: Worker,
    message: string,
    mode: DispatchMode = "steer",
  ): Promise<void> {
    const { api } = this.requireConnected();
    const handle = api.agents.ref(worker.paseoAgentId);
    const clientMessageId = `hs-${crypto.randomUUID()}`;
    this.ownClientMessageIds.add(clientMessageId);
    if (this.ownClientMessageIds.size > 200) {
      const oldest = this.ownClientMessageIds.values().next().value;
      if (oldest) this.ownClientMessageIds.delete(oldest);
    }

    await handle.send(message, {
      activeTurnBehavior: mode,
      clientMessageId,
    } as Parameters<PaseoAgentHandle["send"]>[1]);

    this.appendTranscript(worker.id, "user", message);
    this.db.updateWorkerPatch(worker.id, {
      status: "running",
      needsFromUser: null,
    });
    this.attentionQueue.acknowledge(worker.id);
    this.db.recordEvent({ workerId: worker.id, eventType: "dispatch", payload: { message, mode } });
    this.callbacks.onStateChanged();
  }

  async answerWorkerQuestion(input: AnswerQuestionRequest): Promise<void> {
    const { api } = this.requireConnected();
    const pending = input.worker.pendingQuestion;
    if (!pending) {
      // No structured permission pending; deliver answer as a normal Dispatch.
      await this.dispatchToWorker(input.worker, input.answerText, "steer");
      return;
    }

    const handle = api.agents.ref(input.worker.paseoAgentId);
    const approve = input.approve !== false;

    let responsePayload: Record<string, unknown>;
    if (!approve) {
      const denyAction = pending.actions?.find((a) => a.behavior === "deny");
      responsePayload = {
        behavior: "deny",
        message: input.answerText,
        ...(denyAction ? { selectedActionId: denyAction.id } : {}),
      };
    } else if (pending.kind === "question") {
      const answers: Record<string, string> = { ...(input.answersByHeader ?? {}) };
      if (Object.keys(answers).length === 0) {
        const firstHeader = pending.questions?.[0]?.header ?? "Question";
        answers[firstHeader] = input.answerText;
      }
      responsePayload = {
        behavior: "allow",
        updatedInput: { answers },
        ...(input.selectedActionId ? { selectedActionId: input.selectedActionId } : {}),
      };
    } else {
      const allowAction =
        (input.selectedActionId
          ? pending.actions?.find((a) => a.id === input.selectedActionId)
          : undefined) ?? pending.actions?.find((a) => a.behavior === "allow");
      responsePayload = {
        behavior: "allow",
        ...(allowAction ? { selectedActionId: allowAction.id } : {}),
      };
    }

    await handle.respondToPermission({
      requestId: pending.requestId,
      response: responsePayload as Parameters<PaseoAgentHandle["respondToPermission"]>[0]["response"],
    });

    this.appendTranscript(input.worker.id, "user", `[Answer] ${input.answerText}`);
    this.db.updateWorkerPatch(input.worker.id, {
      status: "running",
      pendingQuestion: null,
      needsFromUser: null,
    });
    this.attentionQueue.acknowledge(input.worker.id);
    this.callbacks.onStateChanged();
  }

  async cancelWorker(worker: Worker): Promise<void> {
    const { daemon } = this.requireConnected();
    await daemon.cancelAgent(worker.paseoAgentId);
    this.db.updateWorkerPatch(worker.id, {
      status: "idle",
      pendingQuestion: null,
    });
    this.callbacks.onStateChanged();
  }

  async archiveWorker(worker: Worker, force = false): Promise<ArchiveWorkerResult> {
    const { api } = this.requireConnected();
    const handle = api.agents.ref(worker.paseoAgentId);
    await handle.archive();

    let warnings: string[] | undefined;
    if (worker.workspaceId && worker.worktreePath) {
      const wsResult = await api.workspaces.archive(worker.workspaceId, { force });
      if (wsResult.warnings && wsResult.warnings.length > 0 && !wsResult.archivedAt) {
        warnings = wsResult.warnings.map((w) =>
          typeof w === "string"
            ? w
            : String((w as { message?: string; reason?: string }).message ?? "Workspace archive warning"),
        );
      }
    }

    const unsub = this.timelineUnsubs.get(worker.paseoAgentId);
    if (unsub) {
      unsub();
      this.timelineUnsubs.delete(worker.paseoAgentId);
    }

    this.db.updateWorkerPatch(worker.id, {
      status: "archived",
      pendingQuestion: null,
    });
    this.attentionQueue.acknowledge(worker.id);
    if (this.db.getFocus().workerId === worker.id) {
      this.db.setFocus(null);
    }
    this.callbacks.onStateChanged();
    return { archived: true, warnings };
  }

  async readWorkerContext(worker: Worker, limit = 15): Promise<string> {
    const { api } = this.requireConnected();
    const handle = api.agents.ref(worker.paseoAgentId);
    const page = await handle.timeline.refetch({ direction: "tail", limit });
    const rows = ((page as unknown as { items?: unknown[]; entries?: unknown[] }).items ??
      (page as unknown as { entries?: unknown[] }).entries ??
      []) as Array<Record<string, unknown>>;

    const lines: string[] = [];
    for (const row of rows) {
      const item = (row.item as Record<string, unknown> | undefined) ?? row;
      const itemType = String(item.type ?? "event");
      const text = extractTextFromTimelineItem(item);
      if (itemType === "tool_call") {
        const name = String(item.name ?? item.toolName ?? "tool");
        const status = String(item.status ?? "");
        lines.push(`[tool:${name} ${status}] ${text ?? ""}`.trim());
      } else if (text) {
        lines.push(`[${itemType}] ${text}`);
      }
    }

    if (lines.length === 0) {
      const cached = this.recentTranscript.get(worker.id) ?? [];
      return cached.map((m) => `[${m.role}] ${m.text}`).join("\n") || "No messages yet.";
    }
    return lines.join("\n");
  }

  async getWorkerDiff(worker: Worker): Promise<string> {
    const { daemon } = this.requireConnected();
    const cwd = worker.worktreePath ?? worker.repoPath;
    const diff = await daemon.getCheckoutDiff(cwd, { mode: "uncommitted" });
    const raw = diff as unknown as {
      files?: Array<{ path?: string; additions?: number; deletions?: number; patch?: string }>;
      diff?: string;
    };
    if (typeof raw.diff === "string" && raw.diff.trim()) {
      return raw.diff.slice(0, 8_000);
    }
    if (Array.isArray(raw.files) && raw.files.length > 0) {
      return raw.files
        .map((f) => {
          const stats = `+${f.additions ?? 0}/-${f.deletions ?? 0}`;
          const patch = f.patch ? `\n${f.patch.slice(0, 1_500)}` : "";
          return `${f.path ?? "unknown"} (${stats})${patch}`;
        })
        .join("\n\n")
        .slice(0, 8_000);
    }
    return "No uncommitted changes.";
  }
}
