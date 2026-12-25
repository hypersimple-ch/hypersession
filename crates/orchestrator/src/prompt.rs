use hypersession_core::{
    AttentionItem, OrchestratorMessage, OrchestratorRole, Store, ToolSpec, Worker, WorkerStatus,
};
use hypersession_voice::SessionConfig;

pub const MAX_HISTORY_ENTRIES: usize = 40;
pub const MAX_HISTORY_ENTRY_CHARS: usize = 600;
pub const DEFAULT_HISTORY_CHAR_BUDGET: usize = 4_000;

/// Snapshot of dynamic runtime state fed into a `PromptProfile`.
#[derive(Debug, Clone, Default)]
pub struct PromptContext {
    pub workers: Vec<Worker>,
    pub focused_worker_id: Option<String>,
    pub attention_queue: Vec<AttentionItem>,
    pub history_text: Option<String>,
    pub resumed_from_sleep: bool,
}

/// Seam for assembling the Orchestrator's system instructions from dynamic state.
pub trait PromptProfile: Send + Sync {
    fn build_instructions(&self, ctx: &PromptContext) -> String;
}

/// Default profile preserving Hypersession's ultra-brief bilingual voice rules,
/// autonomous dispatch rules, Turn Boundary semantics, and dynamic Workers/Focus/
/// Attention Queue/resume history sections.
#[derive(Debug, Default, Clone, Copy)]
pub struct UltraBriefBilingualProfile;

impl PromptProfile for UltraBriefBilingualProfile {
    fn build_instructions(&self, ctx: &PromptContext) -> String {
        build_orchestrator_instructions(&ctx.workers, ctx.focused_worker_id.as_deref(), ctx)
    }
}

/// Builds the Orchestrator system instructions enforcing brevity, voice cadence,
/// autonomous dispatch, Turn Boundary rules, and resume context.
pub fn build_orchestrator_instructions(
    workers: &[Worker],
    focused_worker_id: Option<&str>,
    context: &PromptContext,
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
7. Creating a Worker: call `create_worker` immediately using configured SQLite defaults (never ask for a model first). Pass optional `branchName` (e.g. `main` to check out that branch directly), `baseBranch` (base ref for a new worker branch), `model`, `provider`, or `name` only when requested. After spawning, confirm concisely with the Worker's name, model, and base branch.\n\
8. Resetting a Worker's base branch: if the user asks to start an existing Worker from a different local branch, call `reset_worker_branch` with `baseBranch` (only set `force: true` if explicitly requested after a dirty-worktree refusal).\n\
9. Calling a skill or slash command: when the user asks to use a skill or slash command, call `call_skill` with the spoken skill name and optional `prompt` instead of guessing raw slash syntax via `dispatch_to_worker`. If `call_skill` returns `ambiguous` or `not_found` with `suggestions`: when one candidate clearly matches a voice-transcription error of what the user said, immediately retry `call_skill` with that exact name; when genuinely ambiguous among multiple candidates, ask in 1 short sentence which one to run; when `suggestions` is empty, concisely tell the user the skill was not found."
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
/// respecting sanitization caps (`MAX_HISTORY_ENTRIES`, `MAX_HISTORY_ENTRY_CHARS`,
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

/// Builds a provider-neutral `SessionConfig` by reading live Workers, Focus,
/// Attention Queue, and recent conversation history from `store`.
pub fn build_session_config(
    profile: &dyn PromptProfile,
    store: &Store,
    tools: Vec<ToolSpec>,
    resumed_from_sleep: bool,
) -> SessionConfig {
    let workers = store.list_workers(false).unwrap_or_default();
    let focused_worker_id = store.get_focus().unwrap_or(None);
    let attention_queue = store.list_attention().unwrap_or_default();
    let messages = store
        .list_orchestrator_messages(MAX_HISTORY_ENTRIES)
        .unwrap_or_default();
    let history_text = format_conversation_history(&messages, DEFAULT_HISTORY_CHAR_BUDGET);

    let ctx = PromptContext {
        workers,
        focused_worker_id,
        attention_queue,
        history_text,
        resumed_from_sleep,
    };

    SessionConfig {
        instructions: profile.build_instructions(&ctx),
        tools,
    }
}
