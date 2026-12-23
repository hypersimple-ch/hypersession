import type {
  AttentionItem,
  AttentionReason,
  TurnBoundaryDecision,
} from "@hypersession/shared";
import type { HypersessionDb } from "./db.ts";

export interface EnqueueAttentionInput {
  workerId: string;
  workerName: string;
  reason: AttentionReason;
  summary: string;
  needsFromUser: string | null;
}

export class AttentionQueueService {
  constructor(private readonly db: HypersessionDb) {}

  list(): AttentionItem[] {
    return this.db.listAttentionQueue();
  }

  enqueue(input: EnqueueAttentionInput): AttentionItem {
    return this.db.upsertAttention(input);
  }

  acknowledge(workerId: string): boolean {
    return this.db.removeAttentionForWorker(workerId);
  }

  /**
   * Drains or evaluates pending Worker updates at a Turn Boundary (ADR-0003):
   * - 0 waiting: nothing to announce.
   * - 1 waiting: auto-Focus that Worker and dequeue it.
   * - >1 waiting: keep Focus unchanged and return a Briefing of every waiting Worker
   *   so the user chooses which Worker to focus next.
   */
  evaluateTurnBoundary(): TurnBoundaryDecision {
    const items = this.db.listAttentionQueue();
    if (items.length === 0) {
      return { kind: "none" };
    }
    if (items.length === 1) {
      const item = items[0]!;
      this.db.setFocus(item.workerId);
      this.db.removeAttentionForWorker(item.workerId);
      return { kind: "auto_focus", item };
    }
    return { kind: "briefing", items };
  }
}
