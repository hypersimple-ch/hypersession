import fs from "node:fs";
import path from "node:path";
import { Database } from "bun:sqlite";
import type {
  AttentionItem,
  AttentionReason,
  FocusState,
  OrchestratorMessage,
  OrchestratorMessageRole,
  PendingQuestion,
  VoiceProvider,
  Worker,
  WorkerStatus,
} from "@hypersession/shared";

interface WorkerRow {
  id: string;
  paseo_agent_id: string;
  workspace_id: string | null;
  name: string;
  repo_path: string;
  worktree_path: string | null;
  branch_name: string | null;
  provider: string;
  status: WorkerStatus;
  last_summary: string | null;
  needs_from_user: string | null;
  pending_question_json: string | null;
  last_cursor: string | null;
  created_at: string;
  updated_at: string;
}

interface AttentionRow {
  id: string;
  worker_id: string;
  worker_name: string;
  reason: AttentionReason;
  summary: string;
  needs_from_user: string | null;
  created_at: string;
  updated_at: string;
}

interface OrchestratorMessageRow {
  id: string;
  role: OrchestratorMessageRole;
  text: string;
  tool_name: string | null;
  tool_ok: number | null;
  provider: VoiceProvider | null;
  created_at: string;
  updated_at: string;
}

export interface UpsertWorkerInput {
  id?: string;
  paseoAgentId: string;
  workspaceId?: string | null;
  name: string;
  repoPath: string;
  worktreePath?: string | null;
  branchName?: string | null;
  provider: string;
  status?: WorkerStatus;
  lastSummary?: string | null;
  needsFromUser?: string | null;
  pendingQuestion?: PendingQuestion | null;
  lastCursor?: string | null;
}

export interface WorkerEventInput {
  workerId: string;
  eventType: string;
  payload: unknown;
}

function nowIso(): string {
  return new Date().toISOString();
}

function rowToWorker(row: WorkerRow): Worker {
  let pendingQuestion: PendingQuestion | null = null;
  if (row.pending_question_json) {
    try {
      pendingQuestion = JSON.parse(row.pending_question_json) as PendingQuestion;
    } catch {
      pendingQuestion = null;
    }
  }
  return {
    id: row.id,
    paseoAgentId: row.paseo_agent_id,
    workspaceId: row.workspace_id,
    name: row.name,
    repoPath: row.repo_path,
    worktreePath: row.worktree_path,
    branchName: row.branch_name,
    provider: row.provider,
    status: row.status,
    lastSummary: row.last_summary,
    needsFromUser: row.needs_from_user,
    pendingQuestion,
    lastCursor: row.last_cursor,
    createdAt: row.created_at,
    updatedAt: row.updated_at,
  };
}

function rowToAttention(row: AttentionRow): AttentionItem {
  return {
    id: row.id,
    workerId: row.worker_id,
    workerName: row.worker_name,
    reason: row.reason,
    summary: row.summary,
    needsFromUser: row.needs_from_user,
    createdAt: row.created_at,
    updatedAt: row.updated_at,
  };
}

function rowToOrchestratorMessage(row: OrchestratorMessageRow): OrchestratorMessage {
  return {
    id: row.id,
    role: row.role,
    text: row.text,
    toolName: row.tool_name,
    toolOk: row.tool_ok === null ? null : row.tool_ok === 1,
    provider: row.provider,
    createdAt: row.created_at,
    updatedAt: row.updated_at,
  };
}

export class HypersessionDb {
  readonly sqlite: Database;

  constructor(dbPath: string) {
    if (dbPath !== ":memory:") {
      fs.mkdirSync(path.dirname(dbPath), { recursive: true });
    }
    this.sqlite = new Database(dbPath, { create: true });
    this.sqlite.run("PRAGMA journal_mode = WAL;");
    this.sqlite.run("PRAGMA foreign_keys = ON;");
    this.migrate();
  }

  private migrate(): void {
    this.sqlite.run(`
      CREATE TABLE IF NOT EXISTS hypersessions (
        id TEXT PRIMARY KEY,
        focused_worker_id TEXT,
        focus_updated_at TEXT,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL
      );

      CREATE TABLE IF NOT EXISTS workers (
        id TEXT PRIMARY KEY,
        paseo_agent_id TEXT NOT NULL UNIQUE,
        workspace_id TEXT,
        name TEXT NOT NULL,
        repo_path TEXT NOT NULL,
        worktree_path TEXT,
        branch_name TEXT,
        provider TEXT NOT NULL,
        status TEXT NOT NULL DEFAULT 'idle',
        last_summary TEXT,
        needs_from_user TEXT,
        pending_question_json TEXT,
        last_cursor TEXT,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL
      );

      CREATE TABLE IF NOT EXISTS attention_queue (
        id TEXT PRIMARY KEY,
        worker_id TEXT NOT NULL UNIQUE,
        worker_name TEXT NOT NULL,
        reason TEXT NOT NULL,
        summary TEXT NOT NULL,
        needs_from_user TEXT,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        FOREIGN KEY (worker_id) REFERENCES workers(id) ON DELETE CASCADE
      );

      CREATE TABLE IF NOT EXISTS worker_events (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        worker_id TEXT NOT NULL,
        event_type TEXT NOT NULL,
        payload_json TEXT NOT NULL,
        created_at TEXT NOT NULL,
        FOREIGN KEY (worker_id) REFERENCES workers(id) ON DELETE CASCADE
      );

      CREATE INDEX IF NOT EXISTS idx_worker_events_worker_id
        ON worker_events(worker_id, id DESC);

      CREATE TABLE IF NOT EXISTS orchestrator_messages (
        id TEXT PRIMARY KEY,
        role TEXT NOT NULL,
        text TEXT NOT NULL,
        tool_name TEXT,
        tool_ok INTEGER,
        provider TEXT,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL
      );

      CREATE INDEX IF NOT EXISTS idx_orchestrator_messages_created_at
        ON orchestrator_messages(created_at ASC);
    `);

    const existing = this.sqlite
      .query<{ id: string }, []>("SELECT id FROM hypersessions LIMIT 1")
      .get();
    if (!existing) {
      const ts = nowIso();
      this.sqlite
        .query(
          "INSERT INTO hypersessions (id, focused_worker_id, focus_updated_at, created_at, updated_at) VALUES (?, NULL, NULL, ?, ?)",
        )
        .run("default", ts, ts);
    }
  }

  close(): void {
    this.sqlite.close();
  }

  getHypersessionId(): string {
    const row = this.sqlite
      .query<{ id: string }, []>("SELECT id FROM hypersessions LIMIT 1")
      .get();
    return row?.id ?? "default";
  }

  getFocus(): FocusState {
    const row = this.sqlite
      .query<{ focused_worker_id: string | null; focus_updated_at: string | null }, []>(
        "SELECT focused_worker_id, focus_updated_at FROM hypersessions LIMIT 1",
      )
      .get();
    return {
      workerId: row?.focused_worker_id ?? null,
      updatedAt: row?.focus_updated_at ?? null,
    };
  }

  setFocus(workerId: string | null): FocusState {
    const ts = nowIso();
    const id = this.getHypersessionId();
    this.sqlite
      .query(
        "UPDATE hypersessions SET focused_worker_id = ?, focus_updated_at = ?, updated_at = ? WHERE id = ?",
      )
      .run(workerId, ts, ts, id);
    return { workerId, updatedAt: ts };
  }

  listWorkers(includeArchived = false): Worker[] {
    const sql = includeArchived
      ? "SELECT * FROM workers ORDER BY updated_at DESC"
      : "SELECT * FROM workers WHERE status != 'archived' ORDER BY updated_at DESC";
    return this.sqlite.query<WorkerRow, []>(sql).all().map(rowToWorker);
  }

  getWorker(id: string): Worker | null {
    const row = this.sqlite
      .query<WorkerRow, [string]>("SELECT * FROM workers WHERE id = ?")
      .get(id);
    return row ? rowToWorker(row) : null;
  }

  getWorkerByPaseoAgentId(paseoAgentId: string): Worker | null {
    const row = this.sqlite
      .query<WorkerRow, [string]>("SELECT * FROM workers WHERE paseo_agent_id = ?")
      .get(paseoAgentId);
    return row ? rowToWorker(row) : null;
  }

  findWorkerByNameOrId(query: string): Worker | null {
    const exact = this.getWorker(query) ?? this.getWorkerByPaseoAgentId(query);
    if (exact) return exact;
    const normalized = query.trim().toLowerCase();
    const workers = this.listWorkers(false);
    return (
      workers.find((w) => w.name.toLowerCase() === normalized) ??
      workers.find((w) => w.name.toLowerCase().includes(normalized)) ??
      null
    );
  }

  upsertWorker(input: UpsertWorkerInput): Worker {
    const existing = this.getWorkerByPaseoAgentId(input.paseoAgentId);
    const ts = nowIso();
    if (existing) {
      const pendingJson =
        input.pendingQuestion === undefined
          ? existing.pendingQuestion
            ? JSON.stringify(existing.pendingQuestion)
            : null
          : input.pendingQuestion
            ? JSON.stringify(input.pendingQuestion)
            : null;
      this.sqlite
        .query(
          `UPDATE workers SET
            workspace_id = ?,
            name = ?,
            repo_path = ?,
            worktree_path = ?,
            branch_name = ?,
            provider = ?,
            status = ?,
            last_summary = ?,
            needs_from_user = ?,
            pending_question_json = ?,
            last_cursor = ?,
            updated_at = ?
          WHERE id = ?`,
        )
        .run(
          input.workspaceId !== undefined ? input.workspaceId : existing.workspaceId,
          input.name || existing.name,
          input.repoPath || existing.repoPath,
          input.worktreePath !== undefined ? input.worktreePath : existing.worktreePath,
          input.branchName !== undefined ? input.branchName : existing.branchName,
          input.provider || existing.provider,
          input.status ?? existing.status,
          input.lastSummary !== undefined ? input.lastSummary : existing.lastSummary,
          input.needsFromUser !== undefined ? input.needsFromUser : existing.needsFromUser,
          pendingJson,
          input.lastCursor !== undefined ? input.lastCursor : existing.lastCursor,
          ts,
          existing.id,
        );
      return this.getWorker(existing.id)!;
    }

    const id = input.id ?? crypto.randomUUID();
    this.sqlite
      .query(
        `INSERT INTO workers (
          id, paseo_agent_id, workspace_id, name, repo_path, worktree_path,
          branch_name, provider, status, last_summary, needs_from_user,
          pending_question_json, last_cursor, created_at, updated_at
        ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`,
      )
      .run(
        id,
        input.paseoAgentId,
        input.workspaceId ?? null,
        input.name,
        input.repoPath,
        input.worktreePath ?? null,
        input.branchName ?? null,
        input.provider,
        input.status ?? "idle",
        input.lastSummary ?? null,
        input.needsFromUser ?? null,
        input.pendingQuestion ? JSON.stringify(input.pendingQuestion) : null,
        input.lastCursor ?? null,
        ts,
        ts,
      );
    return this.getWorker(id)!;
  }

  updateWorkerPatch(
    id: string,
    patch: Partial<{
      name: string;
      status: WorkerStatus;
      lastSummary: string | null;
      needsFromUser: string | null;
      pendingQuestion: PendingQuestion | null;
      lastCursor: string | null;
      workspaceId: string | null;
      worktreePath: string | null;
      branchName: string | null;
    }>,
  ): Worker | null {
    const existing = this.getWorker(id);
    if (!existing) return null;
    const ts = nowIso();
    const pendingJson =
      patch.pendingQuestion === undefined
        ? existing.pendingQuestion
          ? JSON.stringify(existing.pendingQuestion)
          : null
        : patch.pendingQuestion
          ? JSON.stringify(patch.pendingQuestion)
          : null;

    this.sqlite
      .query(
        `UPDATE workers SET
          name = ?,
          status = ?,
          last_summary = ?,
          needs_from_user = ?,
          pending_question_json = ?,
          last_cursor = ?,
          workspace_id = ?,
          worktree_path = ?,
          branch_name = ?,
          updated_at = ?
        WHERE id = ?`,
      )
      .run(
        patch.name ?? existing.name,
        patch.status ?? existing.status,
        patch.lastSummary !== undefined ? patch.lastSummary : existing.lastSummary,
        patch.needsFromUser !== undefined ? patch.needsFromUser : existing.needsFromUser,
        pendingJson,
        patch.lastCursor !== undefined ? patch.lastCursor : existing.lastCursor,
        patch.workspaceId !== undefined ? patch.workspaceId : existing.workspaceId,
        patch.worktreePath !== undefined ? patch.worktreePath : existing.worktreePath,
        patch.branchName !== undefined ? patch.branchName : existing.branchName,
        ts,
        id,
      );
    return this.getWorker(id);
  }

  listAttentionQueue(): AttentionItem[] {
    return this.sqlite
      .query<AttentionRow, []>(
        `SELECT * FROM attention_queue
         ORDER BY
           CASE reason
             WHEN 'needs_input' THEN 0
             WHEN 'failed' THEN 1
             ELSE 2
           END ASC,
           created_at ASC`,
      )
      .all()
      .map(rowToAttention);
  }

  upsertAttention(input: {
    workerId: string;
    workerName: string;
    reason: AttentionReason;
    summary: string;
    needsFromUser: string | null;
  }): AttentionItem {
    const ts = nowIso();
    const existing = this.sqlite
      .query<AttentionRow, [string]>(
        "SELECT * FROM attention_queue WHERE worker_id = ?",
      )
      .get(input.workerId);
    if (existing) {
      this.sqlite
        .query(
          `UPDATE attention_queue
           SET worker_name = ?, reason = ?, summary = ?, needs_from_user = ?, updated_at = ?
           WHERE worker_id = ?`,
        )
        .run(
          input.workerName,
          input.reason,
          input.summary,
          input.needsFromUser,
          ts,
          input.workerId,
        );
      return rowToAttention(
        this.sqlite
          .query<AttentionRow, [string]>(
            "SELECT * FROM attention_queue WHERE worker_id = ?",
          )
          .get(input.workerId)!,
      );
    }

    const id = crypto.randomUUID();
    this.sqlite
      .query(
        `INSERT INTO attention_queue
          (id, worker_id, worker_name, reason, summary, needs_from_user, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)`,
      )
      .run(
        id,
        input.workerId,
        input.workerName,
        input.reason,
        input.summary,
        input.needsFromUser,
        ts,
        ts,
      );
    return rowToAttention(
      this.sqlite
        .query<AttentionRow, [string]>("SELECT * FROM attention_queue WHERE id = ?")
        .get(id)!,
    );
  }

  removeAttentionForWorker(workerId: string): boolean {
    const result = this.sqlite
      .query("DELETE FROM attention_queue WHERE worker_id = ?")
      .run(workerId);
    return result.changes > 0;
  }

  recordEvent(input: WorkerEventInput): void {
    this.sqlite
      .query(
        "INSERT INTO worker_events (worker_id, event_type, payload_json, created_at) VALUES (?, ?, ?, ?)",
      )
      .run(input.workerId, input.eventType, JSON.stringify(input.payload), nowIso());
  }

  getRecentEvents(workerId: string, limit = 30): Array<{ eventType: string; payload: unknown; createdAt: string }> {
    const rows = this.sqlite
      .query<{ event_type: string; payload_json: string; created_at: string }, [string, number]>(
        "SELECT event_type, payload_json, created_at FROM worker_events WHERE worker_id = ? ORDER BY id DESC LIMIT ?",
      )
      .all(workerId, limit);
    return rows.reverse().map((row) => ({
      eventType: row.event_type,
      payload: JSON.parse(row.payload_json) as unknown,
      createdAt: row.created_at,
    }));
  }

  listConversationMessages(limit = 200): OrchestratorMessage[] {
    const rows = this.sqlite
      .query<OrchestratorMessageRow, [number]>(
        `SELECT * FROM (
           SELECT *, rowid AS _rowid FROM orchestrator_messages
           ORDER BY created_at DESC, rowid DESC
           LIMIT ?
         ) ORDER BY created_at ASC, _rowid ASC`,
      )
      .all(limit);
    return rows.map(rowToOrchestratorMessage);
  }

  upsertConversationMessage(input: {
    id: string;
    role: OrchestratorMessageRole;
    text: string;
    toolName?: string | null;
    toolOk?: boolean | null;
    provider?: VoiceProvider | null;
    createdAt?: string;
    updatedAt?: string;
  }): OrchestratorMessage {
    const ts = nowIso();
    const createdAt = input.createdAt || ts;
    const updatedAt = input.updatedAt || ts;
    const toolOkInt =
      input.toolOk === undefined || input.toolOk === null ? null : input.toolOk ? 1 : 0;

    this.sqlite
      .query(
        `INSERT INTO orchestrator_messages
          (id, role, text, tool_name, tool_ok, provider, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(id) DO UPDATE SET
           role = excluded.role,
           text = excluded.text,
           tool_name = excluded.tool_name,
           tool_ok = excluded.tool_ok,
           provider = excluded.provider,
           updated_at = excluded.updated_at`,
      )
      .run(
        input.id,
        input.role,
        input.text,
        input.toolName ?? null,
        toolOkInt,
        input.provider ?? null,
        createdAt,
        updatedAt,
      );

    const row = this.sqlite
      .query<OrchestratorMessageRow, [string]>(
        "SELECT * FROM orchestrator_messages WHERE id = ?",
      )
      .get(input.id)!;
    return rowToOrchestratorMessage(row);
  }

  clearConversationMessages(): void {
    this.sqlite.run("DELETE FROM orchestrator_messages");
  }
}
