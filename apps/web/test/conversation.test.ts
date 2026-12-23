import { describe, expect, test } from "bun:test";
import type { OrchestratorMessage } from "@hypersession/shared";
import {
  formatToolCallSummary,
  formatTurnBoundaryLabel,
  mergeConversationMessages,
} from "../src/lib/conversation.ts";

describe("Orchestrator conversation helpers", () => {
  test("merges persisted and live messages without duplication while preserving chronological order", () => {
    const persisted: OrchestratorMessage[] = [
      {
        id: "m1",
        role: "user",
        text: "Peux-tu lancer un worker ?",
        createdAt: "2026-12-24T10:00:00.000Z",
        updatedAt: "2026-12-24T10:00:00.000Z",
      },
      {
        id: "m2",
        role: "assistant",
        text: "D'accord",
        createdAt: "2026-12-24T10:00:02.000Z",
        updatedAt: "2026-12-24T10:00:02.000Z",
      },
    ];

    const live: OrchestratorMessage[] = [
      {
        id: "m2",
        role: "assistant",
        text: "D'accord, je démarre un worker sur hypersession.",
        streaming: true,
        createdAt: "2026-12-24T10:00:02.500Z",
        updatedAt: "2026-12-24T10:00:03.000Z",
      },
      {
        id: "m3",
        role: "tool",
        toolName: "create_worker",
        toolOk: true,
        text: "UI in hypersession",
        createdAt: "2026-12-24T10:00:04.000Z",
        updatedAt: "2026-12-24T10:00:04.000Z",
      },
    ];

    const merged = mergeConversationMessages(persisted, live);
    expect(merged.map((m) => m.id)).toEqual(["m1", "m2", "m3"]);
    expect(merged[1]!.text).toBe("D'accord, je démarre un worker sur hypersession.");
    expect(merged[1]!.createdAt).toBe("2026-12-24T10:00:02.000Z");
    expect(merged[1]!.streaming).toBe(true);
  });

  test("formats tool calls and turn boundary labels concisely", () => {
    expect(
      formatToolCallSummary(
        "dispatch_to_worker",
        JSON.stringify({ worker: "UI", message: "Switch palette to Paseo dark tokens" }),
      ),
    ).toBe("UI: Switch palette to Paseo dark tokens");

    expect(
      formatToolCallSummary("switch_focus", JSON.stringify({ worker: "Auth" }), "Worker not found"),
    ).toBe("Auth — Worker not found");

    expect(
      formatTurnBoundaryLabel({
        kind: "auto_focus",
        item: {
          id: "a1",
          workerId: "w1",
          workerName: "Auth",
          reason: "completed",
          summary: "Done",
          needsFromUser: null,
          createdAt: "2026-12-24T10:00:00.000Z",
          updatedAt: "2026-12-24T10:00:00.000Z",
        },
      }),
    ).toBe("Auto-focus → Auth (completed)");
  });
});
