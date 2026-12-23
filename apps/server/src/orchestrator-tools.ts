import {
  buildTurnBoundaryPrompt,
  type ConfiguredProject,
  type DispatchMode,
  type OrchestratorToolDefinition,
  type Worker,
} from "@hypersession/shared";
import type { AttentionQueueService } from "./attention-queue.ts";
import type { HypersessionDb } from "./db.ts";
import type { WorkerBackend } from "./paseo-sidecar.ts";
import { resolveProject } from "./projects.ts";

export const ORCHESTRATOR_TOOLS: OrchestratorToolDefinition[] = [
  {
    type: "function",
    name: "list_workers",
    description:
      "List all active Workers with their status, branch, Focus state, compact summary, and what they need from the user.",
    parameters: {
      type: "object",
      properties: {
        includeArchived: { type: "boolean" },
      },
    },
  },
  {
    type: "function",
    name: "list_projects",
    description:
      "List configured local git repositories available for spawning new Workers.",
    parameters: {
      type: "object",
      properties: {},
    },
  },
  {
    type: "function",
    name: "list_models",
    description:
      "List available coding-agent models from Paseo (filterable by query such as 'claude', 'sonnet', 'opus', 'gemini', 'gpt'). Use this to check or suggest models when creating a Worker.",
    parameters: {
      type: "object",
      properties: {
        query: {
          type: "string",
          description: "Optional search filter on model name or ID (e.g. 'claude', 'gemini', 'gpt').",
        },
        provider: {
          type: "string",
          description: "Optional Paseo provider name (defaults to configured provider).",
        },
      },
    },
  },
  {
    type: "function",
    name: "create_worker",
    description:
      "Spawn a new coding Worker on a configured project (auto-creates an isolated git worktree when another Worker already uses the same repo) and optionally switch Focus to it. Ask the user which model to use first unless they already specified one.",
    parameters: {
      type: "object",
      properties: {
        name: {
          type: "string",
          description:
            "Optional short human-readable task name for this Worker (e.g. 'Button polish'). Omit to let omp/Paseo auto-name the session.",
        },
        project: {
          type: "string",
          description: "Repository name or absolute path (fuzzy matched against configured projects).",
        },
        model: {
          type: "string",
          description:
            "Model ID or name to use for this Worker (e.g. 'codingpass-openai/claude-sonnet-5-6' or 'Claude Sonnet 5.6').",
        },
        provider: {
          type: "string",
          description: "Optional Paseo agent provider (defaults to configured provider, e.g. 'omp').",
        },
        prompt: {
          type: "string",
          description: "Initial task directive to send to the Worker immediately.",
        },
        useWorktree: {
          type: "boolean",
          description: "Force creating a fresh git worktree (defaults to automatic when repo is shared).",
        },
        branchName: {
          type: "string",
          description: "Optional git branch name when creating a worktree.",
        },
        focus: {
          type: "boolean",
          description: "Whether to immediately switch UI Focus to the new Worker (default true).",
        },
      },
      required: ["project"],
    },
  },
  {
    type: "function",
    name: "dispatch_to_worker",
    description:
      "Autonomously send a directive or follow-up question to a Worker. Defaults to the currently focused Worker if worker is omitted. Uses 'steer' when the Worker is running so it is not cancelled.",
    parameters: {
      type: "object",
      properties: {
        worker: {
          type: "string",
          description: "Worker ID or name. Omit to target the focused Worker.",
        },
        message: {
          type: "string",
          description: "Concrete prompt or question for the Worker.",
        },
        mode: {
          type: "string",
          enum: ["steer", "queue", "interrupt"],
          description: "Behavior if the Worker is currently running (default: 'steer').",
        },
      },
      required: ["message"],
    },
  },
  {
    type: "function",
    name: "answer_worker_question",
    description:
      "Reply to a Worker's pending clarifying question or confirmation request.",
    parameters: {
      type: "object",
      properties: {
        worker: {
          type: "string",
          description: "Worker ID or name. Omit to target the focused Worker.",
        },
        answer: {
          type: "string",
          description: "The user's answer or decision.",
        },
        approve: {
          type: "boolean",
          description: "True to approve/accept (default true), false to decline.",
        },
      },
      required: ["answer"],
    },
  },
  {
    type: "function",
    name: "switch_focus",
    description:
      "Switch UI Focus (and embedded Paseo chat view) to a specific Worker, acknowledging it from the Attention Queue.",
    parameters: {
      type: "object",
      properties: {
        worker: {
          type: "string",
          description: "Worker ID or name to Focus.",
        },
      },
      required: ["worker"],
    },
  },
  {
    type: "function",
    name: "read_worker_context",
    description:
      "Read recent transcript messages and tool calls for a Worker when the compact summary is not enough.",
    parameters: {
      type: "object",
      properties: {
        worker: {
          type: "string",
          description: "Worker ID or name. Omit to target the focused Worker.",
        },
        limit: {
          type: "number",
          description: "Maximum recent timeline items to fetch (default 15).",
        },
      },
    },
  },
  {
    type: "function",
    name: "get_worker_diff",
    description:
      "Read the current uncommitted git diff for a Worker's repository or worktree.",
    parameters: {
      type: "object",
      properties: {
        worker: {
          type: "string",
          description: "Worker ID or name. Omit to target the focused Worker.",
        },
      },
    },
  },
  {
    type: "function",
    name: "cancel_worker",
    description:
      "Cancel a Worker's currently running turn. Use only when the user explicitly asks to stop or cancel.",
    parameters: {
      type: "object",
      properties: {
        worker: {
          type: "string",
          description: "Worker ID or name. Omit to target the focused Worker.",
        },
      },
    },
  },
  {
    type: "function",
    name: "archive_worker",
    description:
      "Archive a finished Worker and clean up its worktree if clean (never auto-merges; keeps git branch intact).",
    parameters: {
      type: "object",
      properties: {
        worker: {
          type: "string",
          description: "Worker ID or name.",
        },
        force: {
          type: "boolean",
          description: "Force worktree removal even if Paseo warns of uncommitted changes (default false).",
        },
      },
      required: ["worker"],
    },
  },
  {
    type: "function",
    name: "drain_attention_queue",
    description:
      "Evaluate pending updates in the Attention Queue at a Turn Boundary (auto-Focus if 1 Worker waits; Briefing list if multiple wait).",
    parameters: {
      type: "object",
      properties: {},
    },
  },
];

export interface ToolExecutorDeps {
  db: HypersessionDb;
  attentionQueue: AttentionQueueService;
  backend: WorkerBackend;
  getProjects: () => ConfiguredProject[];
  onStateChanged: () => void;
}

export class OrchestratorToolExecutor {
  constructor(private readonly deps: ToolExecutorDeps) {}

  private resolveTargetWorker(workerQuery: unknown): Worker {
    if (typeof workerQuery === "string" && workerQuery.trim()) {
      const found = this.deps.db.findWorkerByNameOrId(workerQuery);
      if (!found) {
        throw new Error(`No active Worker matching "${workerQuery}".`);
      }
      return found;
    }
    const focusedId = this.deps.db.getFocus().workerId;
    if (!focusedId) {
      throw new Error("No Worker specified and no Worker is currently in Focus.");
    }
    const focused = this.deps.db.getWorker(focusedId);
    if (!focused) {
      throw new Error("Focused Worker no longer exists.");
    }
    return focused;
  }

  async execute(name: string, args: Record<string, unknown>): Promise<unknown> {
    switch (name) {
      case "list_workers": {
        const includeArchived = Boolean(args.includeArchived);
        return {
          focus: this.deps.db.getFocus(),
          workers: this.deps.db.listWorkers(includeArchived),
          attentionQueue: this.deps.attentionQueue.list(),
        };
      }

      case "list_projects": {
        return { projects: this.deps.getProjects() };
      }

      case "list_models": {
        const query = typeof args.query === "string" ? args.query : undefined;
        const provider = typeof args.provider === "string" ? args.provider : undefined;
        const models = await this.deps.backend.listModels({
          provider,
          query,
          limit: 20,
        });
        return { models };
      }

      case "create_worker": {
        const rawName = typeof args.name === "string" ? args.name.trim() : "";
        const workerName = rawName || undefined;
        const projectQuery = String(args.project ?? "").trim();
        const project = resolveProject(projectQuery, this.deps.getProjects());
        if (!project) {
          throw new Error(
            `Could not find project matching "${projectQuery}". Call list_projects to see available repos.`,
          );
        }
        const worker = await this.deps.backend.createWorker({
          name: workerName,
          repoPath: project.path,
          provider: typeof args.provider === "string" ? args.provider : undefined,
          model: typeof args.model === "string" ? args.model : undefined,
          prompt: typeof args.prompt === "string" ? args.prompt : undefined,
          useWorktree: typeof args.useWorktree === "boolean" ? args.useWorktree : undefined,
          branchName: typeof args.branchName === "string" ? args.branchName : undefined,
        });
        const shouldFocus = args.focus !== false;
        if (shouldFocus) {
          this.deps.db.setFocus(worker.id);
          this.deps.onStateChanged();
        }
        return { worker, focused: shouldFocus };
      }

      case "dispatch_to_worker": {
        const worker = this.resolveTargetWorker(args.worker);
        const message = String(args.message ?? "").trim();
        if (!message) throw new Error("Dispatch message cannot be empty.");
        const rawMode = args.mode;
        const mode: DispatchMode =
          rawMode === "queue" || rawMode === "interrupt" ? rawMode : "steer";
        await this.deps.backend.dispatchToWorker(worker, message, mode);
        return {
          dispatched: true,
          workerId: worker.id,
          workerName: worker.name,
          mode,
        };
      }

      case "answer_worker_question": {
        const worker = this.resolveTargetWorker(args.worker);
        const answer = String(args.answer ?? "").trim();
        if (!answer) throw new Error("Answer text is required.");
        await this.deps.backend.answerWorkerQuestion({
          worker,
          answerText: answer,
          approve: typeof args.approve === "boolean" ? args.approve : true,
        });
        return {
          answered: true,
          workerId: worker.id,
          workerName: worker.name,
        };
      }

      case "switch_focus": {
        const worker = this.resolveTargetWorker(args.worker);
        const focus = this.deps.db.setFocus(worker.id);
        this.deps.attentionQueue.acknowledge(worker.id);
        this.deps.onStateChanged();
        return {
          focus,
          worker,
        };
      }

      case "read_worker_context": {
        const worker = this.resolveTargetWorker(args.worker);
        const limit = typeof args.limit === "number" && args.limit > 0 ? Math.min(args.limit, 50) : 15;
        const transcript = await this.deps.backend.readWorkerContext(worker, limit);
        return {
          workerId: worker.id,
          workerName: worker.name,
          transcript,
        };
      }

      case "get_worker_diff": {
        const worker = this.resolveTargetWorker(args.worker);
        const diff = await this.deps.backend.getWorkerDiff(worker);
        return {
          workerId: worker.id,
          workerName: worker.name,
          diff,
        };
      }

      case "cancel_worker": {
        const worker = this.resolveTargetWorker(args.worker);
        await this.deps.backend.cancelWorker(worker);
        return {
          cancelled: true,
          workerId: worker.id,
          workerName: worker.name,
        };
      }

      case "archive_worker": {
        const worker = this.resolveTargetWorker(args.worker);
        const result = await this.deps.backend.archiveWorker(worker, Boolean(args.force));
        return {
          workerId: worker.id,
          workerName: worker.name,
          ...result,
        };
      }

      case "drain_attention_queue": {
        const decision = this.deps.attentionQueue.evaluateTurnBoundary();
        this.deps.onStateChanged();
        return {
          decision,
          prompt: buildTurnBoundaryPrompt(decision),
        };
      }

      default:
        throw new Error(`Unknown Orchestrator tool: ${name}`);
    }
  }
}
