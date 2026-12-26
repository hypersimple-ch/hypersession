import { mkdirSync, readFileSync, renameSync, unlinkSync, writeFileSync } from "node:fs";
import { createConnection, createServer, type Server, type Socket } from "node:net";
import { homedir } from "node:os";
import { join } from "node:path";

type AgentCli = "omp";
type DeliverAs = "steer" | "followUp";

interface AgentDescriptor {
  cli: AgentCli;
  pid: number;
  proc_start_time?: number;
  session_id?: string;
  title?: string;
  cwd: string;
  kitty_socket?: string;
  kitty_window_id?: number;
  state: "idle" | "working" | "waiting";
  ipc_socket: string;
  updated_at: string;
}

interface IpcRequest {
  id?: string;
  action: "dispatch" | "cancel" | "set_model" | "set_effort" | "compact" | "list_models";
  text?: string;
  mode?: "steer" | "queue" | "interrupt";
  model?: string;
  effort?: string;
  instructions?: string;
}

interface IpcResponse {
  id?: string;
  ok: boolean;
  message?: string;
  models?: string[];
  error?: string;
}

// ExtensionAPI/ExtensionContext are intentionally structural because host `omp`
// is distributed as a standalone ELF binary without an on-disk `.d.ts` package.
interface ExtensionContext {
  cwd?: string;
  isIdle?: () => boolean;
  abort?: () => void;
  compact?: (options?: { customInstructions?: string }) => Promise<void> | void;
  getModel?: () => { id?: string; provider?: string } | undefined;
  modelRegistry?: {
    getAvailable?: () => Array<Record<string, unknown>>;
    getAll?: () => Array<Record<string, unknown>>;
  };
  sessionManager?: {
    getSessionId?: () => string | undefined;
    getSessionFile?: () => string | undefined;
  };
}

interface ExtensionAPI {
  on: (event: string, handler: (event: Record<string, unknown>, ctx: ExtensionContext) => unknown) => void;
  sendUserMessage?: (
    content: string,
    options?: { deliverAs?: DeliverAs; attribution?: string },
  ) => Promise<void> | void;
  setModel?: (model: unknown) => Promise<boolean> | boolean;
  setThinkingLevel?: (level: string) => void;
  getThinkingLevel?: () => string | undefined;
  getSessionName?: () => string | undefined;
  logger?: {
    debug?: (msg: string, meta?: Record<string, unknown>) => void;
    warn?: (msg: string, meta?: Record<string, unknown>) => void;
  };
}

let rootSessionRegistered = false;
const DISPATCH_ACK_GRACE_MS = 50;

/**
 * Waits briefly for `sendUserMessage` to either settle immediately (e.g. busy steer/followUp
 * or immediate validation rejection) or start an idle turn. When idle, `omp`'s `sendUserMessage`
 * resolves only after the entire agent turn finishes, which would otherwise exceed the daemon's
 * IPC timeout and cause the Orchestrator to retry and duplicate the message.
 */
async function awaitDispatchStart(
  result: Promise<void> | void,
  onLateError: (err: unknown) => void,
): Promise<void> {
  if (
    !result ||
    typeof result !== "object" ||
    !("then" in result) ||
    typeof result.then !== "function"
  ) {
    return;
  }
  let settled = false;
  const guarded = Promise.resolve(result).then(
    () => {
      settled = true;
    },
    (err: unknown) => {
      if (settled) {
        onLateError(err);
        return;
      }
      settled = true;
      throw err;
    },
  );
  const { promise: gracePromise, resolve: resolveGrace } = Promise.withResolvers<void>();
  const timer = setTimeout(() => {
    settled = true;
    resolveGrace();
  }, DISPATCH_ACK_GRACE_MS);
  if (typeof timer === "object" && timer !== null && "unref" in timer && typeof timer.unref === "function") {
    timer.unref();
  }
  try {
    await Promise.race([guarded, gracePromise]);
  } finally {
    clearTimeout(timer);
  }
}

function readProcStartTime(pid: number): number | undefined {
  try {
    const stat = readFileSync(`/proc/${pid}/stat`, "utf8");
    const closeParen = stat.lastIndexOf(")");
    if (closeParen === -1) return undefined;
    const fields = stat.slice(closeParen + 1).trim().split(/\s+/);
    const raw = fields[19];
    if (!raw) return undefined;
    const parsed = Number.parseInt(raw, 10);
    return Number.isFinite(parsed) && parsed >= 0 ? parsed : undefined;
  } catch {
    return undefined;
  }
}

function hypersessionStateDir(): string {
  const xdg = process.env.XDG_STATE_HOME?.trim();
  const base = xdg && xdg.length > 0 ? xdg : join(homedir(), ".local", "state");
  return join(base, "hypersession");
}

function hypersessionControlSocket(): string {
  const explicit = process.env.HYPERSESSION_SOCKET?.trim();
  if (explicit && explicit.length > 0) return explicit;
  const runtime = process.env.XDG_RUNTIME_DIR?.trim();
  if (runtime && runtime.length > 0) return join(runtime, "hypersession.sock");
  const uid = typeof process.getuid === "function" ? process.getuid() : 0;
  return `/tmp/hypersession-${uid}.sock`;
}

function ompIpcSocketPath(pid: number): string {
  const runtime = process.env.XDG_RUNTIME_DIR?.trim();
  const base = runtime && runtime.length > 0 ? runtime : "/tmp";
  return join(base, `hypersession-omp-${pid}.sock`);
}

function descriptorPath(pid: number): string {
  return join(hypersessionStateDir(), "agents", `${pid}.json`);
}

function writeDescriptor(desc: AgentDescriptor): void {
  const dir = join(hypersessionStateDir(), "agents");
  mkdirSync(dir, { recursive: true });
  const target = descriptorPath(desc.pid);
  const tmp = `${target}.${process.pid}.${Date.now()}.tmp`;
  writeFileSync(tmp, JSON.stringify(desc, null, 2) + "\n", "utf8");
  renameSync(tmp, target);
}

function removeDescriptor(pid: number): void {
  try {
    unlinkSync(descriptorPath(pid));
  } catch {
    // ignore missing descriptor
  }
}

function removeSocket(path: string): void {
  try {
    unlinkSync(path);
  } catch {
    // ignore missing socket
  }
}

function writeCleanExitMarker(cli: AgentCli, pid: number, procStartTime?: number): void {
  try {
    const dir = join(hypersessionStateDir(), "clean-exits");
    mkdirSync(dir, { recursive: true });
    const st = procStartTime !== undefined ? String(procStartTime) : "unknown";
    const target = join(dir, `${cli}-${pid}-${st}.json`);
    const tmp = `${target}.${process.pid}.${Date.now()}.tmp`;
    const payload = {
      cli,
      pid,
      proc_start_time: procStartTime,
      exited_at: new Date().toISOString(),
    };
    writeFileSync(tmp, JSON.stringify(payload, null, 2) + "\n", "utf8");
    renameSync(tmp, target);
  } catch {
    // Never disrupt host omp session.
  }
}

function emitAgentEvent(
  event: Record<string, unknown>,
  callbacks?: { onDelivered?: () => void; onFailure?: () => void },
): void {
  const sockPath = hypersessionControlSocket();
  const payload = JSON.stringify({ type: "agent_event", event }) + "\n";
  let settled = false;
  const failOnce = (): void => {
    if (settled) return;
    settled = true;
    callbacks?.onFailure?.();
  };
  try {
    const client: Socket = createConnection(sockPath);
    client.setTimeout(500);
    client.on("connect", () => {
      client.write(payload, (err) => {
        if (err) {
          failOnce();
          return;
        }
        if (!settled) {
          settled = true;
          callbacks?.onDelivered?.();
        }
        client.end();
      });
    });
    client.on("timeout", () => {
      failOnce();
      client.destroy();
    });
    client.on("error", () => {
      // Daemon offline is expected when Hypersession is not running.
      failOnce();
    });
  } catch {
    // Never disrupt host omp session.
    failOnce();
  }
}

function listAvailableModels(ctx: ExtensionContext | null): string[] {
  if (!ctx?.modelRegistry) return [];
  const raw =
    typeof ctx.modelRegistry.getAvailable === "function"
      ? ctx.modelRegistry.getAvailable()
      : typeof ctx.modelRegistry.getAll === "function"
        ? ctx.modelRegistry.getAll()
        : [];
  const ids = new Set<string>();
  for (const item of raw ?? []) {
    if (!item || typeof item !== "object") continue;
    const provider = typeof item.provider === "string" ? item.provider : undefined;
    const id = typeof item.id === "string" ? item.id : undefined;
    if (provider && id) {
      ids.add(`${provider}/${id}`);
    } else if (id) {
      ids.add(id);
    }
  }
  return Array.from(ids);
}

function findModelObject(ctx: ExtensionContext | null, requested: string): unknown {
  if (!ctx?.modelRegistry) return requested;
  const raw =
    typeof ctx.modelRegistry.getAvailable === "function"
      ? ctx.modelRegistry.getAvailable()
      : typeof ctx.modelRegistry.getAll === "function"
        ? ctx.modelRegistry.getAll()
        : [];
  const needle = requested.trim().toLowerCase();
  for (const item of raw ?? []) {
    if (!item || typeof item !== "object") continue;
    const provider = typeof item.provider === "string" ? item.provider : "";
    const id = typeof item.id === "string" ? item.id : "";
    const full = provider && id ? `${provider}/${id}` : id;
    if (full.toLowerCase() === needle || id.toLowerCase() === needle) {
      return item;
    }
  }
  return requested;
}

function parseKittyWindowId(): number | undefined {
  const raw = process.env.KITTY_WINDOW_ID?.trim();
  if (!raw) return undefined;
  const parsed = Number.parseInt(raw, 10);
  return Number.isFinite(parsed) && parsed > 0 ? parsed : undefined;
}

function parseQuestionOption(opt: unknown, idx: number): Record<string, unknown> | null {
  if (typeof opt === "string") {
    const label = opt.trim();
    if (!label) return null;
    return {
      id: `opt_${idx + 1}`,
      label,
      selected: false,
    };
  }
  if (!opt || typeof opt !== "object") return null;
  const obj = opt as Record<string, unknown>;
  const rawLabel =
    typeof obj.label === "string"
      ? obj.label
      : typeof obj.text === "string"
        ? obj.text
        : "";
  const label = rawLabel.trim();
  if (!label) return null;
  const id =
    typeof obj.id === "string" && obj.id.trim().length > 0
      ? obj.id.trim()
      : `opt_${idx + 1}`;
  const description =
    typeof obj.description === "string" && obj.description.trim().length > 0
      ? obj.description.trim()
      : undefined;
  const selected = Boolean(obj.selected);
  const out: Record<string, unknown> = { id, label, selected };
  if (description !== undefined) out.description = description;
  return out;
}

function decodeQuestionsArray(value: unknown): Array<Record<string, unknown>> {
  let raw: unknown = value;
  if (typeof raw === "string") {
    const trimmed = raw.trim();
    if (!trimmed) return [];
    try {
      raw = JSON.parse(trimmed);
    } catch {
      return [];
    }
  }
  if (!Array.isArray(raw)) return [];
  const parsed: Array<Record<string, unknown>> = [];
  for (const item of raw) {
    if (!item || typeof item !== "object") continue;
    const obj = item as Record<string, unknown>;
    const question =
      typeof obj.question === "string" && obj.question.trim().length > 0
        ? obj.question.trim()
        : "User input requested";
    const options = Array.isArray(obj.options)
      ? obj.options
          .map((opt, idx) => parseQuestionOption(opt, idx))
          .filter((o): o is Record<string, unknown> => o !== null)
      : [];
    const multi_select = Boolean(
      obj.multi ?? obj.is_multi_select ?? obj.multi_select ?? obj.multiSelect ?? false,
    );
    const out: Record<string, unknown> = {
      question,
      options,
      multi_select,
    };
    if (typeof obj.id === "string" && obj.id.trim().length > 0) {
      out.id = obj.id.trim();
    }
    if (typeof obj.header === "string" && obj.header.trim().length > 0) {
      out.header = obj.header.trim();
    }
    if (
      typeof obj.recommended === "number" &&
      Number.isInteger(obj.recommended) &&
      obj.recommended >= 0 &&
      obj.recommended < options.length
    ) {
      out.recommended = obj.recommended;
    }
    parsed.push(out);
  }
  return parsed;
}

function buildPendingQuestion(event: Record<string, unknown>): Record<string, unknown> {
  const args = (event.input ?? event.args ?? {}) as Record<string, unknown>;
  const rawHtml = typeof args.html === "string" ? args.html : undefined;
  const requestId =
    typeof event.toolCallId === "string" && event.toolCallId.length > 0
      ? event.toolCallId
      : `omp-ask-${Date.now()}`;
  const parsedQuestions = decodeQuestionsArray(args.questions);
  if (parsedQuestions.length > 0) {
    const first = parsedQuestions[0];
    return {
      request_id: requestId,
      question: first.question,
      options: first.options,
      multi_select: first.multi_select,
      questions: parsedQuestions,
      current_index: 0,
      answered: [],
      raw_html: rawHtml,
      created_at: new Date().toISOString(),
    };
  }
  const stripped = rawHtml ? rawHtml.replace(/<[^>]+>/g, " ").replace(/\s+/g, " ").trim() : "";
  const question =
    typeof args.question === "string" && args.question.trim().length > 0
      ? args.question.trim()
      : stripped || "User input requested";
  return {
    request_id: requestId,
    question,
    options: [],
    multi_select: false,
    questions: [],
    current_index: 0,
    answered: [],
    raw_html: rawHtml,
    created_at: new Date().toISOString(),
  };
}

function registerHypersessionBridge(pi: ExtensionAPI): void {
  const pid = process.pid;
  const procStartTime = readProcStartTime(pid);
  const ipcSocket = ompIpcSocketPath(pid);
  const kittySocket = process.env.KITTY_LISTEN_ON?.trim() || undefined;
  const kittyWindowId = parseKittyWindowId();

  let lastCtx: ExtensionContext | null = null;
  let state: "idle" | "working" | "waiting" = "idle";
  let ipcServer: Server | null = null;
  let cleanedUp = false;

  const publishDescriptor = (): void => {
    const cwd = lastCtx?.cwd ?? process.cwd();
    const sessionId = lastCtx?.sessionManager?.getSessionId?.();
    const title = pi.getSessionName?.();
    writeDescriptor({
      cli: "omp",
      pid,
      proc_start_time: procStartTime,
      session_id: sessionId,
      title,
      cwd,
      kitty_socket: kittySocket,
      kitty_window_id: kittyWindowId,
      state,
      ipc_socket: ipcSocket,
      updated_at: new Date().toISOString(),
    });
  };

  const emitRegistered = (): void => {
    emitAgentEvent({
      type: "registered",
      cli: "omp",
      pid,
      proc_start_time: procStartTime,
      cwd: lastCtx?.cwd ?? process.cwd(),
      kitty_socket: kittySocket,
      kitty_window_id: kittyWindowId,
      session_id: lastCtx?.sessionManager?.getSessionId?.(),
      title: pi.getSessionName?.(),
      transcript_path: lastCtx?.sessionManager?.getSessionFile?.(),
    });
  };

  const handleIpcRequest = async (req: IpcRequest): Promise<IpcResponse> => {
    try {
      switch (req.action) {
        case "dispatch": {
          const text = (req.text ?? "").trim();
          if (!text) {
            return { id: req.id, ok: false, error: "empty dispatch text" };
          }
          if (req.mode === "interrupt" && lastCtx && !lastCtx.isIdle?.()) {
            lastCtx.abort?.();
          }
          if (!pi.sendUserMessage) {
            return { id: req.id, ok: false, error: "sendUserMessage unavailable" };
          }
          const deliverAs: DeliverAs = req.mode === "queue" ? "followUp" : "steer";
          const idle = lastCtx?.isIdle?.() ?? true;
          const sendResult = idle
            ? pi.sendUserMessage(text)
            : pi.sendUserMessage(text, { deliverAs });
          await awaitDispatchStart(sendResult, (err) => {
            pi.logger?.warn?.("hypersession-bridge dispatch turn failed", {
              error: err instanceof Error ? err.message : String(err),
            });
          });
          return { id: req.id, ok: true, message: "dispatched" };
        }
        case "cancel": {
          lastCtx?.abort?.();
          return { id: req.id, ok: true, message: "canceled" };
        }
        case "set_model": {
          if (!req.model) {
            return { id: req.id, ok: false, error: "missing model" };
          }
          if (!pi.setModel) {
            return { id: req.id, ok: false, error: "setModel unavailable" };
          }
          const target = findModelObject(lastCtx, req.model);
          const ok = Boolean(await pi.setModel(target));
          return ok
            ? { id: req.id, ok: true, message: `model=${req.model}` }
            : { id: req.id, ok: false, error: `model rejected: ${req.model}` };
        }
        case "set_effort": {
          if (!req.effort) {
            return { id: req.id, ok: false, error: "missing effort" };
          }
          if (!pi.setThinkingLevel) {
            return { id: req.id, ok: false, error: "setThinkingLevel unavailable" };
          }
          pi.setThinkingLevel(req.effort);
          return { id: req.id, ok: true, message: `effort=${req.effort}` };
        }
        case "compact": {
          if (!lastCtx?.compact) {
            return { id: req.id, ok: false, error: "compact unavailable" };
          }
          await lastCtx.compact(
            req.instructions ? { customInstructions: req.instructions } : undefined,
          );
          return { id: req.id, ok: true, message: "compacted" };
        }
        case "list_models": {
          return { id: req.id, ok: true, models: listAvailableModels(lastCtx) };
        }
        default:
          return { id: req.id, ok: false, error: "unknown action" };
      }
    } catch (err) {
      return {
        id: req.id,
        ok: false,
        error: err instanceof Error ? err.message : String(err),
      };
    }
  };

  const startIpcServer = (): void => {
    removeSocket(ipcSocket);
    try {
      const server = createServer((socket) => {
        let buf = "";
        socket.on("data", (chunk) => {
          buf += chunk.toString("utf8");
          let nl = buf.indexOf("\n");
          while (nl !== -1) {
            const line = buf.slice(0, nl).trim();
            buf = buf.slice(nl + 1);
            nl = buf.indexOf("\n");
            if (!line) continue;
            void (async () => {
              let resp: IpcResponse;
              try {
                const req = JSON.parse(line) as IpcRequest;
                resp = await handleIpcRequest(req);
              } catch (err) {
                resp = {
                  ok: false,
                  error: err instanceof Error ? err.message : String(err),
                };
              }
              if (!socket.destroyed) {
                socket.write(JSON.stringify(resp) + "\n");
              }
            })();
          }
        });
      });
      server.on("error", (err) => {
        pi.logger?.warn?.("hypersession-bridge IPC server error", { error: String(err) });
      });
      server.listen(ipcSocket);
      ipcServer = server;
    } catch (err) {
      pi.logger?.warn?.("hypersession-bridge failed to bind IPC socket", { error: String(err) });
    }
  };

  let fatalSignal: NodeJS.Signals | null = null;
  let fatalError = false;
  let lastExitCode: number | undefined;
  let shutdownClean = false;
  let shutdownDelivered = false;
  let markerWritten = false;

  const ensureCleanExitMarker = (): void => {
    if (markerWritten) return;
    markerWritten = true;
    writeCleanExitMarker("omp", pid, procStartTime);
  };

  const cleanup = (forceUnclean = false, inExitHandler = false): void => {
    if (cleanedUp) return;
    cleanedUp = true;
    const effectiveCode =
      lastExitCode ?? (typeof process.exitCode === "number" ? process.exitCode : 0);
    const clean =
      !forceUnclean &&
      fatalSignal === null &&
      !fatalError &&
      effectiveCode === 0;
    shutdownClean = clean;
    if (clean && inExitHandler) {
      ensureCleanExitMarker();
      shutdownDelivered = true;
    } else if (clean) {
      emitAgentEvent(
        { type: "shutdown", cli: "omp", pid, clean: true },
        {
          onDelivered: () => {
            shutdownDelivered = true;
          },
          onFailure: () => {
            ensureCleanExitMarker();
          },
        },
      );
    } else {
      emitAgentEvent({ type: "shutdown", cli: "omp", pid, clean: false });
    }
    if (ipcServer) {
      try {
        ipcServer.close();
      } catch {
        // ignore
      }
      ipcServer = null;
    }
    removeSocket(ipcSocket);
    removeDescriptor(pid);
  };

  startIpcServer();

  pi.on("session_start", (_event, ctx) => {
    lastCtx = ctx;
    state = "idle";
    publishDescriptor();
    emitRegistered();
  });

  pi.on("session_switch", (_event, ctx) => {
    lastCtx = ctx;
    publishDescriptor();
    emitRegistered();
  });

  pi.on("input", (event, ctx) => {
    lastCtx = ctx;
    const source = event.source === "interactive" ? "keyboard" : undefined;
    if (state === "waiting") {
      state = "idle";
      publishDescriptor();
    }
    if (source) {
      emitAgentEvent({ type: "turn_started", cli: "omp", pid, source });
    }
  });

  pi.on("turn_start", (_event, ctx) => {
    lastCtx = ctx;
    state = "working";
    publishDescriptor();
    emitAgentEvent({ type: "turn_started", cli: "omp", pid, source: undefined });
  });

  pi.on("agent_start", (_event, ctx) => {
    lastCtx = ctx;
    state = "working";
    publishDescriptor();
  });

  pi.on("tool_call", (event, ctx) => {
    if (event.toolName !== "ask") return;
    lastCtx = ctx;
    state = "waiting";
    publishDescriptor();
    emitAgentEvent({
      type: "needs_input",
      cli: "omp",
      pid,
      question: buildPendingQuestion(event),
    });
  });

  pi.on("tool_result", (event, ctx) => {
    if (event.toolName !== "ask") return;
    lastCtx = ctx;
    state = "working";
    publishDescriptor();
    const extractText = (value: unknown): string | undefined => {
      if (typeof value === "string") {
        const trimmed = value.replace(/\s+/g, " ").trim();
        return trimmed ? trimmed.slice(0, 500) : undefined;
      }
      if (Array.isArray(value)) {
        const parts = value
          .map((item) => {
            if (typeof item === "string") return item;
            if (item && typeof item === "object" && "text" in item) {
              const t = (item as Record<string, unknown>).text;
              return typeof t === "string" ? t : "";
            }
            return "";
          })
          .map((s) => s.replace(/\s+/g, " ").trim())
          .filter(Boolean);
        return parts.length > 0 ? parts.join("; ").slice(0, 500) : undefined;
      }
      if (value && typeof value === "object") {
        const rec = value as Record<string, unknown>;
        for (const key of ["answer", "answers", "output", "content", "text"]) {
          const found = extractText(rec[key]);
          if (found) return found;
        }
      }
      return undefined;
    };
    const ev = event as Record<string, unknown>;
    const answer = extractText(ev.content) ?? extractText(ev.result) ?? extractText(ev.details);
    emitAgentEvent(
      answer
        ? { type: "question_answered", cli: "omp", pid, answer }
        : { type: "question_answered", cli: "omp", pid },
    );
  });

  pi.on("agent_end", (event, ctx) => {
    if (event.willContinue) return;
    lastCtx = ctx;
    state = "idle";
    publishDescriptor();
    emitAgentEvent({
      type: "turn_completed",
      cli: "omp",
      pid,
      kitty_focused: undefined,
      error: typeof event.error === "string" ? event.error : undefined,
      canceled: Boolean(event.canceled),
      session_id: ctx?.sessionManager?.getSessionId?.(),
    });
  });

  pi.on("session_shutdown", () => {
    cleanup(false, false);
  });

  const onSigterm = (): void => {
    fatalSignal = "SIGTERM";
    cleanup(true, false);
    if (process.listenerCount("SIGTERM") <= 1) {
      process.removeListener("SIGTERM", onSigterm);
      process.kill(process.pid, "SIGTERM");
    }
  };

  const onSighup = (): void => {
    fatalSignal = "SIGHUP";
    cleanup(true, false);
    if (process.listenerCount("SIGHUP") <= 1) {
      process.removeListener("SIGHUP", onSighup);
      process.kill(process.pid, "SIGHUP");
    }
  };

  const onUncaughtException = (err: unknown): void => {
    fatalError = true;
    cleanup(true, false);
    if (process.listenerCount("uncaughtException") <= 1) {
      process.removeListener("uncaughtException", onUncaughtException);
      throw err;
    }
  };

  const onUnhandledRejection = (): void => {
    fatalError = true;
  };

  process.on("SIGTERM", onSigterm);
  process.on("SIGHUP", onSighup);
  process.on("uncaughtException", onUncaughtException);
  process.on("unhandledRejection", onUnhandledRejection);

  process.on("exit", (code) => {
    lastExitCode = code;
    if (!cleanedUp) {
      cleanup(false, true);
    } else if (shutdownClean && !shutdownDelivered) {
      ensureCleanExitMarker();
    }
  });
}

export default function hypersessionBridgeExtension(pi: ExtensionAPI): void {
  // Ignore in-process subagent sessions and --no-session invocations that share our PID.
  if (process.argv.includes("--no-session") || rootSessionRegistered) return;
  rootSessionRegistered = true;
  registerHypersessionBridge(pi);
}
