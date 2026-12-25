use std::sync::Arc;

use async_trait::async_trait;
use hypersession_core::{DispatchMode, ToolSpec};
use hypersession_daemon::{CallSkillResult, DaemonRuntime};
use hypersession_terminal::CliControlAction;
use serde_json::{Value, json};

use crate::groups::helpers::{
    compact_agent_json, opt_str, req_str, resolve_optional_agent_id, resolve_agent_id,
};
use crate::{Tool, ToolContext};

pub const GROUP_AGENTS_CONTROL: &str = "agents.control";

pub fn tools(runtime: Arc<DaemonRuntime>) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(DispatchToAgentTool {
            runtime: runtime.clone(),
        }),
        Arc::new(CallSkillTool {
            runtime: runtime.clone(),
        }),
        Arc::new(SwitchFocusTool {
            runtime: runtime.clone(),
        }),
        Arc::new(ControlAgentCliTool { runtime }),
    ]
}

struct DispatchToAgentTool {
    runtime: Arc<DaemonRuntime>,
}

#[async_trait]
impl Tool for DispatchToAgentTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "dispatch_to_agent".to_string(),
            group: GROUP_AGENTS_CONTROL.to_string(),
            description: "Send a directive to the focused Agent (by default when no agent is specified), an immediate mid-turn follow-up, or a reply to an Agent's pending question (automatically selects the TUI option or submits free-text when status == needs_input, without cancelling active turns).".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "message": { "type": "string", "description": "Full, faithful directive, follow-up clarification, or reply to a pending question for the Agent. Preserve all user details, constraints, examples, and context; do NOT over-summarize to match spoken brevity." },
                    "agent": { "type": "string", "description": "Target Agent id or name (defaults to Focus)." },
                    "option": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional 1-based option index (e.g. 1, 2, 3) when replying to an Agent whose status is needs_input with listed pending_question options and the user picks one of those options cleanly without extra free-text constraints. Omit for free-text ('Other') replies, when adding extra constraints beyond the option label, or for normal dispatches."
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["steer", "queue", "interrupt"],
                        "description": "Delivery mode: default 'steer' (steers omp immediately; delivers mid-turn to agy after the current step without waiting for turn end or cancelling). Use 'queue' to defer delivery until the Agent stops its current turn on both omp and agy, and 'interrupt' only on explicit user stop/override request."
                    }
                },
                "required": ["message"]
            }),
        }
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> Result<Value, String> {
        let message = req_str(&args, "message")?;
        let agent_id = resolve_optional_agent_id(&self.runtime, opt_str(&args, "agent"))?;
        let option = match args.get("option") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let idx = v
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .filter(|&n| n >= 1)
                    .ok_or_else(|| {
                        "invalid option index (expected positive 1-based integer)".to_string()
                    })?;
                Some(idx)
            }
        };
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
            .dispatch_to_agent_detailed(agent_id.as_deref(), message, mode, option)
            .await
            .map_err(|e| e.to_string())?;
        let mut out = json!({ "agent": compact_agent_json(&result.agent), "mode": mode });
        if let Some(delivery) = result.answer_delivery {
            out["delivery"] = serde_json::to_value(delivery).map_err(|e| e.to_string())?;
        }
        Ok(out)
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
            group: GROUP_AGENTS_CONTROL.to_string(),
            description: "Resolve a CLI skill or custom slash command by name for the focused Agent (by default when no agent is specified) and dispatch it with an optional faithfully preserved prompt. Returns close suggestions without dispatching if not found or ambiguous.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "skill": {
                        "type": "string",
                        "description": "Skill or slash command name as spoken or understood (e.g. 'Grill Me', 'code-review', 'mergeit')."
                    },
                    "prompt": {
                        "type": "string",
                        "description": "Optional full, faithful directive or context appended after the skill slash command. Preserve all user details, constraints, examples, and context; do NOT over-summarize to match spoken brevity."
                    },
                    "agent": {
                        "type": "string",
                        "description": "Target Agent id or name (defaults to Focus)."
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["steer", "queue", "interrupt"],
                        "description": "Delivery mode: default 'steer' (delivers mid-turn without cancelling on both omp and agy). Use 'queue' to defer delivery until the Agent stops its current turn on both omp and agy, and 'interrupt' only on explicit user stop/override request."
                    }
                },
                "required": ["skill"]
            }),
        }
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> Result<Value, String> {
        let skill = req_str(&args, "skill")?;
        let prompt = opt_str(&args, "prompt");
        let agent_id = resolve_optional_agent_id(&self.runtime, opt_str(&args, "agent"))?;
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
            .call_skill(agent_id.as_deref(), skill, prompt, mode)
            .await
            .map_err(|e| e.to_string())?;
        let mut value = serde_json::to_value(&result).map_err(|e| e.to_string())?;
        let is_dispatched = matches!(result, CallSkillResult::Dispatched { .. });
        if let Some(obj) = value.as_object_mut() {
            if let CallSkillResult::Dispatched { ref agent, .. } = result {
                obj.insert("agent".to_string(), compact_agent_json(agent));
            }
            obj.insert("ok".to_string(), Value::Bool(is_dispatched));
        }
        Ok(value)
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
            group: GROUP_AGENTS_CONTROL.to_string(),
            description: "Switch Focus to an Agent and clear it from the Attention Queue.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "agent": { "type": "string", "description": "Target Agent id or name." }
                },
                "required": ["agent"]
            }),
        }
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> Result<Value, String> {
        let target = req_str(&args, "agent")?;
        let agent_id = resolve_agent_id(&self.runtime, target)?;
        let agent = self
            .runtime
            .switch_focus(&agent_id)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!({ "agent": compact_agent_json(&agent) }))
    }
}

struct ControlAgentCliTool {
    runtime: Arc<DaemonRuntime>,
}

#[async_trait]
impl Tool for ControlAgentCliTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "control_agent_cli".to_string(),
            group: GROUP_AGENTS_CONTROL.to_string(),
            description: "Drive CLI-native controls for an Agent: set_model, set_effort, set_plan_mode, compact, or clear.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "agent": { "type": "string", "description": "Target Agent id or name (defaults to Focus)." },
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
        let agent_id = resolve_optional_agent_id(&self.runtime, opt_str(&args, "agent"))?;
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
            other => return Err(format!("unknown control_agent_cli action '{other}'")),
        };
        let agent = self
            .runtime
            .control_agent_cli(agent_id.as_deref(), action)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!({ "agent": compact_agent_json(&agent) }))
    }
}
