use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;

use chrono::Utc;
use hypersession_core::{
    AttentionItem, AttentionReason, OrchestratorMessage, OrchestratorRole, PendingQuestion,
    SummaryInput, TranscriptExcerpt, TurnBoundaryDecision, TurnSource, TurnSummarizer, Agent,
    AgentCli, AgentEvent, AgentStatus, evaluate_turn_boundary, format_silent_context_sync,
    format_turn_boundary_prompt_with_questions,
};
use hypersession_terminal::{TranscriptRole, AgentContext, resolve_git_metadata};
use tracing::{debug, info};
use uuid::Uuid;

use crate::{DaemonError, DaemonRuntime};

const SUMMARY_TRANSCRIPT_TAIL_LIMIT: usize = 8;

/// Events broadcast to runtime subscribers (e.g. voice orchestrator, TUI) when
/// agent lifecycle events produce silent context syncs or attention updates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeEvent {
    SilentContextSync {
        agent_id: String,
        agent_name: String,
        text: String,
    },
    AttentionEnqueued {
        item: AttentionItem,
    },
    TurnBoundary {
        decision: TurnBoundaryDecision,
        prompt: Option<String>,
    },
}

/// Optional transcript/error lookup hook for summarizing turns; defaults to
/// reading the agent's last known summary or pending question text.
pub fn build_summary_input(
    agent: &Agent,
    reason: AttentionReason,
    error_message: Option<String>,
    transcript: Vec<TranscriptExcerpt>,
) -> SummaryInput {
    let pending_question_text = agent
        .pending_question
        .as_ref()
        .map(PendingQuestion::format_remaining_for_context);

    let mut excerpts = transcript;
    if excerpts.is_empty()
        && let Some(prev) = agent
            .last_summary
            .as_deref()
            .filter(|s| !s.trim().is_empty())
    {
        excerpts.push(TranscriptExcerpt {
            role: "assistant".to_string(),
            text: prev.to_string(),
        });
    }

    SummaryInput {
        agent_name: agent.name.clone(),
        reason,
        pending_question_text,
        error_message,
        transcript: excerpts,
    }
}

fn default_agent_name(title: Option<&str>, cwd: &Path, cli: AgentCli, pid: u32) -> String {
    if let Some(t) = title.map(str::trim).filter(|s| !s.is_empty()) {
        return t.trim_start_matches("✦ ").trim().to_string();
    }
    if let Some(base) = cwd
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
    {
        return base.to_string();
    }
    format!("{}-{pid}", cli.as_str())
}

fn find_agent_for_event(agents: &[Agent], cli: AgentCli, pid: u32) -> Option<Agent> {
    agents
        .iter()
        .find(|w| w.cli == cli && w.pid == pid && w.status.is_live())
        .cloned()
}

pub struct EventProcessor {
    summarizer: TurnSummarizer,
    active_turn_sources: Mutex<HashMap<(AgentCli, u32), TurnSource>>,
    turn_generations: Mutex<HashMap<String, u64>>,
}

impl EventProcessor {
    pub fn new(summarizer: TurnSummarizer) -> Self {
        Self {
            summarizer,
            active_turn_sources: Mutex::new(HashMap::new()),
            turn_generations: Mutex::new(HashMap::new()),
        }
    }

    pub fn bump_turn_generation(&self, agent_id: &str) -> u64 {
        let mut gens = self
            .turn_generations
            .lock()
            .expect("turn generation mutex poisoned");
        let entry = gens.entry(agent_id.to_string()).or_insert(0);
        *entry += 1;
        *entry
    }

    pub fn turn_generation(&self, agent_id: &str) -> u64 {
        self.turn_generations
            .lock()
            .expect("turn generation mutex poisoned")
            .get(agent_id)
            .copied()
            .unwrap_or(0)
    }

    pub fn set_turn_source(&self, cli: AgentCli, pid: u32, source: TurnSource) {
        self.active_turn_sources
            .lock()
            .expect("turn source mutex poisoned")
            .insert((cli, pid), source);
    }

    pub fn rekey_turn_source(&self, cli: AgentCli, old_pid: u32, new_pid: u32) {
        if old_pid == new_pid {
            return;
        }
        let mut map = self
            .active_turn_sources
            .lock()
            .expect("turn source mutex poisoned");
        if let Some(source) = map.remove(&(cli, old_pid)) {
            map.entry((cli, new_pid)).or_insert(source);
        }
    }

    pub(crate) fn take_turn_source(
        &self,
        cli: AgentCli,
        pid: u32,
        fallback: Option<TurnSource>,
    ) -> TurnSource {
        let recorded = self
            .active_turn_sources
            .lock()
            .expect("turn source mutex poisoned")
            .remove(&(cli, pid));
        recorded.or(fallback).unwrap_or(TurnSource::Keyboard)
    }

    pub fn summarizer(&self) -> &TurnSummarizer {
        &self.summarizer
    }
}

impl DaemonRuntime {
    /// Applies a `AgentEvent` asynchronously, invoking `TurnSummarizer` on completed,
    /// blocked, or failed turns and routing according to ADR-0003.
    pub async fn process_agent_event(
        &self,
        event: AgentEvent,
    ) -> Result<Option<RuntimeEvent>, DaemonError> {
        let now = Utc::now().to_rfc3339();
        let agents = self.store.list_agents(false)?;

        match event {
            AgentEvent::Registered {
                cli,
                pid,
                proc_start_time,
                cwd,
                kitty_socket,
                kitty_window_id,
                session_id,
                title,
                transcript_path,
            } => {
                let all_agents = self.store.list_agents(true)?;
                let (live_agents, _interrupted_agents, archived_agents) =
                    crate::identity::partition_agents_by_lifecycle(all_agents);
                let cleaned_session_name = title
                    .as_deref()
                    .map(str::trim)
                    .map(|s| s.trim_start_matches("✦ ").trim())
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let name = default_agent_name(title.as_deref(), &cwd, cli, pid);
                let git_meta = resolve_git_metadata(&cwd);
                let id = crate::identity::AgentIdentity::from_registered(
                    cli,
                    pid,
                    proc_start_time,
                    session_id.as_deref(),
                    kitty_socket.as_deref(),
                    kitty_window_id,
                );
                let existing = crate::identity::find_matching_live_idx(&live_agents, &id)
                    .map(|idx| live_agents[idx].clone());
                if existing.is_none() && crate::identity::matches_archived(&archived_agents, &id) {
                    return Ok(None);
                }
                let is_existing = existing.is_some();
                let mut agent = existing.unwrap_or_else(|| {
                    let (repo_path, worktree_path, branch_name) = match &git_meta {
                        Some(meta) => (
                            meta.repo_path.clone(),
                            meta.worktree_path.clone(),
                            meta.branch_name.clone(),
                        ),
                        None => (cwd.clone(), None, None),
                    };
                    Agent {
                        id: format!("{}-{}", cli.as_str(), Uuid::new_v4().simple()),
                        cli,
                        name: name.clone(),
                        adopted: true,
                        pid,
                        proc_start_time,
                        kitty_socket: kitty_socket.clone(),
                        kitty_window_id,
                        session_id: session_id.clone(),
                        session_name: cleaned_session_name.clone(),
                        transcript_path: transcript_path.clone(),
                        repo_path,
                        worktree_path,
                        branch_name,
                        model: None,
                        status: AgentStatus::Idle,
                        previous_status: None,
                        attention_since: None,
                        last_summary: None,
                        needs_from_user: None,
                        pending_question: None,
                        last_turn_source: None,
                        last_cursor: None,
                        created_at: now.clone(),
                        updated_at: now.clone(),
                    }
                });

                if is_existing {
                    crate::identity::promote_live_identity(
                        &mut agent,
                        pid,
                        proc_start_time,
                        &self.events,
                    );
                }
                if let Some(meta) = git_meta {
                    agent.repo_path = meta.repo_path;
                    agent.worktree_path = meta.worktree_path;
                    agent.branch_name = meta.branch_name;
                } else if !is_existing {
                    agent.repo_path = cwd;
                }
                agent.kitty_socket = kitty_socket.or(agent.kitty_socket);
                agent.kitty_window_id = kitty_window_id.or(agent.kitty_window_id);
                agent.session_id = session_id.or(agent.session_id);
                if cleaned_session_name.is_some() {
                    agent.session_name = cleaned_session_name;
                }
                agent.transcript_path = transcript_path.or(agent.transcript_path);
                if title.is_some() && agent.adopted {
                    agent.name = name;
                }
                agent.updated_at = now;
                if is_existing {
                    if !self.store.transition_live_agent(&agent)? {
                        return Ok(None);
                    }
                } else {
                    self.store.upsert_agent(&agent)?;
                }
                self.notify_changed();
                Ok(None)
            }
            AgentEvent::TurnStarted { cli, pid, source } => {
                let Some(mut agent) = find_agent_for_event(&agents, cli, pid) else {
                    debug!(?cli, pid, "ignoring TurnStarted for unknown agent");
                    return Ok(None);
                };
                self.events.bump_turn_generation(&agent.id);
                agent.status = AgentStatus::Running;
                agent.pending_question = None;
                if let Some(src) = source {
                    agent.last_turn_source = Some(src);
                    self.events.set_turn_source(cli, pid, src);
                }
                agent.updated_at = now;
                self.store.upsert_agent(&agent)?;
                self.notify_changed();
                Ok(None)
            }
            AgentEvent::NeedsInput { cli, pid, question } => {
                let mut agent = find_agent_for_event(&agents, cli, pid).unwrap_or_else(|| {
                    ensure_placeholder_agent(cli, pid, AgentStatus::NeedsInput, &now)
                });
                let summary_gen = self.events.bump_turn_generation(&agent.id);
                agent.status = AgentStatus::NeedsInput;
                agent.pending_question = Some(question);
                agent.updated_at = now.clone();
                self.store.upsert_agent(&agent)?;

                let transcript = self.read_summary_transcript(&agent).await;
                let input =
                    build_summary_input(&agent, AttentionReason::NeedsInput, None, transcript);
                let summary = self.events.summarizer().summarize(&input).await;
                let Some(mut current) =
                    self.load_fresh_agent_for_summary(&agent.id, summary_gen)?
                else {
                    debug!(
                        agent_id = %agent.id,
                        summary_gen,
                        "discarding stale NeedsInput summary after newer agent transition"
                    );
                    return Ok(None);
                };
                current.last_summary = Some(summary.summary.clone());
                current.needs_from_user = summary.needs_from_user.clone();
                current.updated_at = Utc::now().to_rfc3339();
                self.store.upsert_agent(&current)?;
                let persisted = self.store.get_agent(&current.id)?.unwrap_or(current);

                let item = build_attention_item(
                    &persisted,
                    AttentionReason::NeedsInput,
                    &summary.summary,
                    summary.needs_from_user.clone(),
                );
                info!(
                    agent = %persisted.name,
                    agent_id = %persisted.id,
                    reason = AttentionReason::NeedsInput.as_str(),
                    summary_status = summary.status.as_str(),
                    used_fallback = summary.used_fallback,
                    transcript_excerpts = input.transcript.len(),
                    route = "attention_queue",
                    summary = %summary.summary,
                    needs_from_user = summary.needs_from_user.as_deref().unwrap_or(""),
                    "agent turn summarized and routed"
                );
                let ev = RuntimeEvent::AttentionEnqueued { item };
                self.emit_runtime_event(ev.clone());
                self.notify_changed();
                Ok(Some(ev))
            }
            AgentEvent::QuestionAnswered { cli, pid } => {
                let Some(mut agent) = find_agent_for_event(&agents, cli, pid) else {
                    return Ok(None);
                };
                self.events.bump_turn_generation(&agent.id);
                agent.pending_question = None;
                agent.needs_from_user = None;
                if agent.status == AgentStatus::NeedsInput {
                    agent.status = AgentStatus::Running;
                }
                agent.updated_at = now;
                self.store.upsert_agent(&agent)?;
                self.notify_changed();
                Ok(None)
            }
            AgentEvent::TurnCompleted {
                cli,
                pid,
                kitty_focused,
                error,
                canceled,
                session_id,
            } => {
                let mut agent = find_agent_for_event(&agents, cli, pid).unwrap_or_else(|| {
                    ensure_placeholder_agent(cli, pid, AgentStatus::Completed, &now)
                });
                let summary_gen = self.events.bump_turn_generation(&agent.id);
                if let Some(sid) = session_id {
                    agent.session_id = Some(sid);
                }

                let turn_source = self.events.take_turn_source(cli, pid, agent.last_turn_source);
                agent.last_turn_source = Some(turn_source);
                agent.pending_question = None;

                let has_error = error.as_deref().is_some_and(|e| !e.trim().is_empty());
                let (next_status, reason) = if has_error {
                    (AgentStatus::Failed, AttentionReason::Failed)
                } else {
                    (AgentStatus::Completed, AttentionReason::Completed)
                };
                agent.status = next_status;
                agent.updated_at = now.clone();
                self.store.upsert_agent(&agent)?;

                let transcript = self.read_summary_transcript(&agent).await;
                let input = build_summary_input(&agent, reason, error.clone(), transcript);
                let summary = self.events.summarizer().summarize(&input).await;
                let Some(mut current) =
                    self.load_fresh_agent_for_summary(&agent.id, summary_gen)?
                else {
                    debug!(
                        agent_id = %agent.id,
                        summary_gen,
                        "discarding stale TurnCompleted summary after newer agent transition"
                    );
                    return Ok(None);
                };
                let (resolved_status, resolved_reason) =
                    resolve_turn_completed_status(has_error, summary.status, next_status, reason);
                current.status = resolved_status;
                current.last_summary = Some(summary.summary.clone());
                current.needs_from_user = summary.needs_from_user.clone();
                current.updated_at = Utc::now().to_rfc3339();
                self.store.upsert_agent(&current)?;
                let persisted = self.store.get_agent(&current.id)?.unwrap_or(current);

                let resolved_kitty_focused = match kitty_focused {
                    Some(focused) => Some(focused),
                    None => self.backend.is_agent_focused(&persisted).await,
                };

                // ADR-0003 routing:
                // Keyboard-initiated normal completion in a focused Kitty window
                // -> silent context sync ONLY (do NOT enqueue Attention Queue).
                // Voice-dispatched, unfocused, needs_input, or failed
                // -> enqueue Attention Queue.
                let is_silent_keyboard_completion = !canceled
                    && !has_error
                    && turn_source == TurnSource::Keyboard
                    && resolved_kitty_focused == Some(true)
                    && resolved_reason == AttentionReason::Completed;

                let item = build_attention_item(
                    &persisted,
                    resolved_reason,
                    &summary.summary,
                    summary.needs_from_user.clone(),
                );

                let ev = if is_silent_keyboard_completion {
                    let text = format_silent_context_sync(
                        &persisted.name,
                        &summary.summary,
                        summary.needs_from_user.as_deref(),
                    );
                    let _ = self.store.append_orchestrator_message(&OrchestratorMessage {
                        id: format!("sync-{}", Uuid::new_v4().simple()),
                        role: OrchestratorRole::System,
                        text: text.clone(),
                        tool_name: None,
                        tool_ok: None,
                        provider: None,
                        created_at: persisted.updated_at.clone(),
                        updated_at: persisted.updated_at.clone(),
                    });
                    RuntimeEvent::SilentContextSync {
                        agent_id: persisted.id.clone(),
                        agent_name: persisted.name.clone(),
                        text,
                    }
                } else {
                    RuntimeEvent::AttentionEnqueued { item }
                };

                info!(
                    agent = %persisted.name,
                    agent_id = %persisted.id,
                    turn_source = ?turn_source,
                    kitty_focused = ?resolved_kitty_focused,
                    canceled,
                    has_error,
                    reason = resolved_reason.as_str(),
                    summary_status = summary.status.as_str(),
                    used_fallback = summary.used_fallback,
                    transcript_excerpts = input.transcript.len(),
                    route = if is_silent_keyboard_completion {
                        "silent_context_sync"
                    } else {
                        "attention_queue"
                    },
                    summary = %summary.summary,
                    needs_from_user = summary.needs_from_user.as_deref().unwrap_or(""),
                    "agent turn summarized and routed"
                );

                self.emit_runtime_event(ev.clone());
                self.notify_changed();
                Ok(Some(ev))
            }
            AgentEvent::Shutdown { cli, pid, clean } => {
                let Some(mut agent) = find_agent_for_event(&agents, cli, pid) else {
                    return Ok(None);
                };
                self.events.bump_turn_generation(&agent.id);
                let changed = if clean {
                    mark_agent_archived(&self.store, &mut agent, &now)?;
                    true
                } else {
                    mark_agent_interrupted(&self.store, &mut agent, &now)?
                };
                self.events.take_turn_source(cli, pid, None);
                if changed {
                    self.notify_changed();
                }
                Ok(None)
            }
        }
    }

    /// Pull-based Attention Queue evaluation:
    /// - Excludes the currently focused Agent from "next" candidates while keeping it queued.
    /// - 0 other candidates -> `TurnBoundaryDecision::None` with running Agent summaries and whether the focused Agent is still open and waiting.
    /// - 1 or more other candidates -> shifts both logical Focus and visual presentation immediately to the highest-priority (first) waiting Agent, returning `TurnBoundaryDecision::FocusNext`.
    pub async fn drain_attention_queue(
        &self,
    ) -> Result<(TurnBoundaryDecision, Option<String>), DaemonError> {
        let decision = evaluate_turn_boundary(&self.store)?;
        let mut pending_by_agent: HashMap<String, PendingQuestion> = HashMap::new();
        let collect_pending = |agent_id: &str,
                               reason: AttentionReason,
                               map: &mut HashMap<String, PendingQuestion>| {
            if reason == AttentionReason::NeedsInput
                && let Ok(Some(agent)) = self.store.get_agent(agent_id)
                && let Some(pq) = agent.pending_question
            {
                map.insert(agent_id.to_string(), pq);
            }
        };
        match &decision {
            TurnBoundaryDecision::None { .. } => {}
            TurnBoundaryDecision::FocusNext { candidate } => {
                collect_pending(&candidate.agent_id, candidate.reason, &mut pending_by_agent);
                self.switch_focus(&candidate.agent_id).await?;
            }
        }
        let prompt = format_turn_boundary_prompt_with_questions(&decision, &pending_by_agent);

        if !matches!(decision, TurnBoundaryDecision::None { .. }) {
            self.emit_runtime_event(RuntimeEvent::TurnBoundary {
                decision: decision.clone(),
                prompt: prompt.clone(),
            });
            self.notify_changed();
        }

        Ok((decision, prompt))
    }

    /// Marks the active turn source for `(cli, pid)` (used by Orchestrator dispatch).
    pub fn record_turn_source(&self, cli: AgentCli, pid: u32, source: TurnSource) {
        self.events.set_turn_source(cli, pid, source);
    }

    pub(crate) fn bump_turn_generation(&self, agent_id: &str) -> u64 {
        self.events.bump_turn_generation(agent_id)
    }

    fn load_fresh_agent_for_summary(
        &self,
        agent_id: &str,
        expected_gen: u64,
    ) -> Result<Option<Agent>, DaemonError> {
        if self.events.turn_generation(agent_id) != expected_gen {
            return Ok(None);
        }
        let Some(current) = self.store.get_agent(agent_id)? else {
            return Ok(None);
        };
        if matches!(
            current.status,
            AgentStatus::Archived | AgentStatus::Interrupted | AgentStatus::Running
        ) {
            return Ok(None);
        }
        Ok(Some(current))
    }

    /// Subscribes to semantic runtime events (`SilentContextSync`, `AttentionEnqueued`, `TurnBoundary`).
    pub fn subscribe_events(&self) -> tokio::sync::broadcast::Receiver<RuntimeEvent> {
        self.event_tx.subscribe()
    }

    async fn read_summary_transcript(&self, agent: &Agent) -> Vec<TranscriptExcerpt> {
        match self
            .backend
            .read_context(agent, SUMMARY_TRANSCRIPT_TAIL_LIMIT)
            .await
        {
            Ok(AgentContext::Transcript { entries, .. }) => {
                let excerpts: Vec<TranscriptExcerpt> = entries
                    .into_iter()
                    .filter_map(|entry| {
                        let role = match entry.role {
                            TranscriptRole::User => "user",
                            TranscriptRole::Assistant => "assistant",
                            TranscriptRole::ToolCall => "tool_call",
                            TranscriptRole::ToolResult => "tool_result",
                        };
                        let text = entry.text.trim();
                        if text.is_empty() {
                            None
                        } else {
                            Some(TranscriptExcerpt {
                                role: role.to_string(),
                                text: text.to_string(),
                            })
                        }
                    })
                    .collect();
                if !excerpts.is_empty() {
                    return excerpts;
                }
            }
            Ok(AgentContext::ScreenText { text }) => {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    return vec![TranscriptExcerpt {
                        role: "assistant".to_string(),
                        text: trimmed.to_string(),
                    }];
                }
            }
            Err(_) => {}
        }

        Vec::new()
    }

    fn emit_runtime_event(&self, event: RuntimeEvent) {
        let _ = self.event_tx.send(event);
    }
}

fn ensure_placeholder_agent(cli: AgentCli, pid: u32, status: AgentStatus, now: &str) -> Agent {
    Agent {
        id: format!("{}-{}", cli.as_str(), Uuid::new_v4().simple()),
        cli,
        name: format!("{}-{pid}", cli.as_str()),
        adopted: true,
        pid,
        proc_start_time: None,
        kitty_socket: None,
        kitty_window_id: None,
        session_id: None,
        session_name: None,
        transcript_path: None,
        repo_path: PathBuf::from("."),
        worktree_path: None,
        branch_name: None,
        model: None,
        status,
        previous_status: None,
        attention_since: None,
        last_summary: None,
        needs_from_user: None,
        pending_question: None,
        last_turn_source: None,
        last_cursor: None,
        created_at: now.to_string(),
        updated_at: now.to_string(),
    }
}

fn resolve_turn_completed_status(
    has_error: bool,
    summary_status: AttentionReason,
    fallback_status: AgentStatus,
    fallback_reason: AttentionReason,
) -> (AgentStatus, AttentionReason) {
    if has_error {
        return (AgentStatus::Failed, AttentionReason::Failed);
    }
    match summary_status {
        AttentionReason::Failed => (AgentStatus::Failed, AttentionReason::Failed),
        AttentionReason::NeedsInput => (AgentStatus::NeedsInput, AttentionReason::NeedsInput),
        AttentionReason::Completed => (AgentStatus::Completed, AttentionReason::Completed),
        AttentionReason::Interrupted | AttentionReason::Idle => (fallback_status, fallback_reason),
    }
}

fn build_attention_item(
    agent: &Agent,
    reason: AttentionReason,
    summary: &str,
    needs_from_user: Option<String>,
) -> AttentionItem {
    let created_at = agent
        .attention_since
        .clone()
        .unwrap_or_else(|| agent.updated_at.clone());
    AttentionItem {
        id: format!("att-{}", agent.id),
        agent_id: agent.id.clone(),
        agent_name: agent.name.clone(),
        reason,
        summary: summary.to_string(),
        needs_from_user,
        created_at,
        updated_at: agent.updated_at.clone(),
    }
}

/// Archives an Agent, clears its pending question and previous status, and clears
/// logical Focus if this Agent was focused.
/// Live handle fields are preserved so reconciliation does not re-adopt it.
pub(crate) fn mark_agent_archived(
    store: &hypersession_core::Store,
    agent: &mut Agent,
    now: &str,
) -> Result<(), DaemonError> {
    agent.status = AgentStatus::Archived;
    agent.previous_status = None;
    agent.attention_since = None;
    agent.pending_question = None;
    agent.updated_at = now.to_string();
    store.upsert_agent(agent)?;
    if store.get_focus()?.as_deref() == Some(agent.id.as_str()) {
        store.set_focus(None)?;
    }
    Ok(())
}

/// Transitions a live Agent to `Interrupted`, preserving its prior status and clearing
/// pending question and live terminal handles. Returns `Ok(false)` if the row is missing
/// or already `Archived`/`Interrupted`.
pub(crate) fn mark_agent_interrupted(
    store: &hypersession_core::Store,
    agent: &mut Agent,
    now: &str,
) -> Result<bool, DaemonError> {
    agent.previous_status = Some(agent.status);
    agent.status = AgentStatus::Interrupted;
    agent.pending_question = None;
    agent.kitty_socket = None;
    agent.kitty_window_id = None;
    agent.proc_start_time = None;
    agent.updated_at = now.to_string();
    store.transition_live_agent(agent).map_err(Into::into)
}

pub fn pending_question_text(q: &PendingQuestion) -> String {
    q.question.clone()
}
