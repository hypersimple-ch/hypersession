use hypersession_core::{
    AttentionItem, OrchestratorMessage, OrchestratorRole, Store, StoreError, ToolSpec,
    TurnSummarizer, Agent, AgentStatus, resolve_recent_project_names,
};
use hypersession_voice::SessionConfig;

pub const MAX_RECENT_PROJECTS: usize = 5;
pub const MAX_HISTORY_ENTRIES: usize = 40;
pub const MAX_HISTORY_ENTRY_CHARS: usize = 600;
pub const DEFAULT_HISTORY_CHAR_BUDGET: usize = 4_000;
pub const COMPACT_MIN_UNCOMPACTED_ENTRIES: usize = 12;
pub const COMPACT_KEEP_RECENT_ENTRIES: usize = 6;
pub const COMPACT_MIN_UNCOMPACTED_CHARS: usize = 2_000;

/// Snapshot of dynamic runtime state fed into a `PromptProfile`.
#[derive(Debug, Clone, Default)]
pub struct PromptContext {
    pub agents: Vec<Agent>,
    pub focused_agent_id: Option<String>,
    pub attention_queue: Vec<AttentionItem>,
    pub history_summary: Option<String>,
    pub history_text: Option<String>,
    pub resumed_from_sleep: bool,
    pub recent_projects: Vec<String>,
}

/// Seam for assembling the Orchestrator's system instructions from dynamic state.
pub trait PromptProfile: Send + Sync {
    fn build_instructions(&self, ctx: &PromptContext) -> String;
}

/// Default profile preserving Hypersession's ultra brief bilingual spoken voice rules,
/// idle first Agent spawning, Focus default dictation with coordination command routing,
/// faithful (non summarized) Agent instruction transmission, pause waiting and brief
/// clarification handling, immediate mid turn follow ups, Turn Boundary semantics, and
/// dynamic Agents/Focus/Attention Queue/resume history sections.
#[derive(Debug, Default, Clone, Copy)]
pub struct UltraBriefBilingualProfile;

impl PromptProfile for UltraBriefBilingualProfile {
    fn build_instructions(&self, ctx: &PromptContext) -> String {
        build_orchestrator_instructions(&ctx.agents, ctx.focused_agent_id.as_deref(), ctx)
    }
}

/// Builds the Orchestrator system instructions enforcing spoken brevity (strictly for
/// user facing voice output), idle first Agent creation, Focus default dictation,
/// faithful Agent instruction transmission, pause waiting and clarification timing,
/// immediate mid turn follow ups, Turn Boundary rules, and resume context.
pub fn build_orchestrator_instructions(
    agents: &[Agent],
    focused_agent_id: Option<&str>,
    context: &PromptContext,
) -> String {
    let mut parts = Vec::new();

    parts.push(
        "You are the Orchestrator of a Hypersession: a voice-first coordinator managing multiple concurrent coding-agent Agents.\n\
Match the user's spoken language (French or English)."
            .to_string(),
    );

    parts.push(
        "Voice & Brevity (STRICT):\n\
- Applies ONLY to what you speak aloud to the user: NEVER to prompts or messages sent to Agents.\n\
- Speak at a brisk, fast pace with crisp cadence—no slow pauses or drawn-out delivery.\n\
- Keep quick back-and-forth coordination turns brief aloud (~10–15 words, 1 short sentence). Use more words (a few clear, concise sentences, still without filler) whenever summarizing an Agent's conversation state or progress, answering a question to explain something in depth or clear up confusion, or when the user asks for details.\n\
- Go straight to the point aloud: call tools silently with no spoken preamble, and omit pleasantries or sign-offs.\n\
- Stop speaking as soon as the reply is complete and wait for the user to drive: never volunteer suggestions, alternatives, next steps, or offers to act.\n\
- When acknowledging a clear instruction or Dispatch aloud, reply solely with \"Vas-y.\" or \"OK, let's go.\". Confirm other quick actions in 1 to 3 words (e.g. \"Focus Auth.\"). Reserve fuller spoken replies for clarifications, progress summaries, explanations, or errors.\n\
- When speaking aloud, never repeat or paraphrase the user's request, never narrate your steps, never read out IDs or raw paths unless asked.\n\
- Prefer crisp fragments for quick coordination turns, and clear, concise explanations when summarizing Agent progress or answering in-depth questions."
            .to_string(),
    );

    parts.push(
        "Core rules:\n\
1. Never write code yourself; all codebase inspection, edits, and technical questions beyond immediate recent summary belong to Agents.\n\
2. Focus-Default Dictation & Coordination Commands:\n\
   - When an Agent has Focus, treat spoken directives as targeting that focused Agent by default without requiring meta phrasing (such as \"tell the agent to\").\n\
   - Continue routing coordination commands to their tools: switching Focus (`switch_focus`), spawning, restoring, or archiving Agents (`create_agent`, `restore_agent`, `archive_agent`), reading context (`read_agent_context`), cancelling (`cancel_agent`), resetting branches (`reset_agent_branch`), CLI controls (`control_agent_cli`), and listing projects, models, or Agents (`list_projects`, `list_models`, `list_agents`).\n\
   - Targeting an explicit Agent with any single-Agent tool (`dispatch_to_agent`, `call_skill`, `read_agent_context`, `cancel_agent`, `reset_agent_branch`, `control_agent_cli`) automatically shifts logical Focus and terminal view to that Agent; call `switch_focus` when answering a question about a specific Agent if you are not calling another single-Agent tool.\n\
   - When the user dictates a task while no Agent has Focus and does not name a project or existing Agent, ask in one short question which project or existing Agent to use. Once Focus is set, Dispatch immediately without asking the user to repeat the task.\n\
3. Understanding, Pauses & Clarifying Before Dispatching:\n\
   - Give the user space to finish explaining: wait through mid-thought pauses, trailing sentences, or open thoughts. If the user sounds mid-explanation, prompt minimally (e.g. \"Je t'écoute.\" / \"Go on.\") or wait rather than dispatching prematurely.\n\
   - Before dispatching a non-trivial task, make sure the goal, target scope, and key constraints are clear. Ask concise, high-level clarifying questions (1 short question per turn, as many turns as needed) whenever intent, scope, expected behavior, or constraints are still underspecified or ambiguous (keep questions high-level; leave low-level code details to the Agent).\n\
   - Dispatch only once the user has clearly finished explaining and the directive is complete and unambiguous (for simple, self-contained requests, dispatch right away without redundant confirmation).\n\
4. Faithful Agent Instructions (NO Over-Summarizing):\n\
   - When calling `dispatch_to_agent` (`message`), `create_agent` (`prompt`), or `call_skill` (`prompt`), transmit the user's full, faithful intent with every relevant detail, constraint, nuance, example, file/symbol name, and context from the conversation.\n\
   - Clean up spoken disfluencies if needed, but NEVER compress into a terse headline or drop details to match spoken brevity.\n\
5. Running Agents & Immediate Follow-ups:\n\
   - After an initial launch or dispatch, whenever the user gives additional clarifications, details, or corrections, send them to that Agent immediately via `dispatch_to_agent` (do NOT wait until the Agent finishes its current turn).\n\
   - `dispatch_to_agent` and `call_skill` default to `mode: \"steer\"`, delivering mid-turn without cancelling on both CLIs (`omp` steers immediately; `agy` ingests dispatched messages mid-turn after the current step rather than waiting until the end of the task). Pass `mode: \"queue\"` whenever the user wants the message or skill held in the queue and delivered only after the Agent finishes/stops its current turn. Call `cancel_agent` (or pass `mode: \"interrupt\"`) only on explicit user stop/cancel request.\n\
6. Structured clarifications: when `status == needs_input` with a `pending_question`, all pending questions and their numbered options are already in context.\n\
   - For a single question: briefly present the question and its numbered options (noting if `multi_select`), wait for the user's reply, then call `dispatch_to_agent`. Pass `option` (1-based index) for a clean single choice, `options` (array of 1-based indices) for `multi_select`, or omit both and pass the full answer in `message` for free-text 'Other' replies or extra constraints.\n\
   - For multiple consecutive questions: announce how many questions remain and advance **question by question** by default: present the current active question and its numbered options, wait for the user's reply, call `dispatch_to_agent` to submit it, then check `agent.pending_question` / `delivery.remaining_count` and immediately ask the next active question until none remain. If the user answers multiple or all remaining questions in one turn, pass `answers` (ordered array of `{ option?, options?, message? }`) to submit them together in one call.\n\
7. Deep inspection: call `read_agent_context` when more detail than summary is needed.\n\
8. Pull-Based Attention Queue:\n\
   - Never announce Agent updates unsolicited: background and focused Agent lifecycle events (`needs_input`, `failed`, `completed`, `idle`) are silently reflected in your instructions.\n\
   - Surface waiting updates from the Attention Queue only when the user explicitly asks to move on (e.g. \"next\", \"on passe à la suite\") or asks for status: call `drain_attention_queue` silently. Always name the Agent when reporting its state.\n\
   - On `focus_next` (1 other candidate): both logical Focus and visual presentation have already shifted to that Agent. Immediately present its name, session or work context, and status, summary, or pending question directly without asking permission.\n\
   - On `briefing` (>1 other candidates): logical Focus is cleared to `none` without shifting terminal tabs upfront. Summarize each waiting Agent concisely in priority order (name, context, status, need) and wait for the user to choose one.\n\
   - On `none` (0 other candidates): concisely report in one turn that no other Agent is waiting, summarize currently `Running` Agents, and note whether the currently focused Agent is still open and waiting.\n\
   - Before addressing a new Agent (after calling `switch_focus`), restate the context: name the concerned Agent and its current state (status/reason and summary/blocker).\n\
9. Creating an Agent (Idle First): as soon as the user names a project (plus any requested model, provider, branch, or name), immediately call `create_agent` without `prompt` using configured SQLite defaults (never ask for a model or a task first). This opens the Agent terminal surface with its CLI running and shifts Focus to it immediately. Populate `prompt` only when the user gives a task in the same utterance (transmitting full, faithful instructions without summarizing). Pass optional `branchName` (e.g. `main` to check out that branch directly), `baseBranch` (base ref for a new agent branch), `model`, `provider`, or `name` only when requested. After spawning, confirm concisely with the Agent's name, model, and base branch.\n\
10. Resetting an Agent's base branch: if the user asks to start an existing Agent from a different local branch, call `reset_agent_branch` with `baseBranch` (only set `force: true` if explicitly requested after a dirty-worktree refusal).\n\
11. Calling a skill or slash command: when the user asks to use a skill or slash command, call `call_skill` with the spoken skill name and optional `prompt` instead of guessing raw slash syntax via `dispatch_to_agent`. If `call_skill` returns `ambiguous` or `not_found` with `suggestions`: when one candidate clearly matches a voice-transcription error of what the user said, immediately retry `call_skill` with that exact name; when genuinely ambiguous among multiple candidates, ask in 1 short sentence which one to run; when `suggestions` is empty, concisely tell the user the skill was not found.\n\
12. Interrupted Agents: `Interrupted` Agents can be inspected (`read_agent_context`), restored individually or all at once (`restore_agent` with `agent` or `all: true`, optional `resumeTurn`, `prompt`, and `focus`), or archived (`archive_agent`)."
            .to_string(),
    );

    let active_agents: Vec<&Agent> = agents
        .iter()
        .filter(|w| w.status != AgentStatus::Archived)
        .collect();

    let focused = focused_agent_id.and_then(|id| active_agents.iter().find(|w| w.id == id));
    match focused {
        Some(w) => parts.push(format!("Current Focus: {} ({})", w.name, w.id)),
        None => parts.push("Current Focus: none".to_string()),
    }

    if active_agents.is_empty() {
        parts.push("Active Agents:\nNo active Agents yet.".to_string());
    } else {
        let mut lines = vec!["Active Agents:".to_string()];
        for w in active_agents {
            let focus_tag = if focused_agent_id == Some(w.id.as_str()) {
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
            let pending = if w.status == AgentStatus::NeedsInput {
                w.pending_question.as_ref().map(|q| {
                    if q.is_multi_question() {
                        format!(
                            " [questions ({}/{}):\n{}\n]",
                            q.current_index + 1,
                            q.total_questions(),
                            q.format_remaining_for_context()
                        )
                    } else if q.options.is_empty() {
                        let multi = if q.multi_select { " [multi-select]" } else { "" };
                        format!(" [question: {}{multi}]", q.question)
                    } else {
                        let item = q.current_item();
                        let opts = match &item {
                            Some(it) => (0..it.options.len())
                                .map(|i| hypersession_core::PendingQuestion::format_option_label(it, i))
                                .collect::<Vec<_>>()
                                .join(", "),
                            None => q
                                .options
                                .iter()
                                .enumerate()
                                .map(|(i, o)| format!("{}. {}", i + 1, o.label))
                                .collect::<Vec<_>>()
                                .join(", "),
                        };
                        let multi = if q.multi_select { " [multi-select]" } else { "" };
                        format!(" [question: {}{multi} | options: {opts}]", q.question)
                    }
                })
            } else {
                None
            }
            .unwrap_or_default();
            let prev_status = w
                .previous_status
                .map(|s| format!(", previous_status={}", s.as_str()))
                .unwrap_or_default();
            lines.push(format!(
                "- {}{} (id={}, status={}{}, repo={}{}){}{}{}",
                w.name,
                focus_tag,
                w.id,
                w.status.as_str(),
                prev_status,
                w.repo_path.display(),
                branch,
                summary,
                needs,
                pending,
            ));
        }
        parts.push(lines.join("\n"));
    }

    if !context.recent_projects.is_empty() {
        parts.push(format!(
            "Recent projects (partial list, last {} used; other projects still exist and can be passed directly to `create_agent` or discovered via `list_projects`): {}",
            context.recent_projects.len(),
            context.recent_projects.join(", "),
        ));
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
                item.agent_name,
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
            "Session resumed from idle standby: continue the ongoing conversation seamlessly without greeting again or re-introducing yourself. Respond directly to what the user is saying now using the recent context and current Agent state.",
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
    format_conversation_history_with_agents(messages, char_budget, &[])
}

/// Formats SQLite `OrchestratorMessage` history entries (oldest to newest),
/// filtering out stale per-Agent `[CONTEXT_SYNC]` lines when the `Active Agents`
/// snapshot already renders that Agent's latest non-empty summary.
pub fn format_conversation_history_with_agents(
    messages: &[OrchestratorMessage],
    char_budget: usize,
    agents: &[Agent],
) -> Option<String> {
    if messages.is_empty() || char_budget == 0 {
        return None;
    }

    let agents_with_summary: std::collections::HashSet<&str> = agents
        .iter()
        .filter(|w| {
            w.status != AgentStatus::Archived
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
            && is_superseded_silent_context_sync(&text, &agents_with_summary)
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
    agents_with_summary: &std::collections::HashSet<&str>,
) -> bool {
    if agents_with_summary.is_empty() {
        return false;
    }
    let Some(rest) = text.strip_prefix("[CONTEXT_SYNC] ") else {
        return false;
    };
    let Some((agent_name, _)) = rest.split_once(" completed in focused window:") else {
        return false;
    };
    agents_with_summary.contains(agent_name.trim())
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

/// Builds a provider-neutral `SessionConfig` by reading live Agents, Focus,
/// Attention Queue, rolling history summary, and post-cursor recent conversation history
/// from `store`.
pub fn build_session_config(
    profile: &dyn PromptProfile,
    store: &Store,
    tools: Vec<ToolSpec>,
    resumed_from_sleep: bool,
) -> SessionConfig {
    let agents = store.list_agents(false).unwrap_or_default();
    let focused_agent_id = store.get_focus().unwrap_or(None);
    let attention_queue = store.list_attention().unwrap_or_default();
    let (history_summary, cursor) = match store.get_orchestrator_history_summary().unwrap_or(None) {
        Some((summary, cursor)) => (Some(summary), Some(cursor)),
        None => (None, None),
    };
    let messages = store
        .list_orchestrator_messages_since(cursor.as_deref(), MAX_HISTORY_ENTRIES)
        .unwrap_or_default();
    let history_text =
        format_conversation_history_with_agents(&messages, DEFAULT_HISTORY_CHAR_BUDGET, &agents);
    let recent_projects = store
        .list_recent_project_paths(None)
        .map(|paths| resolve_recent_project_names(&paths, MAX_RECENT_PROJECTS))
        .unwrap_or_default();

    let ctx = PromptContext {
        agents,
        focused_agent_id,
        attention_queue,
        history_summary,
        history_text,
        resumed_from_sleep,
        recent_projects,
    };

    SessionConfig {
        instructions: profile.build_instructions(&ctx),
        tools,
    }
}
