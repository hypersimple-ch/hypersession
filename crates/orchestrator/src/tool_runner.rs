use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use hypersession_core::{
    Agent, AgentStatus, DEFAULT_MAX_CLARIFICATION_ROUNDS, PromptAgentContext,
    PromptClarificationMode, PromptDialogueRole, PromptDialogueTurn, PromptGateInput,
    PromptGateOutcome, PromptRefinementMode, TurnSummarizer,
};
use hypersession_daemon::DaemonRuntime;
use hypersession_tools::{ToolContext, ToolProgressEvent, ToolRegistry, ToolTranscriptPolicy};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{debug, info};

use crate::transcript_buffer::{TranscriptBuffer, TranscriptWatermark};

const DISPATCH_DEDUP_WINDOW: Duration = Duration::from_secs(5);
const SHORT_STEER_FOLLOWUP_MAX_WORDS: usize = 12;
const NEEDS_CLARIFICATION_STATUS: &str = "needs_clarification";

struct InFlightTool {
    cancel_tx: watch::Sender<bool>,
    cancelled: bool,
    changes_focus: bool,
    done_rx: watch::Receiver<bool>,
    _task: JoinHandle<()>,
}

pub(crate) struct ToolCompletion {
    pub(crate) call_id: String,
    pub(crate) name: String,
    pub(crate) arguments: Value,
    pub(crate) dispatched_message: Option<String>,
    pub(crate) output: Value,
    pub(crate) cancelled: bool,
    pub(crate) transcript_watermark: Option<TranscriptWatermark>,
    pub(crate) clear_transcript_on_error: bool,
    pub(crate) inline_create_clarification: bool,
}

pub(crate) enum CompletedToolOutcome {
    Cancelled {
        call_id: String,
        name: String,
    },
    Completed {
        call_id: String,
        name: String,
        ok: bool,
        log_text: String,
        output: Value,
    },
}

#[derive(Debug, Clone)]
struct RecentDispatch {
    agent_id: String,
    mode: String,
    raw_message_norm: String,
    dispatched_message_norm: String,
    output: Value,
    recorded_at: Instant,
}

enum ToolTranscriptPlan {
    None,
    ClearOnly {
        watermark: TranscriptWatermark,
        clear_on_error: bool,
    },
    Refine {
        mode: PromptRefinementMode,
        target_field: &'static str,
        summarizer: TurnSummarizer,
        dialogue: Vec<PromptDialogueTurn>,
        watermark: Option<TranscriptWatermark>,
        clear_on_needs_clarification: bool,
        runtime: Arc<DaemonRuntime>,
        clarification_round: u8,
    },
    /// Defers `is_dispatch_answering_question` until in-flight Focus-changing
    /// tools complete so Focus-dependent question detection uses fresh state.
    DeferredDispatch {
        runtime: Arc<DaemonRuntime>,
        summarizer: TurnSummarizer,
        dialogue: Vec<PromptDialogueTurn>,
        watermark: TranscriptWatermark,
        initial_focus: Option<String>,
        clarification_round: u8,
    },
}

pub(crate) fn is_active_focus_switch(previous: Option<&str>, next: Option<&str>) -> bool {
    matches!((previous, next), (Some(prev), Some(next_id)) if prev != next_id)
}

/// Manages in-flight tool execution, Focus-wait ordering, prompt refinement,
/// dispatch deduplication, and completion handling behind `ToolRegistry` policies.
#[derive(Default)]
pub(crate) struct ToolRunner {
    in_flight_tools: HashMap<String, InFlightTool>,
    last_dispatch: Option<RecentDispatch>,
    clarification_rounds: HashMap<String, u8>,
    pending_inline_create_clarifications: Arc<AtomicUsize>,
}

impl ToolRunner {
    pub(crate) fn in_flight_count(&self) -> usize {
        self.in_flight_tools.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.in_flight_tools.is_empty()
    }

    pub(crate) fn clear_last_dispatch(&mut self) {
        self.last_dispatch = None;
    }

    pub(crate) fn clear_clarification_rounds(&mut self) {
        self.clarification_rounds.clear();
    }

    pub(crate) fn reset_dispatch_state(&mut self) {
        self.last_dispatch = None;
        self.clarification_rounds.clear();
    }

    pub(crate) fn has_pending_inline_create_clarification(&self) -> bool {
        self.pending_inline_create_clarifications
            .load(Ordering::Acquire)
            > 0
    }

    pub(crate) fn cancel_all(&mut self) {
        for (_, mut entry) in self.in_flight_tools.drain() {
            entry.cancelled = true;
            let _ = entry.cancel_tx.send(true);
        }
    }

    pub(crate) fn cancel_ids(&mut self, ids: &[String]) {
        for id in ids {
            if let Some(entry) = self.in_flight_tools.get_mut(id) {
                entry.cancelled = true;
                let _ = entry.cancel_tx.send(true);
            }
        }
    }

    pub(crate) fn match_duplicate_dispatch(
        &mut self,
        name: &str,
        arguments: &Value,
        registry: &ToolRegistry,
        runtime: &DaemonRuntime,
        has_user_speech: bool,
    ) -> Option<(String, Value)> {
        if !registry.deduplicates_dispatch(name)
            || has_user_speech
            || has_structured_question_args(arguments)
        {
            return None;
        }
        let raw_message = arguments.get("message").and_then(Value::as_str)?;
        let norm = normalize_dispatch_message(raw_message);
        if norm.is_empty() {
            return None;
        }
        let recent = self.last_dispatch.as_ref()?;
        if recent.recorded_at.elapsed() > DISPATCH_DEDUP_WINDOW {
            self.last_dispatch = None;
            return None;
        }
        let mode = dispatch_mode_str(arguments);
        if mode != recent.mode {
            return None;
        }
        let agent_arg = arguments.get("agent").and_then(Value::as_str);
        let resolved_id = runtime.find_target_agent(agent_arg).map(|a| a.id);
        if resolved_id.as_deref() != Some(recent.agent_id.as_str()) {
            return None;
        }
        if norm != recent.raw_message_norm && norm != recent.dispatched_message_norm {
            return None;
        }
        let mut output = recent.output.clone();
        if let Some(obj) = output.as_object_mut() {
            obj.insert("already_dispatched".to_string(), Value::Bool(true));
        }
        Some((recent.agent_id.clone(), output))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn_tool_call(
        &mut self,
        call_id: String,
        name: String,
        mut arguments: Value,
        registry: Arc<ToolRegistry>,
        runtime: Arc<DaemonRuntime>,
        transcript_buffer: &mut TranscriptBuffer,
        tool_done_tx: mpsc::UnboundedSender<ToolCompletion>,
        progress_tx: mpsc::Sender<ToolProgressEvent>,
    ) {
        registry.normalize_args(&name, &mut arguments);
        let pending_focus_waits: Vec<watch::Receiver<bool>> =
            if registry.waits_for_focus_changes(&name) {
                self.in_flight_tools
                    .values()
                    .filter(|t| t.changes_focus && !t.cancelled)
                    .map(|t| t.done_rx.clone())
                    .collect()
            } else {
                Vec::new()
            };
        let changes_focus = registry.changes_focus(&name, &arguments);
        let deduplicates = registry.deduplicates_dispatch(&name);
        let initial_round = runtime
            .find_target_agent(arguments.get("agent").and_then(Value::as_str))
            .and_then(|a| self.clarification_rounds.get(&a.id).copied())
            .unwrap_or(0);
        let transcript_plan = plan_tool_transcript(
            registry.transcript_policy(&name, &arguments),
            &arguments,
            &runtime,
            transcript_buffer,
            !pending_focus_waits.is_empty(),
            changes_focus,
            initial_round,
        );

        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (done_tx, done_rx) = watch::channel(false);
        let ctx = ToolContext::new(name.clone(), Some(cancel_rx), Some(progress_tx));
        let call_id_task = call_id.clone();
        let name_task = name.clone();
        let mut cancel_rx_check = cancel_tx.subscribe();
        let pending_inline_create_clarifications =
            self.pending_inline_create_clarifications.clone();

        let task = tokio::spawn(async move {
            let args_for_log = arguments.clone();
            if !pending_focus_waits.is_empty()
                && !wait_for_focus_tools(pending_focus_waits, &mut cancel_rx_check).await
            {
                send_cancelled_completion(
                    &done_tx,
                    &tool_done_tx,
                    call_id_task,
                    name_task,
                    args_for_log,
                );
                return;
            }
            let (transcript_watermark, clear_transcript_on_error) = match transcript_plan {
                ToolTranscriptPlan::None => (None, false),
                ToolTranscriptPlan::ClearOnly {
                    watermark,
                    clear_on_error,
                } => (Some(watermark), clear_on_error),
                ToolTranscriptPlan::Refine {
                    mode,
                    target_field,
                    summarizer,
                    dialogue,
                    watermark,
                    clear_on_needs_clarification,
                    runtime,
                    clarification_round,
                } => {
                    let target_agent = if matches!(
                        mode,
                        PromptRefinementMode::Dispatch | PromptRefinementMode::Skill { .. }
                    ) {
                        runtime.find_target_agent(arguments.get("agent").and_then(Value::as_str))
                    } else {
                        None
                    };
                    match run_gate_step(GateStepRequest {
                        summarizer: &summarizer,
                        mode,
                        dialogue,
                        target_field,
                        arguments: &mut arguments,
                        args_for_log: &args_for_log,
                        target_agent: target_agent.as_ref(),
                        clarification_round,
                        runtime: &runtime,
                        registry: &registry,
                        ctx: &ctx,
                        done_tx: &done_tx,
                        tool_done_tx: &tool_done_tx,
                        cancel_rx: &cancel_rx_check,
                        call_id: &call_id_task,
                        tool: &name_task,
                        watermark,
                        clear_on_needs_clarification,
                        pending_inline_create_clarifications: &pending_inline_create_clarifications,
                    })
                    .await
                    {
                        Some(pair) => pair,
                        None => return,
                    }
                }
                ToolTranscriptPlan::DeferredDispatch {
                    runtime,
                    summarizer,
                    dialogue,
                    watermark,
                    initial_focus,
                    clarification_round,
                } => {
                    let current_focus = runtime.store().get_focus().ok().flatten();
                    let focus_switched = is_active_focus_switch(
                        initial_focus.as_deref(),
                        current_focus.as_deref(),
                    );
                    if is_dispatch_answering_question(&arguments, &runtime) {
                        debug!(
                            call_id = %call_id_task,
                            tool = %name_task,
                            reason = "answering_question",
                            "skipped prompt refinement"
                        );
                        (Some(watermark), false)
                    } else {
                        let (dialogue, clarification_round, clear_on_needs_clarification) =
                            if focus_switched {
                                debug!(
                                    call_id = %call_id_task,
                                    tool = %name_task,
                                    previous_focus = initial_focus.as_deref().unwrap_or(""),
                                    next_focus = current_focus.as_deref().unwrap_or(""),
                                    "discarding stale transcript snapshot after active Agent Focus switch; still running Gate"
                                );
                                (Vec::new(), 0, true)
                            } else {
                                (dialogue, clarification_round, false)
                            };
                        let target_agent = runtime
                            .find_target_agent(arguments.get("agent").and_then(Value::as_str));
                        match run_gate_step(GateStepRequest {
                            summarizer: &summarizer,
                            mode: PromptRefinementMode::Dispatch,
                            dialogue,
                            target_field: "message",
                            arguments: &mut arguments,
                            args_for_log: &args_for_log,
                            target_agent: target_agent.as_ref(),
                            clarification_round,
                            runtime: &runtime,
                            registry: &registry,
                            ctx: &ctx,
                            done_tx: &done_tx,
                            tool_done_tx: &tool_done_tx,
                            cancel_rx: &cancel_rx_check,
                            call_id: &call_id_task,
                            tool: &name_task,
                            watermark: Some(watermark),
                            clear_on_needs_clarification,
                            pending_inline_create_clarifications:
                                &pending_inline_create_clarifications,
                        })
                        .await
                        {
                            Some(pair) => pair,
                            None => return,
                        }
                    }
                }
            };
            let dispatched_message = if deduplicates {
                arguments
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            } else {
                None
            };
            let output = registry.execute(&name_task, arguments, ctx).await;
            let _ = done_tx.send(true);
            let cancelled = *cancel_rx_check.borrow();
            let _ = tool_done_tx.send(ToolCompletion {
                call_id: call_id_task,
                name: name_task,
                arguments: args_for_log,
                dispatched_message,
                output,
                cancelled,
                transcript_watermark,
                clear_transcript_on_error,
                inline_create_clarification: false,
            });
        });

        self.in_flight_tools.insert(
            call_id,
            InFlightTool {
                cancel_tx,
                cancelled: false,
                changes_focus,
                done_rx,
                _task: task,
            },
        );
    }

    pub(crate) fn finish_tool_call(
        &mut self,
        done: ToolCompletion,
        registry: &ToolRegistry,
        transcript_buffer: &mut TranscriptBuffer,
    ) -> CompletedToolOutcome {
        if done.inline_create_clarification {
            self.pending_inline_create_clarifications
                .fetch_sub(1, Ordering::AcqRel);
        }
        let was_cancelled = self
            .in_flight_tools
            .remove(&done.call_id)
            .is_some_and(|e| e.cancelled)
            || done.cancelled;
        let is_dedup_tool = registry.deduplicates_dispatch(&done.name);

        if was_cancelled {
            if is_dedup_tool {
                self.last_dispatch = None;
            }
            return CompletedToolOutcome::Cancelled {
                call_id: done.call_id,
                name: done.name,
            };
        }

        let (ok, log_text) = registry.format_log(&done.name, &done.arguments, &done.output);
        let is_needs_clarification = done
            .output
            .get("status")
            .and_then(Value::as_str)
            == Some(NEEDS_CLARIFICATION_STATUS);
        if is_needs_clarification {
            if is_dedup_tool {
                self.last_dispatch = None;
            }
            if let Some(agent_id) = done.output.pointer("/agent/id").and_then(Value::as_str) {
                let round = done
                    .output
                    .get("round")
                    .and_then(Value::as_u64)
                    .unwrap_or(1) as u8;
                self.clarification_rounds
                    .insert(agent_id.to_string(), round);
            }
        } else if is_dedup_tool {
            if ok
                && !has_structured_question_args(&done.arguments)
                && let Some(raw_msg) = done.arguments.get("message").and_then(Value::as_str)
                && let Some(agent_id) = done.output.pointer("/agent/id").and_then(Value::as_str)
            {
                self.clarification_rounds.remove(agent_id);
                let raw_message_norm = normalize_dispatch_message(raw_msg);
                let dispatched_message_norm = done
                    .dispatched_message
                    .as_deref()
                    .map(normalize_dispatch_message)
                    .unwrap_or_else(|| raw_message_norm.clone());
                if !raw_message_norm.is_empty() || !dispatched_message_norm.is_empty() {
                    self.last_dispatch = Some(RecentDispatch {
                        agent_id: agent_id.to_string(),
                        mode: dispatch_mode_str(&done.arguments).to_string(),
                        raw_message_norm,
                        dispatched_message_norm,
                        output: done.output.clone(),
                        recorded_at: Instant::now(),
                    });
                } else {
                    self.last_dispatch = None;
                }
            } else {
                if ok
                    && let Some(agent_id) = done.output.pointer("/agent/id").and_then(Value::as_str)
                {
                    self.clarification_rounds.remove(agent_id);
                }
                self.last_dispatch = None;
            }
        } else if matches!(
            registry.transcript_policy(&done.name, &done.arguments),
            ToolTranscriptPolicy::ClearOnly {
                clear_on_error: true
            }
        ) {
            self.clarification_rounds.clear();
        } else if ok
            && let Some(agent_id) = done.output.pointer("/agent/id").and_then(Value::as_str)
        {
            self.clarification_rounds.remove(agent_id);
        }
        if (ok || done.clear_transcript_on_error)
            && let Some(wm) = done.transcript_watermark
        {
            transcript_buffer.clear_up_to(wm);
        }

        CompletedToolOutcome::Completed {
            call_id: done.call_id,
            name: done.name,
            ok,
            log_text,
            output: done.output,
        }
    }
}

fn normalize_dispatch_message(raw: &str) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_end_matches(['.', '!', '?', '…'])
        .trim()
        .to_lowercase()
}

fn has_structured_question_args(args: &Value) -> bool {
    args.get("option").is_some_and(|v| !v.is_null())
        || args.get("options").is_some_and(|v| !v.is_null())
        || args.get("answers").is_some_and(|v| !v.is_null())
}

fn dispatch_mode_str(args: &Value) -> &str {
    args.get("mode")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("steer")
}

fn is_skip_clarification_requested(arguments: &Value) -> bool {
    arguments
        .get("skip_clarification")
        .and_then(Value::as_bool)
        == Some(true)
}

fn is_short_mid_turn_steer_followup(
    arguments: &Value,
    target_agent: Option<&Agent>,
    dialogue: &[PromptDialogueTurn],
    clarification_round: u8,
) -> bool {
    if clarification_round > 0 {
        return false;
    }
    if dispatch_mode_str(arguments) != "steer" {
        return false;
    }
    let Some(agent) = target_agent else {
        return false;
    };
    if agent.status != AgentStatus::Running {
        return false;
    }
    let text = arguments
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            dialogue
                .iter()
                .rev()
                .find(|t| t.role == PromptDialogueRole::User)
                .map(|t| t.text.trim())
        })
        .unwrap_or("");
    let words = text.split_whitespace().count();
    words > 0 && words <= SHORT_STEER_FOLLOWUP_MAX_WORDS
}

fn compute_allow_clarification(
    mode: &PromptRefinementMode,
    arguments: &Value,
    target_agent: Option<&Agent>,
    dialogue: &[PromptDialogueTurn],
    clarification_round: u8,
    runtime: &DaemonRuntime,
) -> bool {
    if is_skip_clarification_requested(arguments) {
        return false;
    }
    if dispatch_mode_str(arguments) == "interrupt" {
        return false;
    }
    if matches!(mode, PromptRefinementMode::Dispatch)
        && is_dispatch_answering_question(arguments, runtime)
    {
        return false;
    }
    if clarification_round >= DEFAULT_MAX_CLARIFICATION_ROUNDS {
        return false;
    }
    if matches!(mode, PromptRefinementMode::Dispatch)
        && is_short_mid_turn_steer_followup(arguments, target_agent, dialogue, clarification_round)
    {
        return false;
    }
    true
}

fn is_dispatch_answering_question(arguments: &Value, runtime: &DaemonRuntime) -> bool {
    if arguments
        .get("mode")
        .and_then(Value::as_str)
        .map(str::trim)
        == Some("interrupt")
    {
        return false;
    }
    if has_structured_question_args(arguments) {
        return true;
    }
    let agent_arg = arguments.get("agent").and_then(Value::as_str);
    runtime
        .find_target_agent(agent_arg)
        .is_some_and(|w| w.status == AgentStatus::NeedsInput && w.pending_question.is_some())
}

fn plan_tool_transcript(
    policy: ToolTranscriptPolicy,
    arguments: &Value,
    runtime: &Arc<DaemonRuntime>,
    transcript_buffer: &mut TranscriptBuffer,
    defer_focus_check: bool,
    changes_focus: bool,
    clarification_round: u8,
) -> ToolTranscriptPlan {
    if !transcript_buffer.has_user_speech() {
        return ToolTranscriptPlan::None;
    }
    let initial_focus = runtime.store().get_focus().ok().flatten();
    let targets_other_active_agent = changes_focus
        && initial_focus.is_some()
        && arguments
            .get("agent")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|agent_arg| runtime.find_target_agent(Some(agent_arg)))
            .is_some_and(|target| {
                is_active_focus_switch(initial_focus.as_deref(), Some(target.id.as_str()))
            });
    match policy {
        ToolTranscriptPolicy::None => ToolTranscriptPlan::None,
        ToolTranscriptPolicy::ClearOnly { clear_on_error } => {
            let (_, watermark) = transcript_buffer.snapshot();
            ToolTranscriptPlan::ClearOnly {
                watermark,
                clear_on_error,
            }
        }
        ToolTranscriptPolicy::Refine { mode, target_field } => {
            if runtime.prompt_clarification_mode() == PromptClarificationMode::Live {
                let (_, watermark) = transcript_buffer.snapshot();
                ToolTranscriptPlan::ClearOnly {
                    watermark,
                    clear_on_error: false,
                }
            } else if targets_other_active_agent {
                let (_, watermark) = transcript_buffer.snapshot();
                transcript_buffer.clear_up_to(watermark);
                ToolTranscriptPlan::Refine {
                    mode,
                    target_field,
                    summarizer: runtime.summarizer().clone(),
                    dialogue: Vec::new(),
                    watermark: None,
                    clear_on_needs_clarification: false,
                    runtime: runtime.clone(),
                    clarification_round: 0,
                }
            } else {
                let (dialogue, watermark) = transcript_buffer.snapshot();
                ToolTranscriptPlan::Refine {
                    mode,
                    target_field,
                    summarizer: runtime.summarizer().clone(),
                    dialogue,
                    watermark: Some(watermark),
                    clear_on_needs_clarification: false,
                    runtime: runtime.clone(),
                    clarification_round,
                }
            }
        }
        ToolTranscriptPolicy::DeferredDispatch => {
            if runtime.prompt_clarification_mode() == PromptClarificationMode::Live {
                let (_, watermark) = transcript_buffer.snapshot();
                return ToolTranscriptPlan::ClearOnly {
                    watermark,
                    clear_on_error: false,
                };
            }
            if defer_focus_check {
                let (dialogue, watermark) = transcript_buffer.snapshot();
                ToolTranscriptPlan::DeferredDispatch {
                    runtime: runtime.clone(),
                    summarizer: runtime.summarizer().clone(),
                    dialogue,
                    watermark,
                    initial_focus,
                    clarification_round,
                }
            } else if is_dispatch_answering_question(arguments, runtime) {
                let (_, watermark) = transcript_buffer.snapshot();
                ToolTranscriptPlan::ClearOnly {
                    watermark,
                    clear_on_error: false,
                }
            } else if targets_other_active_agent {
                let (_, watermark) = transcript_buffer.snapshot();
                transcript_buffer.clear_up_to(watermark);
                ToolTranscriptPlan::Refine {
                    mode: PromptRefinementMode::Dispatch,
                    target_field: "message",
                    summarizer: runtime.summarizer().clone(),
                    dialogue: Vec::new(),
                    watermark: None,
                    clear_on_needs_clarification: false,
                    runtime: runtime.clone(),
                    clarification_round: 0,
                }
            } else {
                let (dialogue, watermark) = transcript_buffer.snapshot();
                ToolTranscriptPlan::Refine {
                    mode: PromptRefinementMode::Dispatch,
                    target_field: "message",
                    summarizer: runtime.summarizer().clone(),
                    dialogue,
                    watermark: Some(watermark),
                    clear_on_needs_clarification: false,
                    runtime: runtime.clone(),
                    clarification_round,
                }
            }
        }
    }
}

async fn wait_for_focus_tools(
    mut waits: Vec<watch::Receiver<bool>>,
    cancel_rx: &mut watch::Receiver<bool>,
) -> bool {
    for rx in &mut waits {
        loop {
            if *cancel_rx.borrow() {
                return false;
            }
            if *rx.borrow() {
                break;
            }
            tokio::select! {
                _ = cancel_rx.changed() => {
                    if *cancel_rx.borrow() {
                        return false;
                    }
                }
                res = rx.changed() => {
                    if res.is_err() || *rx.borrow() {
                        break;
                    }
                }
            }
        }
    }
    !*cancel_rx.borrow()
}

fn send_cancelled_completion(
    done_tx: &watch::Sender<bool>,
    tx: &mpsc::UnboundedSender<ToolCompletion>,
    call_id: String,
    name: String,
    arguments: Value,
) {
    let _ = done_tx.send(true);
    let _ = tx.send(ToolCompletion {
        call_id,
        name,
        arguments,
        dispatched_message: None,
        output: Value::Null,
        cancelled: true,
        transcript_watermark: None,
        clear_transcript_on_error: false,
        inline_create_clarification: false,
    });
}

enum GateStepOutcome {
    Ready,
    NeedsClarification(Value),
    Cancelled,
}

fn build_prompt_agent_context(agent: &Agent) -> PromptAgentContext {
    PromptAgentContext {
        name: agent.name.clone(),
        status: agent.status.as_str().to_string(),
        branch_name: agent.branch_name.clone(),
        last_summary: agent.last_summary.clone(),
        needs_from_user: agent.needs_from_user.clone(),
    }
}

struct GateRequest<'a> {
    summarizer: &'a TurnSummarizer,
    mode: PromptRefinementMode,
    dialogue: Vec<PromptDialogueTurn>,
    target_field: &'static str,
    target_agent: Option<&'a Agent>,
    allow_clarification: bool,
    clarification_round: u8,
    cancel_rx: &'a watch::Receiver<bool>,
    call_id: &'a str,
    tool: &'a str,
}

struct GateStepRequest<'a> {
    summarizer: &'a TurnSummarizer,
    mode: PromptRefinementMode,
    dialogue: Vec<PromptDialogueTurn>,
    target_field: &'static str,
    arguments: &'a mut Value,
    args_for_log: &'a Value,
    target_agent: Option<&'a Agent>,
    clarification_round: u8,
    runtime: &'a DaemonRuntime,
    registry: &'a ToolRegistry,
    ctx: &'a ToolContext,
    done_tx: &'a watch::Sender<bool>,
    tool_done_tx: &'a mpsc::UnboundedSender<ToolCompletion>,
    cancel_rx: &'a watch::Receiver<bool>,
    call_id: &'a str,
    tool: &'a str,
    watermark: Option<TranscriptWatermark>,
    clear_on_needs_clarification: bool,
    pending_inline_create_clarifications: &'a Arc<AtomicUsize>,
}

async fn run_gate_step(
    req: GateStepRequest<'_>,
) -> Option<(Option<TranscriptWatermark>, bool)> {
    let is_inline_create = matches!(req.mode, PromptRefinementMode::InlineAgentCreate);
    let allow_clarification = compute_allow_clarification(
        &req.mode,
        req.arguments,
        req.target_agent,
        &req.dialogue,
        req.clarification_round,
        req.runtime,
    );
    match evaluate_gate_and_apply_prompt(
        GateRequest {
            summarizer: req.summarizer,
            mode: req.mode,
            dialogue: req.dialogue,
            target_field: req.target_field,
            target_agent: req.target_agent,
            allow_clarification,
            clarification_round: req.clarification_round,
            cancel_rx: req.cancel_rx,
            call_id: req.call_id,
            tool: req.tool,
        },
        req.arguments,
    )
    .await
    {
        GateStepOutcome::Cancelled => {
            send_cancelled_completion(
                req.done_tx,
                req.tool_done_tx,
                req.call_id.to_string(),
                req.tool.to_string(),
                req.args_for_log.clone(),
            );
            None
        }
        GateStepOutcome::NeedsClarification(clarification_output) => {
            let (output, inline_create_clarification) = if is_inline_create {
                req.pending_inline_create_clarifications
                    .fetch_add(1, Ordering::AcqRel);
                let mut exec_args = req.arguments.clone();
                if let Some(obj) = exec_args.as_object_mut() {
                    obj.remove(req.target_field);
                }
                let mut output = req
                    .registry
                    .execute(req.tool, exec_args, req.ctx.clone())
                    .await;
                if output.get("ok").and_then(Value::as_bool) == Some(true)
                    && let (Some(out_obj), Some(clar_obj)) = (
                        output.as_object_mut(),
                        clarification_output.as_object(),
                    )
                {
                    for key in [
                        "status",
                        "question",
                        "defaultSuggestion",
                        "round",
                        "maxRounds",
                    ] {
                        if let Some(val) = clar_obj.get(key) {
                            out_obj.insert(key.to_string(), val.clone());
                        }
                    }
                }
                (output, true)
            } else {
                (clarification_output, false)
            };
            let _ = req.done_tx.send(true);
            let cancelled = *req.cancel_rx.borrow();
            let transcript_watermark = if req.clear_on_needs_clarification {
                req.watermark
            } else {
                None
            };
            let _ = req.tool_done_tx.send(ToolCompletion {
                call_id: req.call_id.to_string(),
                name: req.tool.to_string(),
                arguments: req.args_for_log.clone(),
                dispatched_message: None,
                output,
                cancelled,
                transcript_watermark,
                clear_transcript_on_error: req.clear_on_needs_clarification,
                inline_create_clarification,
            });
            None
        }
        GateStepOutcome::Ready => Some((req.watermark, false)),
    }
}

async fn evaluate_gate_and_apply_prompt(
    req: GateRequest<'_>,
    arguments: &mut Value,
) -> GateStepOutcome {
    let orchestrator_draft = arguments
        .get(req.target_field)
        .and_then(Value::as_str)
        .map(str::to_string);
    let input = PromptGateInput {
        mode: req.mode,
        orchestrator_draft,
        target_agent: req.target_agent.map(build_prompt_agent_context),
        dialogue: req.dialogue,
        allow_clarification: req.allow_clarification,
        clarification_round: req.clarification_round,
        max_clarification_rounds: DEFAULT_MAX_CLARIFICATION_ROUNDS,
    };
    let outcome = req.summarizer.evaluate_prompt_gate(&input).await;
    if *req.cancel_rx.borrow() {
        debug!(
            call_id = %req.call_id,
            tool = %req.tool,
            target_field = req.target_field,
            "prompt gate result discarded because tool call was cancelled"
        );
        return GateStepOutcome::Cancelled;
    }
    match outcome {
        PromptGateOutcome::NeedsClarification {
            question,
            default_suggestion,
        } => {
            let next_round = req.clarification_round.saturating_add(1);
            let agent_json = req.target_agent.map(|a| {
                json!({
                    "id": a.id,
                    "name": a.name,
                    "status": a.status.as_str(),
                })
            });
            info!(
                call_id = %req.call_id,
                tool = %req.tool,
                round = next_round,
                max_rounds = DEFAULT_MAX_CLARIFICATION_ROUNDS,
                "prompt sufficiency gate requested clarification"
            );
            GateStepOutcome::NeedsClarification(json!({
                "ok": true,
                "status": NEEDS_CLARIFICATION_STATUS,
                "question": question,
                "defaultSuggestion": default_suggestion,
                "round": next_round,
                "maxRounds": DEFAULT_MAX_CLARIFICATION_ROUNDS,
                "agent": agent_json,
            }))
        }
        PromptGateOutcome::Ready { prompt } => {
            if !prompt.trim().is_empty()
                && let Some(obj) = arguments.as_object_mut()
            {
                let before = obj
                    .get(req.target_field)
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let changed = before.as_deref() != Some(prompt.as_str());
                info!(
                    call_id = %req.call_id,
                    tool = %req.tool,
                    target_field = req.target_field,
                    changed,
                    before_chars = before.as_deref().map_or(0, |s| s.chars().count()),
                    after_chars = prompt.chars().count(),
                    "applied gated prompt to tool arguments"
                );
                debug!(
                    call_id = %req.call_id,
                    tool = %req.tool,
                    target_field = req.target_field,
                    before = before.as_deref().unwrap_or(""),
                    after = %prompt,
                    "gated tool prompt diff"
                );
                obj.insert(req.target_field.to_string(), Value::String(prompt));
            }
            GateStepOutcome::Ready
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use hypersession_core::ToolSpec;
    use hypersession_tools::{Tool, default_format_tool_log};
    use serde_json::json;

    struct CustomLogTool;

    #[async_trait]
    impl Tool for CustomLogTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "custom_tool".to_string(),
                group: "test".to_string(),
                description: "test".to_string(),
                parameters: json!({ "type": "object" }),
            }
        }

        async fn execute(&self, _args: Value, _ctx: ToolContext) -> Result<Value, String> {
            Ok(json!({ "ok": true }))
        }

        fn normalize_args(&self, args: &mut Value) {
            if let Some(obj) = args.as_object_mut()
                && obj.get("prompt").and_then(Value::as_str) == Some("")
            {
                obj.remove("prompt");
            }
        }

        fn transcript_policy(&self, _args: &Value) -> ToolTranscriptPolicy {
            ToolTranscriptPolicy::ClearOnly {
                clear_on_error: true,
            }
        }

        fn format_log(&self, args: &Value, output: &Value) -> (bool, String) {
            default_format_tool_log("custom_tool", args, output, &["extra"], Some("status"))
        }
    }

    #[test]
    fn finish_tool_call_delegates_formatting_and_transcript_clear_to_registry() {
        let registry = ToolRegistry::new();
        registry.register(Arc::new(CustomLogTool));

        let mut buf = TranscriptBuffer::default();
        buf.complete_user_turn("do the thing");
        let (_, wm) = buf.snapshot();

        let mut runner = ToolRunner::default();
        let outcome = runner.finish_tool_call(
            ToolCompletion {
                call_id: "c1".to_string(),
                name: "custom_tool".to_string(),
                arguments: json!({ "agent": "alpha" }),
                dispatched_message: None,
                output: json!({ "ok": false, "status": "ambiguous" }),
                cancelled: false,
                transcript_watermark: Some(wm),
                clear_transcript_on_error: true,
                inline_create_clarification: false,
            },
            &registry,
            &mut buf,
        );

        match outcome {
            CompletedToolOutcome::Completed { ok, log_text, .. } => {
                assert!(!ok);
                assert_eq!(log_text, "custom_tool(alpha, extra): ambiguous");
            }
            CompletedToolOutcome::Cancelled { .. } => panic!("expected completed outcome"),
        }
        assert!(!buf.has_user_speech());
    }

    #[test]
    fn normalize_dispatch_message_collapses_case_whitespace_and_punctuation() {
        assert_eq!(
            normalize_dispatch_message("  Run   the tests!!? "),
            "run the tests"
        );
    }

    #[tokio::test]
    async fn wait_for_focus_tools_returns_false_when_cancelled() {
        let (_done_tx, done_rx) = watch::channel(false);
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        let waiter = tokio::spawn(async move {
            wait_for_focus_tools(vec![done_rx], &mut cancel_rx).await
        });
        let _ = cancel_tx.send(true);
        assert!(!waiter.await.unwrap());
    }
}
