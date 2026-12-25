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
            description: "Evaluate the Attention Queue at a Turn Boundary (0 -> none, 1 -> confirm_next without shifting Focus, >1 -> briefing without shifting Focus).".to_string(),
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
