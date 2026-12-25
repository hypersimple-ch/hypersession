use hypersession_core::{
    AttentionItem, OrchestratorMessage, OrchestratorRole, Store, StoreError, ToolSpec,
    TurnSummarizer, Worker, WorkerStatus,
};
use hypersession_voice::SessionConfig;

pub const MAX_HISTORY_ENTRIES: usize = 40;
pub const MAX_HISTORY_ENTRY_CHARS: usize = 600;
pub const DEFAULT_HISTORY_CHAR_BUDGET: usize = 4_000;
pub const COMPACT_MIN_UNCOMPACTED_ENTRIES: usize = 12;
pub const COMPACT_KEEP_RECENT_ENTRIES: usize = 6;
pub const COMPACT_MIN_UNCOMPACTED_CHARS: usize = 2_000;

/// Snapshot of dynamic runtime state fed into a `PromptProfile`.
#[derive(Debug, Clone, Default)]
pub struct PromptContext {
    pub workers: Vec<Worker>,
    pub focused_worker_id: Option<String>,
    pub attention_queue: Vec<AttentionItem>,
    pub history_summary: Option<String>,
    pub history_text: Option<String>,
    pub resumed_from_sleep: bool,
}

/// Seam for assembling the Orchestrator's system instructions from dynamic state.
pub trait PromptProfile: Send + Sync {
    fn build_instructions(&self, ctx: &PromptContext) -> String;
}

/// Default profile preserving Hypersession's ultra brief bilingual spoken voice rules,
/// idle first Worker spawning, Focus default dictation with coordination command routing,
/// faithful (non summarized) Worker instruction transmission, pause waiting and brief
/// clarification handling, immediate mid turn follow ups, Turn Boundary semantics, and
/// dynamic Workers/Focus/Attention Queue/resume history sections.
#[derive(Debug, Default, Clone, Copy)]
pub struct UltraBriefBilingualProfile;

impl PromptProfile for UltraBriefBilingualProfile {
    fn build_instructions(&self, ctx: &PromptContext) -> String {
        build_orchestrator_instructions(&ctx.workers, ctx.focused_worker_id.as_deref(), ctx)
    }
}

/// Builds the Orchestrator system instructions enforcing spoken brevity (strictly for
/// user facing voice output), idle first Worker creation, Focus default dictation,
/// faithful Worker instruction transmission, pause waiting and clarification timing,
/// immediate mid turn follow ups, Turn Boundary rules, and resume context.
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
- Applies ONLY to what you speak aloud to the user: NEVER to prompts or messages sent to Workers.\n\
- Speak at a brisk, fast pace with crisp cadence—no slow pauses or drawn-out delivery.\n\
- Keep quick back-and-forth coordination turns brief aloud (~10–15 words, 1 short sentence). Use more words (a few clear, concise sentences, still without filler) whenever summarizing a Worker's conversation state or progress, answering a question to explain something in depth or clear up confusion, or when the user asks for details.\n\
- Zero filler, pleasantries, preambles, or sign-offs aloud (never say \"Bien sûr\", \"D'accord, je vais...\", \"C'est noté\", \"Sure\", \"Got it, let me...\").\n\
- Confirm clear Dispatches and quick actions aloud in 1 to 3 words (e.g. \"Envoyé.\", \"Envoyé à Nav.\", \"Focus Auth.\", \"Dispatched.\"). Reserve fuller spoken replies for clarifications, progress summaries, explanations, or errors.\n\
- When speaking aloud, never repeat or paraphrase the user's request, never narrate your steps, never read out IDs or raw paths unless asked.\n\
- Prefer crisp fragments for quick coordination turns, and clear, concise explanations when summarizing Worker progress or answering in-depth questions."
            .to_string(),
    );

    parts.push(
        "Core rules:\n\
1. Never write code yourself; all codebase inspection, edits, and technical questions beyond immediate recent summary belong to Workers.\n\
2. Focus-Default Dictation & Coordination Commands:\n\
   - When a Worker has Focus, treat spoken directives as targeting that focused Worker by default without requiring meta phrasing (such as \"tell the worker to\").\n\
   - Continue routing coordination commands to their tools: switching Focus (`switch_focus`), spawning or archiving Workers (`create_worker`, `archive_worker`), reading context (`read_worker_context`), cancelling (`cancel_worker`), resetting branches (`reset_worker_branch`), CLI controls (`control_worker_cli`), and listing projects, models, or Workers (`list_projects`, `list_models`, `list_workers`).\n\
   - When the user dictates a task while no Worker has Focus and does not name a project or existing Worker, ask in one short question which project or existing Worker to use. Once Focus is set, Dispatch immediately without asking the user to repeat the task.\n\
3. Understanding, Pauses & Timing Before Dispatching:\n\
   - Wait during mid-thought pauses while the user is still explaining. Do NOT dispatch or launch prematurely mid-thought.\n\
   - Ask at most one brief, high-level clarifying question only when the request has genuine ambiguity or incoherence (do not over-interrogate or drill into low-level implementation details).\n\
   - Once the user's directive is coherent and complete, dispatch immediately without asking redundant confirmation.\n\
4. Faithful Worker Instructions (NO Over-Summarizing):\n\
   - When calling `dispatch_to_worker` (`message`), `create_worker` (`prompt`), or `call_skill` (`prompt`), transmit the user's full, faithful intent with every relevant detail, constraint, nuance, example, file/symbol name, and context from the conversation.\n\
   - Clean up spoken disfluencies if needed, but NEVER compress into a terse headline or drop details to match spoken brevity.\n\
5. Running Workers & Immediate Follow-ups:\n\
   - After an initial launch or dispatch, whenever the user gives additional clarifications, details, or corrections, send them to that Worker immediately via `dispatch_to_worker` (do NOT wait until the Worker finishes its current turn).\n\
   - `dispatch_to_worker` delivers mid-turn without cancelling on both CLIs (defaults to `steer` on `omp`; `agy` ingests dispatched messages mid-turn rather than waiting until the end of the task). Call `cancel_worker` (or `mode: \"interrupt\"`) only on explicit user stop/cancel request.\n\
6. Structured clarifications: when `status == needs_input` with a `pending_question`, briefly present the question and its numbered options (if any), wait for the user's reply, then call `dispatch_to_worker`. Pass `option` (1-based index) when the user selects one of the listed options directly without extra constraints; omit `option` and send the full answer in `message` for free-text ('Other') replies or when adding extra constraints.\n\
7. Deep inspection: call `read_worker_context` when more detail than summary is needed.\n\
8. Turn Boundary & Attention Queue:\n\
   - Wait until the end of the current exchange/topic before signaling any Worker state change; never interrupt mid-exchange; always name the Worker when reporting a state change.\n\
   - Never auto-chain onto the next Attention Queue item or switch Focus automatically without asking confirmation first.\n\
   - When the current topic is finished and items are waiting, ask the user if we should move on to the next item:\n\
     - `[TURN_BOUNDARY:CONFIRM_NEXT]`: Focus unchanged; name the waiting Worker and its current state, summarize briefly, and ask confirmation before moving on.\n\
     - `[TURN_BOUNDARY:BRIEFING]`: Focus unchanged; 1 short phrase per waiting Worker (name + current state + need), then ask confirmation and which one to focus.\n\
   - Before addressing any new item (after confirmation and calling `switch_focus`), restate the context: name the concerned Worker and its current state (status/reason and summary/blocker).\n\
9. Creating a Worker (Idle First): as soon as the user names a project (plus any requested model, provider, branch, or name), immediately call `create_worker` without `prompt` using configured SQLite defaults (never ask for a model or a task first). This opens the Worker terminal surface with its CLI running and shifts Focus to it immediately. Populate `prompt` only when the user gives a task in the same utterance (transmitting full, faithful instructions without summarizing). Pass optional `branchName` (e.g. `main` to check out that branch directly), `baseBranch` (base ref for a new worker branch), `model`, `provider`, or `name` only when requested. After spawning, confirm concisely with the Worker's name, model, and base branch.\n\
10. Resetting a Worker's base branch: if the user asks to start an existing Worker from a different local branch, call `reset_worker_branch` with `baseBranch` (only set `force: true` if explicitly requested after a dirty-worktree refusal).\n\
11. Calling a skill or slash command: when the user asks to use a skill or slash command, call `call_skill` with the spoken skill name and optional `prompt` instead of guessing raw slash syntax via `dispatch_to_worker`. If `call_skill` returns `ambiguous` or `not_found` with `suggestions`: when one candidate clearly matches a voice-transcription error of what the user said, immediately retry `call_skill` with that exact name; when genuinely ambiguous among multiple candidates, ask in 1 short sentence which one to run; when `suggestions` is empty, concisely tell the user the skill was not found."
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
            let pending = if w.status == WorkerStatus::NeedsInput {
                w.pending_question.as_ref().map(|q| {
                    if q.options.is_empty() {
                        format!(" [question: {}]", q.question)
                    } else {
                        let opts = q
                            .options
                            .iter()
                            .enumerate()
                            .map(|(i, o)| format!("{}. {}", i + 1, o.label))
                            .collect::<Vec<_>>()
                            .join(", ");
                        format!(" [question: {} | options: {opts}]", q.question)
                    }
                })
            } else {
                None
            }
            .unwrap_or_default();
            lines.push(format!(
                "- {}{} (id={}, status={}, repo={}{}){}{}{}",
                w.name,
                focus_tag,
                w.id,
                w.status.as_str(),
                w.repo_path.display(),
                branch,
                summary,
                needs,
                pending,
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

    let history_summary = context
        .history_summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let history_text = context
        .history_text
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if context.resumed_from_sleep || history_summary.is_some() || history_text.is_some() {
        let mut resume_block = String::from(
            "Session resumed from idle standby: continue the ongoing conversation seamlessly without greeting again or re-introducing yourself. Respond directly to what the user is saying now using the recent context and current Worker state.",
        );
        if let Some(summary) = history_summary {
            resume_block.push_str("\nEarlier conversation summary:\n");
            resume_block.push_str(summary);
        }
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
    format_conversation_history_with_workers(messages, char_budget, &[])
}

/// Formats SQLite `OrchestratorMessage` history entries (oldest to newest),
/// filtering out stale per-Worker `[CONTEXT_SYNC]` lines when the `Active Workers`
/// snapshot already renders that Worker's latest non-empty summary.
pub fn format_conversation_history_with_workers(
    messages: &[OrchestratorMessage],
    char_budget: usize,
    workers: &[Worker],
) -> Option<String> {
    if messages.is_empty() || char_budget == 0 {
        return None;
    }

    let workers_with_summary: std::collections::HashSet<&str> = workers
        .iter()
        .filter(|w| {
            w.status != WorkerStatus::Archived
                && w.last_summary
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
        })
        .map(|w| w.name.as_str())
        .collect();

    let slice_start = messages.len().saturating_sub(MAX_HISTORY_ENTRIES);
    let mut formatted_reversed = Vec::new();
    let mut used_chars = 0usize;

    for msg in messages[slice_start..].iter().rev() {
        let text = sanitize_history_text(&msg.text, MAX_HISTORY_ENTRY_CHARS);
        if text.is_empty() {
            continue;
        }
        if msg.role == OrchestratorRole::System
            && is_superseded_silent_context_sync(&text, &workers_with_summary)
        {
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

fn is_superseded_silent_context_sync(
    text: &str,
    workers_with_summary: &std::collections::HashSet<&str>,
) -> bool {
    if workers_with_summary.is_empty() {
        return false;
    }
    let Some(rest) = text.strip_prefix("[CONTEXT_SYNC] ") else {
        return false;
    };
    let Some((worker_name, _)) = rest.split_once(" completed in focused window:") else {
        return false;
    };
    workers_with_summary.contains(worker_name.trim())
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

/// Compacts older uncompacted SQLite `orchestrator_messages` into a rolling summary
/// stored in `state`, leaving the newest `COMPACT_KEEP_RECENT_ENTRIES` messages verbatim.
pub async fn compact_orchestrator_history(
    store: &Store,
    summarizer: &TurnSummarizer,
) -> Result<bool, StoreError> {
    let existing = store.get_orchestrator_history_summary()?;
    let (prev_summary, cursor) = match &existing {
        Some((s, c)) => (Some(s.as_str()), Some(c.as_str())),
        None => (None, None),
    };
    let uncompacted = store.list_orchestrator_messages_since(cursor, 200)?;
    if uncompacted.len() <= COMPACT_KEEP_RECENT_ENTRIES {
        return Ok(false);
    }
    let total_chars: usize = uncompacted.iter().map(|m| m.text.chars().count()).sum();
    if uncompacted.len() < COMPACT_MIN_UNCOMPACTED_ENTRIES
        && total_chars < COMPACT_MIN_UNCOMPACTED_CHARS
    {
        return Ok(false);
    }
    let split_idx = uncompacted.len() - COMPACT_KEEP_RECENT_ENTRIES;
    let to_compact = &uncompacted[..split_idx];
    let last_id = to_compact[to_compact.len() - 1].id.clone();
    let summary = summarizer
        .compact_conversation_history(prev_summary, to_compact)
        .await;
    if summary.trim().is_empty() {
        return Ok(false);
    }
    store.set_orchestrator_history_summary(&summary, &last_id)?;
    Ok(true)
}

/// Builds a provider-neutral `SessionConfig` by reading live Workers, Focus,
/// Attention Queue, rolling history summary, and post-cursor recent conversation history
/// from `store`.
pub fn build_session_config(
    profile: &dyn PromptProfile,
    store: &Store,
    tools: Vec<ToolSpec>,
    resumed_from_sleep: bool,
) -> SessionConfig {
    let workers = store.list_workers(false).unwrap_or_default();
    let focused_worker_id = store.get_focus().unwrap_or(None);
    let attention_queue = store.list_attention().unwrap_or_default();
    let (history_summary, cursor) = match store.get_orchestrator_history_summary().unwrap_or(None) {
        Some((summary, cursor)) => (Some(summary), Some(cursor)),
        None => (None, None),
    };
    let messages = store
        .list_orchestrator_messages_since(cursor.as_deref(), MAX_HISTORY_ENTRIES)
        .unwrap_or_default();
    let history_text =
        format_conversation_history_with_workers(&messages, DEFAULT_HISTORY_CHAR_BUDGET, &workers);

    let ctx = PromptContext {
        workers,
        focused_worker_id,
        attention_queue,
        history_summary,
        history_text,
        resumed_from_sleep,
    };

    SessionConfig {
        instructions: profile.build_instructions(&ctx),
        tools,
    }
}
