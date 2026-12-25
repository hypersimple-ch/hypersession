use async_trait::async_trait;
use chrono::Utc;
use hypersession_core::{PromptRefinementMode, ToolSpec};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{mpsc, watch};

/// Declares how a tool call interacts with the buffered spoken dialogue transcript
/// and backend prompt refinement before execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolTranscriptPolicy {
    /// Leave the transcript buffer untouched.
    None,
    /// Clear the transcript snapshot watermark on success (and optionally on error).
    ClearOnly { clear_on_error: bool },
    /// Refine the target argument field from buffered user/orchestrator dialogue.
    Refine {
        mode: PromptRefinementMode,
        target_field: &'static str,
    },
    /// Defer question-answer detection until any in-flight Focus-changing tools finish.
    DeferredDispatch,
}

/// Returns `true` when `args[key]` is a string containing non-whitespace characters.
pub fn has_non_empty_str_arg(args: &Value, key: &str) -> bool {
    args.get(key)
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
}

/// Formats a concise structured log entry for a completed tool call.
///
/// Always includes the Agent name when present in output or arguments, appends any
/// non-empty `extra_ctx` segments, and falls back to `output[fallback_status_key]`
/// when `ok` is false and no `error` string is present.
pub fn default_format_tool_log(
    name: &str,
    args: &Value,
    output: &Value,
    extra_ctx: &[&str],
    fallback_status_key: Option<&str>,
) -> (bool, String) {
    let ok = output.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let mut ctx_parts: Vec<&str> = Vec::new();

    if let Some(agent) = output
        .pointer("/agent/name")
        .and_then(Value::as_str)
        .or_else(|| args.get("agent").and_then(Value::as_str))
        .or_else(|| output.get("agentId").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        ctx_parts.push(agent);
    }

    for part in extra_ctx {
        let trimmed = part.trim();
        if !trimmed.is_empty() {
            ctx_parts.push(trimmed);
        }
    }

    let header = if ctx_parts.is_empty() {
        name.to_string()
    } else {
        format!("{name}({})", ctx_parts.join(", "))
    };

    let text = if ok {
        format!("{header}: ok")
    } else if let Some(err) = output
        .get("error")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        format!("{header}: error: {err}")
    } else if let Some(key) = fallback_status_key
        && let Some(status) = output
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        format!("{header}: {status}")
    } else {
        format!("{header}: error: unknown error")
    };

    (ok, text)
}

/// Progress update emitted by a running tool via `ToolContext::report_progress`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolProgressEvent {
    pub tool_name: String,
    pub message: String,
    pub timestamp: String,
}

/// Execution context passed to every `Tool::execute` call.
///
/// Supports cooperative cancellation and non-blocking progress reporting.
#[derive(Clone)]
pub struct ToolContext {
    tool_name: String,
    cancel_rx: Option<watch::Receiver<bool>>,
    progress_tx: Option<mpsc::Sender<ToolProgressEvent>>,
}

impl Default for ToolContext {
    fn default() -> Self {
        Self {
            tool_name: String::new(),
            cancel_rx: None,
            progress_tx: None,
        }
    }
}

impl ToolContext {
    pub fn new(
        tool_name: impl Into<String>,
        cancel_rx: Option<watch::Receiver<bool>>,
        progress_tx: Option<mpsc::Sender<ToolProgressEvent>>,
    ) -> Self {
        Self {
            tool_name: tool_name.into(),
            cancel_rx,
            progress_tx,
        }
    }

    pub fn tool_name(&self) -> &str {
        &self.tool_name
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel_rx.as_ref().is_some_and(|rx| *rx.borrow())
    }

    /// Waits until cancellation is signaled. Never resolves if no cancel channel is attached.
    pub async fn cancelled(&mut self) {
        match self.cancel_rx.as_mut() {
            Some(rx) => {
                if *rx.borrow() {
                    return;
                }
                while rx.changed().await.is_ok() {
                    if *rx.borrow() {
                        return;
                    }
                }
                std::future::pending::<()>().await;
            }
            None => std::future::pending::<()>().await,
        }
    }

    /// Emits a progress event without blocking if the receiver is full or dropped.
    pub fn report_progress(&self, message: impl Into<String>) {
        if let Some(tx) = &self.progress_tx {
            let _ = tx.try_send(ToolProgressEvent {
                tool_name: self.tool_name.clone(),
                message: message.into(),
                timestamp: Utc::now().to_rfc3339(),
            });
        }
    }
}

/// Co-located schema, execution, and orchestration policy seam for an Orchestrator tool.
#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    async fn execute(&self, args: Value, ctx: ToolContext) -> Result<Value, String>;

    /// Returns `true` when invoking this tool with `args` may shift logical Focus.
    fn changes_focus(&self, _args: &Value) -> bool {
        false
    }

    /// Returns `true` when this tool should wait for in-flight Focus-changing tools
    /// to complete before resolving its target and running.
    fn waits_for_focus_changes(&self) -> bool {
        false
    }

    /// Returns `true` when duplicate calls with matching arguments without intervening
    /// user speech should be deduplicated by the harness.
    fn deduplicates_dispatch(&self) -> bool {
        false
    }

    /// Declares how this tool consumes or clears the buffered spoken dialogue transcript.
    fn transcript_policy(&self, _args: &Value) -> ToolTranscriptPolicy {
        ToolTranscriptPolicy::None
    }

    /// Normalizes raw model arguments before policy checks and execution.
    fn normalize_args(&self, _args: &mut Value) {}

    /// Formats a structured `(ok, log_text)` summary for SQLite persistence and tracing.
    fn format_log(&self, args: &Value, output: &Value) -> (bool, String) {
        default_format_tool_log(&self.spec().name, args, output, &[], None)
    }
}
