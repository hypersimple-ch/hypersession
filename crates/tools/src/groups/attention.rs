use std::sync::Arc;

use async_trait::async_trait;
use hypersession_core::ToolSpec;
use hypersession_daemon::DaemonRuntime;
use serde_json::{Value, json};

use crate::{Tool, ToolContext};

pub const GROUP_ATTENTION: &str = "attention";

pub fn tools(runtime: Arc<DaemonRuntime>) -> Vec<Arc<dyn Tool>> {
    vec![Arc::new(DrainAttentionQueueTool { runtime })]
}

struct DrainAttentionQueueTool {
    runtime: Arc<DaemonRuntime>,
}

#[async_trait]
impl Tool for DrainAttentionQueueTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "drain_attention_queue".to_string(),
            group: GROUP_ATTENTION.to_string(),
            description: "Pull the Attention Queue when the user asks to move on or check waiting work. Excludes the currently focused Agent (keeping it queued if still unarchived and not Running). 0 other candidates -> none with running Agent summaries and whether the focused Agent is still waiting; 1 candidate -> shifts both logical Focus and visual presentation to that Agent immediately (focus_next); >1 candidates -> clears logical Focus to none without shifting tabs and returns the urgency-ordered briefing list.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {},
                "required": []
            }),
        }
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> Result<Value, String> {
        let (decision, prompt) = self
            .runtime
            .drain_attention_queue()
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!({
            "decision": decision,
            "prompt": prompt,
        }))
    }
}
