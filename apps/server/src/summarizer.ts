import type { AttentionReason, WorkerSummary } from "@hypersession/shared";

export interface SummarizeTurnInput {
  workerName: string;
  reason: AttentionReason;
  recentMessages: Array<{ role: "user" | "assistant" | "system"; text: string }>;
  pendingQuestionText?: string | null;
  errorMessage?: string | null;
}

export interface SummarizerConfig {
  apiUrl?: string;
  apiKey: string | null;
  model: string;
  fetchImpl?: typeof fetch;
}

function compactText(text: string, maxLen = 220): string {
  const cleaned = text.replace(/\s+/g, " ").trim();
  if (cleaned.length <= maxLen) return cleaned;
  return `${cleaned.slice(0, maxLen - 1)}…`;
}

export function deterministicFallbackSummary(input: SummarizeTurnInput): WorkerSummary {
  const updatedAt = new Date().toISOString();
  if (input.reason === "failed") {
    const err = compactText(input.errorMessage || "Turn failed with an error.");
    return {
      status: "failed",
      summary: `${input.workerName} failed: ${err}`,
      needsFromUser: "Check the error and decide whether to retry, adjust instructions, or cancel.",
      updatedAt,
    };
  }
  if (input.reason === "needs_input") {
    const q = compactText(
      input.pendingQuestionText ||
        input.recentMessages.at(-1)?.text ||
        "Worker needs clarification to proceed.",
    );
    return {
      status: "needs_input",
      summary: q,
      needsFromUser: q,
      updatedAt,
    };
  }
  const lastAssistant = [...input.recentMessages]
    .reverse()
    .find((m) => m.role === "assistant" && m.text.trim());
  const text = lastAssistant
    ? compactText(lastAssistant.text)
    : `${input.workerName} completed its turn.`;
  const looksLikeQuestion = text.endsWith("?");
  return {
    status: "completed",
    summary: text,
    needsFromUser: looksLikeQuestion ? text : "Review result or give next instruction.",
    updatedAt,
  };
}

export class TurnSummarizer {
  private readonly fetchImpl: typeof fetch;

  constructor(private readonly config: SummarizerConfig) {
    this.fetchImpl = config.fetchImpl ?? fetch;
  }

  async summarize(input: SummarizeTurnInput): Promise<WorkerSummary> {
    if (!this.config.apiKey) {
      return deterministicFallbackSummary(input);
    }

    const transcript = input.recentMessages
      .slice(-6)
      .map((m) => `${m.role.toUpperCase()}: ${compactText(m.text, 600)}`)
      .join("\n");

    const userContent = [
      `Worker: ${input.workerName}`,
      `Event reason: ${input.reason}`,
      input.pendingQuestionText ? `Pending structured question: ${input.pendingQuestionText}` : null,
      input.errorMessage ? `Error: ${input.errorMessage}` : null,
      transcript ? `Recent exchange:\n${transcript}` : null,
    ]
      .filter(Boolean)
      .join("\n\n");

    try {
      const endpoint = this.config.apiUrl || "https://api.openai.com/v1/chat/completions";
      const response = await this.fetchImpl(endpoint, {
        method: "POST",
        headers: {
          Authorization: `Bearer ${this.config.apiKey}`,
          "Content-Type": "application/json",
        },
        body: JSON.stringify({
          model: this.config.model,
          temperature: 0.1,
          response_format: {
            type: "json_schema",
            json_schema: {
              name: "worker_turn_summary",
              strict: true,
              schema: {
                type: "object",
                additionalProperties: false,
                properties: {
                  status: {
                    type: "string",
                    enum: ["completed", "needs_input", "failed"],
                  },
                  summary: {
                    type: "string",
                    description: "1 ultra-short sentence (max 15 words) of what the Worker did or hit.",
                  },
                  needs_from_user: {
                    type: ["string", "null"],
                    description:
                      "Ultra-short phrase (max 10 words) of what the user must decide/answer, or null if informational.",
                  },
                },
                required: ["status", "summary", "needs_from_user"],
              },
            },
          },
          messages: [
            {
              role: "system",
              content:
                "You summarize coding-agent Worker turns for a voice Orchestrator. Use the fewest words possible—fragments fine, no filler, concrete facts only. Match the user's language when clear. Never invent file paths or results.",
            },
            {
              role: "user",
              content: userContent,
            },
          ],
        }),
      });

      if (!response.ok) {
        return deterministicFallbackSummary(input);
      }

      const data = (await response.json()) as {
        choices?: Array<{ message?: { content?: string } }>;
      };
      const raw = data.choices?.[0]?.message?.content;
      if (!raw) return deterministicFallbackSummary(input);

      const parsed = JSON.parse(raw) as {
        status?: AttentionReason;
        summary?: string;
        needs_from_user?: string | null;
      };
      if (!parsed.summary) return deterministicFallbackSummary(input);

      return {
        status: parsed.status ?? input.reason,
        summary: compactText(parsed.summary, 320),
        needsFromUser: parsed.needs_from_user ? compactText(parsed.needs_from_user, 220) : null,
        updatedAt: new Date().toISOString(),
      };
    } catch {
      return deterministicFallbackSummary(input);
    }
  }
}
