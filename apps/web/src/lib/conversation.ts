import type { OrchestratorMessage, TurnBoundaryDecision } from "@hypersession/shared";

/**
 * Merges server-persisted conversation messages with live in-flight messages.
 * Live streaming entries overlay persisted entries with the same ID without duplicating.
 */
export function mergeConversationMessages(
  persisted: readonly OrchestratorMessage[],
  live: readonly OrchestratorMessage[],
): OrchestratorMessage[] {
  if (live.length === 0) return [...persisted];
  if (persisted.length === 0) return [...live];

  const byId = new Map<string, { msg: OrchestratorMessage; order: number }>();
  let order = 0;

  for (const msg of persisted) {
    byId.set(msg.id, { msg, order: order++ });
  }

  for (const msg of live) {
    const existing = byId.get(msg.id);
    if (!existing) {
      byId.set(msg.id, { msg, order: order++ });
      continue;
    }
    const preferLive =
      Boolean(msg.streaming) ||
      !existing.msg.updatedAt ||
      msg.updatedAt >= existing.msg.updatedAt;
    if (preferLive) {
      byId.set(msg.id, {
        msg: {
          ...existing.msg,
          ...msg,
          createdAt: existing.msg.createdAt || msg.createdAt,
        },
        order: existing.order,
      });
    }
  }

  return Array.from(byId.values())
    .sort((a, b) => {
      if (a.msg.createdAt !== b.msg.createdAt) {
        return a.msg.createdAt < b.msg.createdAt ? -1 : 1;
      }
      return a.order - b.order;
    })
    .map((entry) => entry.msg);
}

function truncateText(value: string, maxLen: number): string {
  const normalized = value.replace(/\s+/g, " ").trim();
  if (normalized.length <= maxLen) return normalized;
  return `${normalized.slice(0, maxLen - 1)}…`;
}

export function formatToolCallSummary(
  name: string,
  argumentsJson: string,
  error?: string,
): string {
  let args: Record<string, unknown> = {};
  try {
    const parsed = JSON.parse(argumentsJson) as unknown;
    if (parsed && typeof parsed === "object" && !Array.isArray(parsed)) {
      args = parsed as Record<string, unknown>;
    }
  } catch {
    // Keep empty args on malformed JSON.
  }

  let detail = "";
  switch (name) {
    case "create_worker": {
      const workerName = typeof args.name === "string" ? args.name : "";
      const project = typeof args.project === "string" ? args.project : "";
      detail = [workerName, project ? `in ${project}` : ""].filter(Boolean).join(" ");
      break;
    }
    case "dispatch_to_worker": {
      const worker = typeof args.worker === "string" ? args.worker : "focused worker";
      const message = typeof args.message === "string" ? truncateText(args.message, 84) : "";
      detail = message ? `${worker}: ${message}` : worker;
      break;
    }
    case "switch_focus":
    case "cancel_worker":
    case "archive_worker":
    case "read_worker_context":
    case "get_worker_diff": {
      detail = typeof args.worker === "string" ? args.worker : "";
      break;
    }
    case "answer_worker_question": {
      const worker = typeof args.worker === "string" ? args.worker : "focused worker";
      const answer = typeof args.answer === "string" ? truncateText(args.answer, 72) : "";
      detail = answer ? `${worker}: ${answer}` : worker;
      break;
    }
    default: {
      const keys = Object.keys(args);
      if (keys.length > 0) {
        detail = truncateText(
          keys.map((k) => `${k}=${String(args[k])}`).join(", "),
          96,
        );
      }
      break;
    }
  }

  if (error) {
    const cleanErr = truncateText(error, 100);
    return detail ? `${detail} — ${cleanErr}` : cleanErr;
  }
  return detail || name;
}

export function formatTurnBoundaryLabel(decision: TurnBoundaryDecision): string | null {
  if (decision.kind === "none") return null;
  if (decision.kind === "auto_focus") {
    return `Auto-focus → ${decision.item.workerName} (${decision.item.reason})`;
  }
  const names = decision.items.map((item) => item.workerName).join(", ");
  return `Briefing (${decision.items.length}): ${names}`;
}

export function formatMessageTime(iso: string): string {
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return "";
  return date.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
}
