use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;

use chrono::Utc;
use hypersession_core::{
    AttentionItem, AttentionReason, OrchestratorMessage, OrchestratorRole, PendingQuestion,
    SummaryInput, TranscriptExcerpt, TurnBoundaryDecision, TurnSource, TurnSummarizer, Worker,
    WorkerCli, WorkerEvent, WorkerStatus, evaluate_turn_boundary, format_silent_context_sync,
    format_turn_boundary_prompt,
};
use hypersession_terminal::{TranscriptRole, read_transcript_tail, resolve_git_metadata};
use tracing::debug;
use uuid::Uuid;

use crate::dispatch::resolve_transcript_path;
use crate::{DaemonError, DaemonRuntime};

const SUMMARY_TRANSCRIPT_TAIL_LIMIT: usize = 8;

/// Events broadcast to runtime subscribers (e.g. voice orchestrator, TUI) when
/// worker lifecycle events produce silent context syncs or attention updates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeEvent {
    SilentContextSync {
        worker_id: String,
        worker_name: String,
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
/// reading the worker's last known summary or pending question text.
pub fn build_summary_input(
    worker: &Worker,
    reason: AttentionReason,
    error_message: Option<String>,
    transcript: Vec<TranscriptExcerpt>,
) -> SummaryInput {
    let pending_question_text = worker.pending_question.as_ref().map(|q| {
        if q.options.is_empty() {
            q.question.clone()
        } else {
            let opts = q
                .options
                .iter()
                .map(|o| o.label.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            format!("{} [options: {opts}]", q.question)
        }
    });

    let mut excerpts = transcript;
    if excerpts.is_empty()
        && let Some(prev) = worker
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
        worker_name: worker.name.clone(),
        reason,
        pending_question_text,
        error_message,
        transcript: excerpts,
    }
}

fn default_worker_name(title: Option<&str>, cwd: &Path, cli: WorkerCli, pid: u32) -> String {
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

fn find_worker_for_event(workers: &[Worker], cli: WorkerCli, pid: u32) -> Option<Worker> {
    workers
        .iter()
        .find(|w| w.cli == cli && w.pid == pid && w.status != WorkerStatus::Archived)
        .cloned()
}

pub struct EventProcessor {
    summarizer: TurnSummarizer,
    active_turn_sources: Mutex<HashMap<(WorkerCli, u32), TurnSource>>,
}

impl EventProcessor {
    pub fn new(summarizer: TurnSummarizer) -> Self {
        Self {
            summarizer,
            active_turn_sources: Mutex::new(HashMap::new()),
        }
    }

    pub fn set_turn_source(&self, cli: WorkerCli, pid: u32, source: TurnSource) {
        self.active_turn_sources
            .lock()
            .expect("turn source mutex poisoned")
            .insert((cli, pid), source);
    }

    fn take_turn_source(&self, cli: WorkerCli, pid: u32, fallback: Option<TurnSource>) -> TurnSource {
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
    /// Applies a `WorkerEvent` asynchronously, invoking `TurnSummarizer` on completed,
    /// blocked, or failed turns and routing according to ADR-0003.
    pub async fn process_worker_event(
        &self,
        event: WorkerEvent,
    ) -> Result<Option<RuntimeEvent>, DaemonError> {
        let now = Utc::now().to_rfc3339();
        let workers = self.store.list_workers(false)?;

        match event {
            WorkerEvent::Registered {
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
                let name = default_worker_name(title.as_deref(), &cwd, cli, pid);
                let git_meta = resolve_git_metadata(&cwd);
                let existing = find_worker_for_event(&workers, cli, pid);
                let is_existing = existing.is_some();
                let mut worker = existing.unwrap_or_else(|| {
                    let (repo_path, worktree_path, branch_name) = match &git_meta {
                        Some(meta) => (
                            meta.repo_path.clone(),
                            meta.worktree_path.clone(),
                            meta.branch_name.clone(),
                        ),
                        None => (cwd.clone(), None, None),
                    };
                    Worker {
                        id: format!("{}-{}", cli.as_str(), Uuid::new_v4().simple()),
                        cli,
                        name: name.clone(),
                        adopted: true,
                        pid,
                        proc_start_time,
                        kitty_socket: kitty_socket.clone(),
                        kitty_window_id,
                        session_id: session_id.clone(),
                        transcript_path: transcript_path.clone(),
                        repo_path,
                        worktree_path,
                        branch_name,
                        model: None,
                        status: WorkerStatus::Idle,
                        last_summary: None,
                        needs_from_user: None,
                        pending_question: None,
                        last_turn_source: None,
                        last_cursor: None,
                        created_at: now.clone(),
                        updated_at: now.clone(),
                    }
                });

                worker.proc_start_time = proc_start_time.or(worker.proc_start_time);
                if let Some(meta) = git_meta {
                    worker.repo_path = meta.repo_path;
                    worker.worktree_path = meta.worktree_path;
                    worker.branch_name = meta.branch_name;
                } else if !is_existing {
                    worker.repo_path = cwd;
                }
                worker.kitty_socket = kitty_socket.or(worker.kitty_socket);
                worker.kitty_window_id = kitty_window_id.or(worker.kitty_window_id);
                worker.session_id = session_id.or(worker.session_id);
                worker.transcript_path = transcript_path.or(worker.transcript_path);
                if title.is_some() {
                    worker.name = name;
                }
                worker.updated_at = now;
                self.store.upsert_worker(&worker)?;
                self.notify_changed();
                Ok(None)
            }
            WorkerEvent::TurnStarted { cli, pid, source } => {
                let Some(mut worker) = find_worker_for_event(&workers, cli, pid) else {
                    debug!(?cli, pid, "ignoring TurnStarted for unknown worker");
                    return Ok(None);
                };
                worker.status = WorkerStatus::Running;
                worker.pending_question = None;
                if let Some(src) = source {
                    worker.last_turn_source = Some(src);
                    self.events.set_turn_source(cli, pid, src);
                }
                worker.updated_at = now;
                self.store.upsert_worker(&worker)?;
                self.notify_changed();
                Ok(None)
            }
            WorkerEvent::NeedsInput { cli, pid, question } => {
                let mut worker = find_worker_for_event(&workers, cli, pid).unwrap_or_else(|| {
                    ensure_placeholder_worker(cli, pid, WorkerStatus::NeedsInput, &now)
                });
                worker.status = WorkerStatus::NeedsInput;
                worker.pending_question = Some(question);
                worker.updated_at = now.clone();
                self.store.upsert_worker(&worker)?;

                let transcript = self.read_summary_transcript(&worker).await;
                let input =
                    build_summary_input(&worker, AttentionReason::NeedsInput, None, transcript);
                let summary = self.events.summarizer().summarize(&input).await;
                worker.last_summary = Some(summary.summary.clone());
                worker.needs_from_user = summary.needs_from_user.clone();
                worker.updated_at = Utc::now().to_rfc3339();
                self.store.upsert_worker(&worker)?;

                let item = enqueue_attention(&self.store, &worker, AttentionReason::NeedsInput, &summary.summary, summary.needs_from_user.clone())?;
                let ev = RuntimeEvent::AttentionEnqueued { item };
                self.emit_runtime_event(ev.clone());
                self.notify_changed();
                Ok(Some(ev))
            }
            WorkerEvent::QuestionAnswered { cli, pid } => {
                let Some(mut worker) = find_worker_for_event(&workers, cli, pid) else {
                    return Ok(None);
                };
                worker.pending_question = None;
                worker.needs_from_user = None;
                if worker.status == WorkerStatus::NeedsInput {
                    worker.status = WorkerStatus::Running;
                }
                worker.updated_at = now;
                self.store.upsert_worker(&worker)?;
                let _ = self.store.remove_attention_for_worker(&worker.id)?;
                self.notify_changed();
                Ok(None)
            }
            WorkerEvent::TurnCompleted {
                cli,
                pid,
                kitty_focused,
                error,
                canceled,
                session_id,
            } => {
                let mut worker = find_worker_for_event(&workers, cli, pid).unwrap_or_else(|| {
                    ensure_placeholder_worker(cli, pid, WorkerStatus::Completed, &now)
                });
                if let Some(sid) = session_id {
                    worker.session_id = Some(sid);
                }

                let turn_source = self.events.take_turn_source(cli, pid, worker.last_turn_source);
                worker.last_turn_source = Some(turn_source);
                worker.pending_question = None;

                let has_error = error.as_deref().is_some_and(|e| !e.trim().is_empty());
                let (next_status, reason) = if has_error {
                    (WorkerStatus::Failed, AttentionReason::Failed)
                } else {
                    (WorkerStatus::Completed, AttentionReason::Completed)
                };
                worker.status = next_status;
                worker.updated_at = now.clone();
                self.store.upsert_worker(&worker)?;

                let transcript = self.read_summary_transcript(&worker).await;
                let input = build_summary_input(&worker, reason, error.clone(), transcript);
                let summary = self.events.summarizer().summarize(&input).await;
                worker.last_summary = Some(summary.summary.clone());
                worker.needs_from_user = summary.needs_from_user.clone();
                worker.updated_at = Utc::now().to_rfc3339();
                self.store.upsert_worker(&worker)?;

                let resolved_kitty_focused = match kitty_focused {
                    Some(focused) => Some(focused),
                    None => self.query_worker_kitty_focused(&worker).await,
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
                    && summary.status == AttentionReason::Completed;

                let ev = if is_silent_keyboard_completion {
                    let text = format_silent_context_sync(
                        &worker.name,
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
                        created_at: worker.updated_at.clone(),
                        updated_at: worker.updated_at.clone(),
                    });
                    RuntimeEvent::SilentContextSync {
                        worker_id: worker.id.clone(),
                        worker_name: worker.name.clone(),
                        text,
                    }
                } else {
                    let item = enqueue_attention(
                        &self.store,
                        &worker,
                        summary.status,
                        &summary.summary,
                        summary.needs_from_user.clone(),
                    )?;
                    RuntimeEvent::AttentionEnqueued { item }
                };

                self.emit_runtime_event(ev.clone());
                self.notify_changed();
                Ok(Some(ev))
            }
            WorkerEvent::Shutdown { cli, pid } => {
                let Some(mut worker) = find_worker_for_event(&workers, cli, pid) else {
                    return Ok(None);
                };
                worker.status = WorkerStatus::Archived;
                worker.pending_question = None;
                worker.updated_at = now;
                self.store.upsert_worker(&worker)?;
                let _ = self.store.remove_attention_for_worker(&worker.id)?;
                self.events.take_turn_source(cli, pid, None);
                self.notify_changed();
                Ok(None)
            }
        }
    }

    /// Evaluates the Attention Queue at a Turn Boundary:
    /// - 0 waiting -> `TurnBoundaryDecision::None`
    /// - 1 waiting -> auto-Focus (SQLite + Kitty `focus_window`) and dequeue
    /// - >1 waiting -> `Briefing` of every waiting Worker while keeping Focus unchanged
    pub async fn drain_attention_queue(
        &self,
    ) -> Result<(TurnBoundaryDecision, Option<String>), DaemonError> {
        let decision = evaluate_turn_boundary(&self.store)?;
        let prompt = format_turn_boundary_prompt(&decision);

        if let TurnBoundaryDecision::AutoFocus { ref item } = decision
            && let Some(worker) = self.store.get_worker(&item.worker_id)?
            && let (Some(sock), Some(wid)) = (&worker.kitty_socket, worker.kitty_window_id)
        {
            let _ = self.transport.focus_window(sock, wid).await;
        }

        if !matches!(decision, TurnBoundaryDecision::None) {
            self.emit_runtime_event(RuntimeEvent::TurnBoundary {
                decision: decision.clone(),
                prompt: prompt.clone(),
            });
            self.notify_changed();
        }

        Ok((decision, prompt))
    }

    /// Marks the active turn source for `(cli, pid)` (used by Orchestrator dispatch).
    pub fn record_turn_source(&self, cli: WorkerCli, pid: u32, source: TurnSource) {
        self.events.set_turn_source(cli, pid, source);
    }

    /// Subscribes to semantic runtime events (`SilentContextSync`, `AttentionEnqueued`, `TurnBoundary`).
    pub fn subscribe_events(&self) -> tokio::sync::broadcast::Receiver<RuntimeEvent> {
        self.event_tx.subscribe()
    }

    async fn read_summary_transcript(&self, worker: &Worker) -> Vec<TranscriptExcerpt> {
        if let Some(path) = resolve_transcript_path(worker)
            && let Ok(entries) =
                read_transcript_tail(worker.cli, &path, SUMMARY_TRANSCRIPT_TAIL_LIMIT)
        {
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

        if let (Some(sock), Some(wid)) = (&worker.kitty_socket, worker.kitty_window_id)
            && let Ok(screen) = self.transport.get_text(sock, wid, 40).await
        {
            let trimmed = screen.trim();
            if !trimmed.is_empty() {
                return vec![TranscriptExcerpt {
                    role: "assistant".to_string(),
                    text: trimmed.to_string(),
                }];
            }
        }

        Vec::new()
    }

    async fn query_worker_kitty_focused(&self, worker: &Worker) -> Option<bool> {
        let (Some(sock), Some(wid)) = (&worker.kitty_socket, worker.kitty_window_id) else {
            return None;
        };
        let windows = self.transport.list_windows(sock).await.ok()?;
        windows
            .into_iter()
            .find(|w| w.window_id == wid)
            .map(|w| w.is_focused)
    }

    fn emit_runtime_event(&self, event: RuntimeEvent) {
        let _ = self.event_tx.send(event);
    }
}

fn ensure_placeholder_worker(cli: WorkerCli, pid: u32, status: WorkerStatus, now: &str) -> Worker {
    Worker {
        id: format!("{}-{}", cli.as_str(), Uuid::new_v4().simple()),
        cli,
        name: format!("{}-{pid}", cli.as_str()),
        adopted: true,
        pid,
        proc_start_time: None,
        kitty_socket: None,
        kitty_window_id: None,
        session_id: None,
        transcript_path: None,
        repo_path: PathBuf::from("."),
        worktree_path: None,
        branch_name: None,
        model: None,
        status,
        last_summary: None,
        needs_from_user: None,
        pending_question: None,
        last_turn_source: None,
        last_cursor: None,
        created_at: now.to_string(),
        updated_at: now.to_string(),
    }
}

fn enqueue_attention(
    store: &hypersession_core::Store,
    worker: &Worker,
    reason: AttentionReason,
    summary: &str,
    needs_from_user: Option<String>,
) -> Result<AttentionItem, DaemonError> {
    let now = Utc::now().to_rfc3339();
    let item = AttentionItem {
        id: format!("att-{}", Uuid::new_v4().simple()),
        worker_id: worker.id.clone(),
        worker_name: worker.name.clone(),
        reason,
        summary: summary.to_string(),
        needs_from_user,
        created_at: now.clone(),
        updated_at: now,
    };
    store.upsert_attention(&item)?;
    Ok(item)
}

pub fn pending_question_text(q: &PendingQuestion) -> String {
    q.question.clone()
}
