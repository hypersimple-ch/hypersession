use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hypersession_core::{
    AgentStatus, PromptClarificationMode, PromptDialogueTurn, PromptRefinementInput,
    PromptRefinementMode, TurnSummarizer,
};
use hypersession_daemon::DaemonRuntime;
use hypersession_tools::{ToolContext, ToolProgressEvent, ToolRegistry, ToolTranscriptPolicy};
use serde_json::Value;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{debug, info};

use crate::transcript_buffer::{TranscriptBuffer, TranscriptWatermark};

const DISPATCH_DEDUP_WINDOW: Duration = Duration::from_secs(5);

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
        watermark: TranscriptWatermark,
    },
    /// Defers `is_dispatch_answering_question` until in-flight Focus-changing
    /// tools complete so Focus-dependent question detection uses fresh state.
    DeferredDispatch {
        runtime: Arc<DaemonRuntime>,
        summarizer: TurnSummarizer,
        dialogue: Vec<PromptDialogueTurn>,
        watermark: TranscriptWatermark,
        initial_focus: Option<String>,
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
        transcript_buffer: &TranscriptBuffer,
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
        let transcript_plan = plan_tool_transcript(
            registry.transcript_policy(&name, &arguments),
            &arguments,
            &runtime,
            transcript_buffer,
            !pending_focus_waits.is_empty(),
            changes_focus,
        );

        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (done_tx, done_rx) = watch::channel(false);
        let ctx = ToolContext::new(name.clone(), Some(cancel_rx), Some(progress_tx));
        let call_id_task = call_id.clone();
        let name_task = name.clone();
        let mut cancel_rx_check = cancel_tx.subscribe();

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
                } => {
                    if !refine_and_apply_prompt(
                        &summarizer,
                        mode,
                        dialogue,
                        target_field,
                        &mut arguments,
                        &cancel_rx_check,
                        &call_id_task,
                        &name_task,
                    )
                    .await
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
                    (Some(watermark), false)
                }
                ToolTranscriptPlan::DeferredDispatch {
                    runtime,
                    summarizer,
                    dialogue,
                    watermark,
                    initial_focus,
                } => {
                    let current_focus = runtime.store().get_focus().ok().flatten();
                    if is_active_focus_switch(initial_focus.as_deref(), current_focus.as_deref()) {
                        debug!(
                            call_id = %call_id_task,
                            tool = %name_task,
                            previous_focus = initial_focus.as_deref().unwrap_or(""),
                            next_focus = current_focus.as_deref().unwrap_or(""),
                            "discarding stale transcript snapshot after active Agent Focus switch"
                        );
                        (None, false)
                    } else if is_dispatch_answering_question(&arguments, &runtime) {
                        debug!(
                            call_id = %call_id_task,
                            tool = %name_task,
                            reason = "answering_question",
                            "skipped prompt refinement"
                        );
                        (Some(watermark), false)
                    } else if !refine_and_apply_prompt(
                        &summarizer,
                        PromptRefinementMode::Dispatch,
                        dialogue,
                        "message",
                        &mut arguments,
                        &cancel_rx_check,
                        &call_id_task,
                        &name_task,
                    )
                    .await
                    {
                        send_cancelled_completion(
                            &done_tx,
                            &tool_done_tx,
                            call_id_task,
                            name_task,
                            args_for_log,
                        );
                        return;
                    } else {
                        (Some(watermark), false)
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
        if is_dedup_tool {
            if ok
                && !has_structured_question_args(&done.arguments)
                && let Some(raw_msg) = done.arguments.get("message").and_then(Value::as_str)
                && let Some(agent_id) = done.output.pointer("/agent/id").and_then(Value::as_str)
            {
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
                self.last_dispatch = None;
            }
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
        .trim_end_matches(|c: char| matches!(c, '.' | '!' | '?' | '…'))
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
    transcript_buffer: &TranscriptBuffer,
    defer_focus_check: bool,
    changes_focus: bool,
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
            if runtime.prompt_clarification_mode() == PromptClarificationMode::Live
                || targets_other_active_agent
            {
                let (_, watermark) = transcript_buffer.snapshot();
                ToolTranscriptPlan::ClearOnly {
                    watermark,
                    clear_on_error: false,
                }
            } else {
                let (dialogue, watermark) = transcript_buffer.snapshot();
                ToolTranscriptPlan::Refine {
                    mode,
                    target_field,
                    summarizer: runtime.summarizer().clone(),
                    dialogue,
                    watermark,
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
                }
            } else if targets_other_active_agent || is_dispatch_answering_question(arguments, runtime)
            {
                let (_, watermark) = transcript_buffer.snapshot();
                ToolTranscriptPlan::ClearOnly {
                    watermark,
                    clear_on_error: false,
                }
            } else {
                let (dialogue, watermark) = transcript_buffer.snapshot();
                ToolTranscriptPlan::Refine {
                    mode: PromptRefinementMode::Dispatch,
                    target_field: "message",
                    summarizer: runtime.summarizer().clone(),
                    dialogue,
                    watermark,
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
    });
}

#[allow(clippy::too_many_arguments)]
async fn refine_and_apply_prompt(
    summarizer: &TurnSummarizer,
    mode: PromptRefinementMode,
    dialogue: Vec<PromptDialogueTurn>,
    target_field: &str,
    arguments: &mut Value,
    cancel_rx: &watch::Receiver<bool>,
    call_id: &str,
    tool: &str,
) -> bool {
    let input = PromptRefinementInput { mode, dialogue };
    let refined = summarizer.refine_prompt(&input).await;
    if *cancel_rx.borrow() {
        debug!(
            call_id = %call_id,
            tool = %tool,
            target_field,
            "prompt refinement discarded because tool call was cancelled"
        );
        return false;
    }
    if !refined.trim().is_empty()
        && let Some(obj) = arguments.as_object_mut()
    {
        let before = obj
            .get(target_field)
            .and_then(Value::as_str)
            .map(str::to_string);
        let changed = before.as_deref() != Some(refined.as_str());
        info!(
            call_id = %call_id,
            tool = %tool,
            target_field,
            changed,
            before_chars = before.as_deref().map_or(0, |s| s.chars().count()),
            after_chars = refined.chars().count(),
            "applied refined prompt to tool arguments"
        );
        debug!(
            call_id = %call_id,
            tool = %tool,
            target_field,
            before = before.as_deref().unwrap_or(""),
            after = %refined,
            "refined tool prompt diff"
        );
        obj.insert(target_field.to_string(), Value::String(refined));
    }
    true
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
