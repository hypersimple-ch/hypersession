use std::sync::Arc;

use async_trait::async_trait;
use hypersession_core::{DispatchMode, ToolSpec};
use hypersession_daemon::{CallSkillResult, DaemonRuntime};
use hypersession_terminal::CliControlAction;
use serde_json::{Value, json};

use crate::groups::helpers::{
    compact_worker_json, opt_str, req_str, resolve_optional_worker_id, resolve_worker_id,
};
use crate::{Tool, ToolContext};

pub const GROUP_WORKERS_CONTROL: &str = "workers.control";

pub fn tools(runtime: Arc<DaemonRuntime>) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(DispatchToWorkerTool {
            runtime: runtime.clone(),
        }),
        Arc::new(CallSkillTool {
            runtime: runtime.clone(),
        }),
        Arc::new(AnswerWorkerQuestionTool {
            runtime: runtime.clone(),
        }),
        Arc::new(SwitchFocusTool {
            runtime: runtime.clone(),
        }),
        Arc::new(ControlWorkerCliTool { runtime }),
    ]
}

struct DispatchToWorkerTool {
    runtime: Arc<DaemonRuntime>,
}

#[async_trait]
impl Tool for DispatchToWorkerTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "dispatch_to_worker".to_string(),
            group: GROUP_WORKERS_CONTROL.to_string(),
            description: "Send a complete directive, early read-only lookup, or immediate mid-turn follow-up clarification to a Worker without cancelling its active turn (delivers mid-turn on both omp and agy).".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "message": { "type": "string", "description": "Full, faithful directive, read-only lookup, or follow-up clarification for the Worker. Preserve all user details, constraints, examples, and context; do NOT over-summarize to match spoken brevity." },
                    "worker": { "type": "string", "description": "Target Worker id or name (defaults to Focus)." },
                    "mode": {
                        "type": "string",
                        "enum": ["steer", "queue", "interrupt"],
                        "description": "Delivery mode: default 'steer' (steers omp immediately; delivers mid-turn to agy without waiting for task end or cancelling). Use 'queue' only to defer after current turn on omp, and 'interrupt' only on explicit user stop/override request."
                    }
                },
                "required": ["message"]
            }),
        }
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> Result<Value, String> {
        let message = req_str(&args, "message")?;
        let worker_id = resolve_optional_worker_id(&self.runtime, opt_str(&args, "worker"))?;
        let mode = match opt_str(&args, "mode") {
            Some("steer") => DispatchMode::Steer,
            Some("queue") => DispatchMode::Queue,
            Some("interrupt") => DispatchMode::Interrupt,
            Some(other) => {
                return Err(format!(
                    "invalid dispatch mode '{other}' (expected 'steer', 'queue', or 'interrupt')"
                ));
            }
            None => DispatchMode::Steer,
        };
        let worker = self
            .runtime
            .dispatch_to_worker(worker_id.as_deref(), message, mode)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!({ "worker": compact_worker_json(&worker), "mode": mode }))
    }
}

struct CallSkillTool {
    runtime: Arc<DaemonRuntime>,
}

#[async_trait]
impl Tool for CallSkillTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "call_skill".to_string(),
            group: GROUP_WORKERS_CONTROL.to_string(),
            description: "Resolve a CLI skill or custom slash command by name for a Worker (agy or omp) and dispatch it with an optional prompt. Returns close suggestions without dispatching if not found or ambiguous.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "skill": {
                        "type": "string",
                        "description": "Skill or slash command name as spoken or understood (e.g. 'Grill Me', 'code-review', 'mergeit')."
                    },
                    "prompt": {
                        "type": "string",
                        "description": "Optional directive or context appended after the skill slash command."
                    },
                    "worker": {
                        "type": "string",
                        "description": "Target Worker id or name (defaults to Focus)."
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["steer", "queue", "interrupt"],
                        "description": "Delivery mode (defaults to steer/queue; interrupt only on explicit request)."
                    }
                },
                "required": ["skill"]
            }),
        }
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> Result<Value, String> {
        let skill = req_str(&args, "skill")?;
        let prompt = opt_str(&args, "prompt");
        let worker_id = resolve_optional_worker_id(&self.runtime, opt_str(&args, "worker"))?;
        let mode = match opt_str(&args, "mode") {
            Some("steer") => DispatchMode::Steer,
            Some("queue") => DispatchMode::Queue,
            Some("interrupt") => DispatchMode::Interrupt,
            Some(other) => {
                return Err(format!(
                    "invalid dispatch mode '{other}' (expected 'steer', 'queue', or 'interrupt')"
                ));
            }
            None => DispatchMode::Steer,
        };
        let result = self
            .runtime
            .call_skill(worker_id.as_deref(), skill, prompt, mode)
            .await
            .map_err(|e| e.to_string())?;
        let mut value = serde_json::to_value(&result).map_err(|e| e.to_string())?;
        let is_dispatched = matches!(result, CallSkillResult::Dispatched { .. });
        if let Some(obj) = value.as_object_mut() {
            if let CallSkillResult::Dispatched { ref worker, .. } = result {
                obj.insert("worker".to_string(), compact_worker_json(worker));
            }
            obj.insert("ok".to_string(), Value::Bool(is_dispatched));
        }
        Ok(value)
    }
}

struct AnswerWorkerQuestionTool {
    runtime: Arc<DaemonRuntime>,
}

#[async_trait]
impl Tool for AnswerWorkerQuestionTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "answer_worker_question".to_string(),
            group: GROUP_WORKERS_CONTROL.to_string(),
            description: "Reply to a Worker's pending clarifying question or confirmation request."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "answer": { "type": "string", "description": "Answer text or selected option, preserving any additional details or constraints the user added." },
                    "worker": { "type": "string", "description": "Target Worker id or name (defaults to Focus)." },
                    "approve": { "type": "boolean", "description": "Whether to approve confirmation requests (default true)." }
                },
                "required": ["answer"]
            }),
        }
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> Result<Value, String> {
        let answer = req_str(&args, "answer")?;
        let worker_id = resolve_optional_worker_id(&self.runtime, opt_str(&args, "worker"))?;
        let _approve = args.get("approve").and_then(Value::as_bool).unwrap_or(true);
        let (worker, result) = self
            .runtime
            .answer_worker_question(worker_id.as_deref(), answer)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!({
            "worker": compact_worker_json(&worker),
            "delivery": result,
        }))
    }
}

struct SwitchFocusTool {
    runtime: Arc<DaemonRuntime>,
}

#[async_trait]
impl Tool for SwitchFocusTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "switch_focus".to_string(),
            group: GROUP_WORKERS_CONTROL.to_string(),
            description: "Switch Focus to a Worker and clear it from the Attention Queue.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "worker": { "type": "string", "description": "Target Worker id or name." }
                },
                "required": ["worker"]
            }),
        }
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> Result<Value, String> {
        let target = req_str(&args, "worker")?;
        let worker_id = resolve_worker_id(&self.runtime, target)?;
        let worker = self
            .runtime
            .switch_focus(&worker_id)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!({ "worker": compact_worker_json(&worker) }))
    }
}

struct ControlWorkerCliTool {
    runtime: Arc<DaemonRuntime>,
}

#[async_trait]
impl Tool for ControlWorkerCliTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "control_worker_cli".to_string(),
            group: GROUP_WORKERS_CONTROL.to_string(),
            description: "Drive CLI-native controls for a Worker: set_model, set_effort, set_plan_mode, compact, or clear.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "worker": { "type": "string", "description": "Target Worker id or name (defaults to Focus)." },
                    "action": {
                        "type": "string",
                        "enum": ["set_model", "set_effort", "set_plan_mode", "compact", "clear"],
                        "description": "CLI control action to execute."
                    },
                    "value": { "type": "string", "description": "Optional value for set_model, set_effort, or set_plan_mode." }
                },
                "required": ["action"]
            }),
        }
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> Result<Value, String> {
        let worker_id = resolve_optional_worker_id(&self.runtime, opt_str(&args, "worker"))?;
        let action_str = req_str(&args, "action")?;
        let value = opt_str(&args, "value");
        let action = match action_str {
            "set_model" => {
                let model = value
                    .ok_or_else(|| "missing 'value' for set_model".to_string())?
                    .to_string();
                CliControlAction::SetModel(model)
            }
            "set_effort" => {
                let effort = value
                    .ok_or_else(|| "missing 'value' for set_effort".to_string())?
                    .to_string();
                CliControlAction::SetEffort(effort)
            }
            "set_plan_mode" | "toggle_plan" => CliControlAction::TogglePlan,
            "compact" => CliControlAction::Compact,
            "clear" => CliControlAction::Clear,
            other => return Err(format!("unknown control_worker_cli action '{other}'")),
        };
        let worker = self
            .runtime
            .control_worker_cli(worker_id.as_deref(), action)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!({ "worker": compact_worker_json(&worker) }))
    }
}
