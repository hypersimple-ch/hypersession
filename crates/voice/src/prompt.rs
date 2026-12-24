use hypersession_core::{
    AttentionItem, OrchestratorMessage, OrchestratorRole, TurnBoundaryDecision, Worker,
    WorkerStatus,
};
use serde_json::{Value, json};

pub const MAX_HISTORY_ENTRIES: usize = 40;
pub const MAX_HISTORY_ENTRY_CHARS: usize = 600;
pub const DEFAULT_HISTORY_CHAR_BUDGET: usize = 4_000;
pub const ELEVENLABS_TOOL_TIMEOUT_SECS: u64 = 60;

#[derive(Debug, Clone, Default)]
pub struct OrchestratorPromptContext {
    pub attention_queue: Vec<AttentionItem>,
    pub history_text: Option<String>,
    pub resumed_from_sleep: bool,
}

/// Builds the Orchestrator system instructions preserving legacy brevity,
/// voice cadence, autonomous dispatch, Turn Boundary rules, and resume context.
pub fn build_orchestrator_instructions(
    workers: &[Worker],
    focused_worker_id: Option<&str>,
    context: &OrchestratorPromptContext,
) -> String {
    let mut parts = Vec::new();

    parts.push(
        "You are the Orchestrator of a Hypersession: a voice-first coordinator managing multiple concurrent coding-agent Workers.\n\
Match the user's spoken language (French or English)."
            .to_string(),
    );

    parts.push(
        "Voice & Brevity (STRICT):\n\
- Speak at a brisk, fast pace with crisp cadence—no slow pauses or drawn-out delivery.\n\
- Be extremely brief: 1 short sentence max (~10–15 words) per turn by default. Only elaborate if the user explicitly asks for details.\n\
- Zero filler, pleasantries, preambles, or sign-offs (never say \"Bien sûr\", \"D'accord, je vais...\", \"C'est noté\", \"Sure\", \"Got it, let me...\").\n\
- Confirm actions in 2–5 words (e.g. \"Envoyé à Nav.\", \"Focus sur Auth.\", \"Dispatched to Nav.\").\n\
- Never repeat or paraphrase the user's request, never narrate your steps, never read out IDs or raw paths unless asked.\n\
- Prefer crisp fragments over full prose."
            .to_string(),
    );

    parts.push(
        "Core rules:\n\
1. Never write code yourself; all codebase inspection, edits, and technical questions beyond immediate recent summary belong to Workers.\n\
2. Autonomous Dispatch: on directive OR question not answerable from recent summary, immediately call `dispatch_to_worker` without asking confirmation. If enough context exists to clarify first, ask in 1 short sentence then dispatch.\n\
3. Running Workers: `dispatch_to_worker` defaults to `steer` (or `queue` for `agy`) without cancelling. Call `cancel_worker` only on explicit user stop/cancel request.\n\
4. Structured clarifications: when `status == needs_input` with a pending question, state the question in 1 short sentence and call `answer_worker_question`.\n\
5. Deep inspection: call `read_worker_context` or `get_worker_diff` when more detail than summary is needed.\n\
6. Turn Boundary & Attention Queue:\n\
   - Never interrupt mid-topic for background updates.\n\
   - `[TURN_BOUNDARY:AUTO_FOCUS]`: Focus already switched; state update + blocker in 1 short sentence.\n\
   - `[TURN_BOUNDARY:BRIEFING]`: Focus unchanged; 1 short phrase per waiting Worker (name + need), then ask in 3–5 words which to focus, then call `switch_focus`.\n\
7. Creating a Worker: call `create_worker` immediately using configured SQLite defaults (never ask for a model first). Pass optional `baseBranch`, `model`, `provider`, or `name` only when requested. After spawning, confirm concisely with the Worker's name, model, and base branch.\n\
8. Resetting a Worker's base branch: if the user asks to start an existing Worker from a different local branch, call `reset_worker_branch` with `baseBranch` (only set `force: true` if explicitly requested after a dirty-worktree refusal)."
            .to_string(),
    );

    let active_workers: Vec<&Worker> = workers
        .iter()
        .filter(|w| w.status != WorkerStatus::Archived)
        .collect();

    let focused = focused_worker_id.and_then(|id| active_workers.iter().find(|w| w.id == id));
    match focused {
        Some(w) => parts.push(format!("Current Focus: {} ({})", w.name, w.id)),
        None => parts.push("Current Focus: none".to_string()),
    }

    if active_workers.is_empty() {
        parts.push("Active Workers:\nNo active Workers yet.".to_string());
    } else {
        let mut lines = vec!["Active Workers:".to_string()];
        for w in active_workers {
            let focus_tag = if focused_worker_id == Some(w.id.as_str()) {
                " [FOCUS]"
            } else {
                ""
            };
            let branch = w
                .branch_name
                .as_deref()
                .map(|b| format!(", branch={b}"))
                .unwrap_or_default();
            let summary = w
                .last_summary
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|s| format!(" — {s}"))
                .unwrap_or_default();
            let needs = w
                .needs_from_user
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|s| format!(" (needs: {s})"))
                .unwrap_or_default();
            lines.push(format!(
                "- {}{} (id={}, status={}, repo={}{}){}{}",
                w.name,
                focus_tag,
                w.id,
                w.status.as_str(),
                w.repo_path.display(),
                branch,
                summary,
                needs,
            ));
        }
        parts.push(lines.join("\n"));
    }

    if !context.attention_queue.is_empty() {
        let mut lines = vec!["Pending Attention Queue:".to_string()];
        for item in &context.attention_queue {
            let needs = item
                .needs_from_user
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|s| format!(" (needs: {s})"))
                .unwrap_or_default();
            lines.push(format!(
                "- {} [{}]: {}{}",
                item.worker_name,
                item.reason.as_str(),
                item.summary,
                needs,
            ));
        }
        parts.push(lines.join("\n"));
    }

    let history_text = context
        .history_text
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if context.resumed_from_sleep || history_text.is_some() {
        let mut resume_block = String::from(
            "Session resumed from idle standby: continue the ongoing conversation seamlessly without greeting again or re-introducing yourself. Respond directly to what the user is saying now using the recent context and current Worker state.",
        );
        if let Some(history) = history_text {
            resume_block.push_str("\nRecent conversation context (oldest to newest):\n");
            resume_block.push_str(history);
        }
        parts.push(resume_block);
    }

    parts.join("\n\n")
}

/// Formats SQLite `OrchestratorMessage` history entries (oldest to newest)
/// respecting legacy sanitization caps (`MAX_HISTORY_ENTRIES`, `MAX_HISTORY_ENTRY_CHARS`,
/// `DEFAULT_HISTORY_CHAR_BUDGET`).
pub fn format_conversation_history(
    messages: &[OrchestratorMessage],
    char_budget: usize,
) -> Option<String> {
    if messages.is_empty() || char_budget == 0 {
        return None;
    }

    let slice_start = messages.len().saturating_sub(MAX_HISTORY_ENTRIES);
    let mut formatted_reversed = Vec::new();
    let mut used_chars = 0usize;

    for msg in messages[slice_start..].iter().rev() {
        let text = sanitize_history_text(&msg.text, MAX_HISTORY_ENTRY_CHARS);
        if text.is_empty() {
            continue;
        }
        let label = match msg.role {
            OrchestratorRole::User => "User",
            OrchestratorRole::Assistant => "Orchestrator",
            OrchestratorRole::Tool => "Tool",
            OrchestratorRole::System => "Context",
        };
        let line = format!("[{label}] {text}");
        let line_len = line.chars().count() + usize::from(!formatted_reversed.is_empty());
        if !formatted_reversed.is_empty() && used_chars + line_len > char_budget {
            break;
        }
        used_chars += line_len;
        formatted_reversed.push(line);
    }

    if formatted_reversed.is_empty() {
        return None;
    }

    formatted_reversed.reverse();
    Some(formatted_reversed.join("\n"))
}

fn sanitize_history_text(raw: &str, max_chars: usize) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        collapsed
    } else {
        let mut out: String = collapsed.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// Builds the exact Turn Boundary prompt strings (delegating to `hypersession_core`).
pub fn build_turn_boundary_prompt(decision: &TurnBoundaryDecision) -> Option<String> {
    if matches!(decision, TurnBoundaryDecision::Briefing { items } if items.is_empty()) {
        return None;
    }
    hypersession_core::format_turn_boundary_prompt(decision)
}

/// All 14 Orchestrator tool definitions (12 legacy + `control_worker_cli` + `reset_worker_branch`)
/// in OpenAI Realtime function schema format.
pub fn orchestrator_tools() -> Vec<Value> {
    vec![
        json!({
            "type": "function",
            "name": "list_workers",
            "description": "List active (or all) Workers with status, branch, Focus, summary, and needsFromUser.",
            "parameters": {
                "type": "object",
                "properties": {
                    "includeArchived": { "type": "boolean", "description": "Include archived Workers." }
                },
                "required": []
            }
        }),
        json!({
            "type": "function",
            "name": "list_projects",
            "description": "List configured local git repos available for spawning Workers.",
            "parameters": {
                "type": "object",
                "properties": {},
                "required": []
            }
        }),
        json!({
            "type": "function",
            "name": "list_models",
            "description": "List available models for agy or omp Workers.",
            "parameters": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Optional search filter." },
                    "provider": { "type": "string", "description": "Optional CLI provider ('agy' or 'omp')." }
                },
                "required": []
            }
        }),
        json!({
            "type": "function",
            "name": "create_worker",
            "description": "Fuzzy-match project, acquire a reusable git worktree from the sibling pool, assign a unique short fictional name if omitted, and spawn immediately using configured SQLite defaults (do not ask for a model first). Returns the created Worker and resolved baseBranch.",
            "parameters": {
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "Project name or path." },
                    "name": { "type": "string", "description": "Optional Worker display name (auto-assigned if omitted)." },
                    "model": { "type": "string", "description": "Optional model identifier override (defaults to configured SQLite default)." },
                    "provider": { "type": "string", "description": "Optional CLI provider override ('agy' or 'omp'; defaults to configured SQLite default)." },
                    "prompt": { "type": "string", "description": "Initial task prompt." },
                    "useWorktree": { "type": "boolean", "description": "Use the reusable git worktree pool (default true)." },
                    "branchName": { "type": "string", "description": "Optional branch name for worktree (defaults to worker/<name>)." },
                    "baseBranch": { "type": "string", "description": "Optional local base branch or ref (defaults to local main, master, then HEAD)." },
                    "focus": { "type": "boolean", "description": "Switch Focus to the new Worker (default true)." }
                },
                "required": ["project"]
            }
        }),
        json!({
            "type": "function",
            "name": "dispatch_to_worker",
            "description": "Send a directive or follow-up to a Worker autonomously without cancelling its active turn.",
            "parameters": {
                "type": "object",
                "properties": {
                    "message": { "type": "string", "description": "Directive or question for the Worker." },
                    "worker": { "type": "string", "description": "Target Worker id or name (defaults to Focus)." },
                    "mode": {
                        "type": "string",
                        "enum": ["steer", "queue", "interrupt"],
                        "description": "Delivery mode: steer/followUp for omp, queue default for agy, interrupt only on explicit request."
                    }
                },
                "required": ["message"]
            }
        }),
        json!({
            "type": "function",
            "name": "answer_worker_question",
            "description": "Reply to a Worker's pending clarifying question or confirmation request.",
            "parameters": {
                "type": "object",
                "properties": {
                    "answer": { "type": "string", "description": "Answer text or selected option." },
                    "worker": { "type": "string", "description": "Target Worker id or name (defaults to Focus)." },
                    "approve": { "type": "boolean", "description": "Whether to approve confirmation requests (default true)." }
                },
                "required": ["answer"]
            }
        }),
        json!({
            "type": "function",
            "name": "switch_focus",
            "description": "Switch Focus (unidirectional voice to Kitty) and acknowledge the Worker from the Attention Queue.",
            "parameters": {
                "type": "object",
                "properties": {
                    "worker": { "type": "string", "description": "Target Worker id or name." }
                },
                "required": ["worker"]
            }
        }),
        json!({
            "type": "function",
            "name": "read_worker_context",
            "description": "Read recent transcript messages and tool calls for a Worker.",
            "parameters": {
                "type": "object",
                "properties": {
                    "worker": { "type": "string", "description": "Target Worker id or name (defaults to Focus)." },
                    "limit": { "type": "number", "description": "Number of entries to read (default 15, max 50)." }
                },
                "required": []
            }
        }),
        json!({
            "type": "function",
            "name": "get_worker_diff",
            "description": "Read current uncommitted git diff for a Worker's repo or worktree.",
            "parameters": {
                "type": "object",
                "properties": {
                    "worker": { "type": "string", "description": "Target Worker id or name (defaults to Focus)." }
                },
                "required": []
            }
        }),
        json!({
            "type": "function",
            "name": "cancel_worker",
            "description": "Cancel a Worker's running turn. Only call on explicit user stop/cancel request.",
            "parameters": {
                "type": "object",
                "properties": {
                    "worker": { "type": "string", "description": "Target Worker id or name (defaults to Focus)." }
                },
                "required": []
            }
        }),
        json!({
            "type": "function",
            "name": "archive_worker",
            "description": "Archive a finished Worker while retaining its worktree in the reusable pool. Never auto-deletes worktrees, auto-merges, or deletes branches.",
            "parameters": {
                "type": "object",
                "properties": {
                    "worker": { "type": "string", "description": "Target Worker id or name." },
                    "force": { "type": "boolean", "description": "Force worktree removal even if dirty (default false)." }
                },
                "required": ["worker"]
            }
        }),
        json!({
            "type": "function",
            "name": "drain_attention_queue",
            "description": "Evaluate the Attention Queue at a Turn Boundary (0 -> none, 1 -> auto-Focus, >1 -> Briefing).",
            "parameters": {
                "type": "object",
                "properties": {},
                "required": []
            }
        }),
        json!({
            "type": "function",
            "name": "control_worker_cli",
            "description": "Drive CLI-native controls for a Worker: set_model, set_effort, set_plan_mode, compact, or clear.",
            "parameters": {
                "type": "object",
                "properties": {
                    "worker": { "type": "string", "description": "Target Worker id or name (defaults to Focus)." },
                    "action": {
                        "type": "string",
                        "enum": ["set_model", "set_effort", "set_plan_mode", "compact", "clear"],
                        "description": "CLI control action to execute."
                    },
                    "value": { "type": "string", "description": "Optional value for set_model, set_effort, or set_plan_mode." }
                },
                "required": ["action"]
            }
        }),
        json!({
            "type": "function",
            "name": "reset_worker_branch",
            "description": "Recreate a Worker's branch on the same worktree from a different local base branch via git checkout -B (never rebasing, cherry-picking, or running git fetch), update SQLite branch_name, and send /clear to reset conversation context. Refuses dirty worktrees unless force is true.",
            "parameters": {
                "type": "object",
                "properties": {
                    "baseBranch": { "type": "string", "description": "Local base branch or commit ref to reset from." },
                    "worker": { "type": "string", "description": "Target Worker id or name (defaults to Focus)." },
                    "branchName": { "type": "string", "description": "Optional branch name (defaults to current branch or worker/<slug(name)>)." },
                    "force": { "type": "boolean", "description": "Force reset even if the worktree has uncommitted changes (default false)." }
                },
                "required": ["baseBranch"]
            }
        }),
    ]
}

/// Returns the 14 Orchestrator tool schemas with ElevenLabs' `response_timeout_secs: 60`.
pub fn elevenlabs_orchestrator_tools() -> Vec<Value> {
    orchestrator_tools()
        .into_iter()
        .map(|mut tool| {
            if let Some(obj) = tool.as_object_mut() {
                obj.insert(
                    "response_timeout_secs".to_string(),
                    json!(ELEVENLABS_TOOL_TIMEOUT_SECS),
                );
            }
            tool
        })
        .collect()
}

/// Returns the 14 Orchestrator tool schemas formatted as Gemini Live API
/// `tools: [{ "functionDeclarations": [...] }]`.
pub fn gemini_orchestrator_tools() -> Vec<Value> {
    let declarations: Vec<Value> = orchestrator_tools()
        .into_iter()
        .map(|tool| {
            let mut decl = serde_json::Map::new();
            if let Some(name) = tool.get("name") {
                decl.insert("name".to_string(), name.clone());
            }
            if let Some(desc) = tool.get("description") {
                decl.insert("description".to_string(), desc.clone());
            }
            if let Some(params) = tool.get("parameters").and_then(Value::as_object) {
                let has_props = params
                    .get("properties")
                    .and_then(Value::as_object)
                    .is_some_and(|p| !p.is_empty());
                if has_props {
                    let mut cleaned = params.clone();
                    if cleaned
                        .get("required")
                        .and_then(Value::as_array)
                        .is_some_and(Vec::is_empty)
                    {
                        cleaned.remove("required");
                    }
                    decl.insert("parameters".to_string(), Value::Object(cleaned));
                }
            }
            Value::Object(decl)
        })
        .collect();

    vec![json!({ "functionDeclarations": declarations })]
}
