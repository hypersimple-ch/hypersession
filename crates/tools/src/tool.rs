use async_trait::async_trait;
use chrono::Utc;
use hypersession_core::ToolSpec;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{mpsc, watch};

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

/// Co-located schema and execution seam for an Orchestrator tool.
#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    async fn execute(&self, args: Value, ctx: ToolContext) -> Result<Value, String>;
}
