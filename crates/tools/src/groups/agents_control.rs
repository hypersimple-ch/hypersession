use std::sync::Arc;

use async_trait::async_trait;
use hypersession_core::{
    CliControlAction, DispatchMode, PromptRefinementMode, QuestionAnswerInput, ToolSpec,
};
use hypersession_daemon::{CallSkillResult, DaemonRuntime};
use serde_json::{Value, json};

use crate::groups::helpers::{
    compact_agent_json, opt_str, req_str, resolve_optional_agent_id, resolve_agent_id,
};
use crate::{Tool, ToolContext, ToolTranscriptPolicy, default_format_tool_log, has_non_empty_str_arg};

fn parse_one_based_index_value(v: &Value) -> Result<usize, String> {
    v.as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .filter(|&n| n >= 1)
        .ok_or_else(|| "invalid option index (expected positive 1-based integer)".to_string())
}

fn parse_options_array(v: &Value) -> Result<Vec<usize>, String> {
    let arr = v
        .as_array()
        .ok_or_else(|| "invalid 'options' parameter (expected array of 1-based integers)".to_string())?;
    arr.iter().map(parse_one_based_index_value).collect()
}

fn parse_answers_array(v: &Value) -> Result<Vec<QuestionAnswerInput>, String> {
    let arr = v
        .as_array()
        .ok_or_else(|| "invalid 'answers' parameter (expected array of answer objects)".to_string())?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item
            .as_object()
            .ok_or_else(|| "invalid entry in 'answers' (expected object)".to_string())?;
        let text = obj
            .get("message")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        let options = if let Some(opts_val) = obj.get("options").filter(|v| !v.is_null()) {
            parse_options_array(opts_val)?
        } else if let Some(opt_val) = obj.get("option").filter(|v| !v.is_null()) {
            vec![parse_one_based_index_value(opt_val)?]
        } else {
            Vec::new()
        };
        if options.is_empty() && text.is_empty() {
            return Err("each entry in 'answers' must include 'option', 'options', or 'message'".to_string());
        }
        out.push(QuestionAnswerInput { text, options });
    }
    Ok(out)
}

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
            description: "Send a directive to the focused Agent (by default when no agent is specified), an immediate mid-turn follow-up, or a reply to an Agent's pending question (automatically selects single/multi-select TUI options or submits free-text when status == needs_input, without cancelling active turns). Supports advancing question by question or answering multiple consecutive questions in one call via 'answers'.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "message": { "type": "string", "description": "Full, faithful directive, follow-up clarification, or reply to a pending question for the Agent. Preserve all user details, constraints, examples, and context; do NOT over-summarize to match spoken brevity. Optional when replying via 'option', 'options', or 'answers'." },
                    "agent": { "type": "string", "description": "Target Agent id or name (defaults to Focus)." },
                    "option": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional 1-based option index (e.g. 1, 2, 3) when replying to an Agent whose status is needs_input with listed pending_question options and the user picks one of those options cleanly without extra free-text constraints. Omit for free-text ('Other') replies, when adding extra constraints beyond the option label, or for normal dispatches."
                    },
                    "options": {
                        "type": "array",
                        "items": { "type": "integer" },
                        "description": "Optional list of 1-based option indices for a multi_select pending_question (e.g. [1, 3])."
                    },
                    "answers": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "option": { "type": "integer", "description": "1-based option index for single-select." },
                                "options": {
                                    "type": "array",
                                    "items": { "type": "integer" },
                                    "description": "1-based option indices for multi_select."
                                },
                                "message": { "type": "string", "description": "Free-text ('Other') answer or spoken answer text." }
                            }
                        },
                        "description": "Optional ordered list of answers for consecutive pending_question items (starting from the current active question) when the user answers multiple questions in one turn."
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["steer", "queue", "interrupt"],
                        "description": "Delivery mode: default 'steer' (steers omp immediately; delivers mid-turn to agy after the current step without waiting for turn end or cancelling). Use 'queue' to defer delivery until the Agent stops its current turn on both omp and agy, and 'interrupt' only on explicit user stop/override request."
                    },
                    "skip_clarification": {
                        "type": "boolean",
                        "description": "Set true only when the user explicitly asks to send directly or skip clarification questions."
                    }
                },
                "required": []
            }),
        }
    }

    fn changes_focus(&self, args: &Value) -> bool {
        has_non_empty_str_arg(args, "agent")
    }

    fn waits_for_focus_changes(&self) -> bool {
        true
    }

    fn deduplicates_dispatch(&self) -> bool {
        true
    }

    fn transcript_policy(&self, args: &Value) -> ToolTranscriptPolicy {
        if args
            .get("mode")
            .and_then(Value::as_str)
            .map(str::trim)
            == Some("interrupt")
        {
            return ToolTranscriptPolicy::Refine {
                mode: PromptRefinementMode::Dispatch,
                target_field: "message",
            };
        }
        if args.get("option").is_some_and(|v| !v.is_null())
            || args.get("options").is_some_and(|v| !v.is_null())
            || args.get("answers").is_some_and(|v| !v.is_null())
        {
            return ToolTranscriptPolicy::ClearOnly {
                clear_on_error: false,
            };
        }
        ToolTranscriptPolicy::DeferredDispatch
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> Result<Value, String> {
        let message = opt_str(&args, "message");
        let agent_id = resolve_optional_agent_id(&self.runtime, opt_str(&args, "agent"))?;
        let option = match args.get("option") {
            None | Some(Value::Null) => None,
            Some(v) => Some(parse_one_based_index_value(v)?),
        };
        let options = match args.get("options") {
            None | Some(Value::Null) => None,
            Some(v) => Some(parse_options_array(v)?),
        };
        let answers = match args.get("answers") {
            None | Some(Value::Null) => None,
            Some(v) => Some(parse_answers_array(v)?),
        };
        if message.is_none()
            && option.is_none()
            && options.as_ref().is_none_or(Vec::is_empty)
            && answers.as_ref().is_none_or(Vec::is_empty)
        {
            return Err("missing required parameter 'message' (or 'option'/'options'/'answers' for a pending question)".to_string());
        }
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
            .dispatch_to_agent_with_answers(
                agent_id.as_deref(),
                message,
                mode,
                option,
                options,
                answers,
            )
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
            description: "Resolve a CLI skill, custom slash command, or built-in native slash command (e.g. /btw, /usage, /plan, /browser, /goal, /boost, /swarm, /diff, /context, /copy, /compact, /clear) by name or alias for the focused Agent (by default when no agent is specified) and dispatch it with an optional faithfully preserved prompt. Side/UI commands such as /btw and /usage run immediately with Enter without interrupting or altering the Agent's main turn. Returns close suggestions without dispatching if not found or ambiguous.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "skill": {
                        "type": "string",
                        "description": "Skill, custom command, or native slash command name/alias as spoken or typed (e.g. 'Grill Me', 'btw', 'by the way', 'usage', 'browser', 'code-review', 'mergeit', '/plan /grill-me')."
                    },
                    "prompt": {
                        "type": "string",
                        "description": "Optional full, faithful directive, side question, or command argument appended after the slash command (e.g. 'btw' for /copy, 'off' for /thinking, 'board' for /swarm). Preserve all user details, constraints, examples, and context; do NOT over-summarize to match spoken brevity."
                    },
                    "agent": {
                        "type": "string",
                        "description": "Target Agent id or name (defaults to Focus)."
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["steer", "queue", "interrupt"],
                        "description": "Delivery mode: default 'steer' (delivers mid-turn without cancelling on both omp and agy). Use 'queue' to defer delivery until the Agent stops its current turn on both omp and agy, and 'interrupt' only on explicit user stop/override request."
                    },
                    "skip_clarification": {
                        "type": "boolean",
                        "description": "Set true only when the user explicitly asks to send directly or skip clarification questions."
                    }
                },
                "required": ["skill"]
            }),
        }
    }

    fn changes_focus(&self, args: &Value) -> bool {
        has_non_empty_str_arg(args, "agent")
    }

    fn waits_for_focus_changes(&self) -> bool {
        true
    }

    fn normalize_args(&self, args: &mut Value) {
        if !has_non_empty_str_arg(args, "prompt")
            && let Some(obj) = args.as_object_mut()
        {
            obj.remove("prompt");
        }
    }

    fn transcript_policy(&self, args: &Value) -> ToolTranscriptPolicy {
        if let Some(prompt) = opt_str(args, "prompt") {
            let skill_name = args
                .get("skill")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if hypersession_daemon::should_refine_skill_prompt(skill_name, prompt) {
                ToolTranscriptPolicy::Refine {
                    mode: PromptRefinementMode::Skill {
                        skill_name: skill_name.to_string(),
                    },
                    target_field: "prompt",
                }
            } else {
                ToolTranscriptPolicy::ClearOnly {
                    clear_on_error: false,
                }
            }
        } else {
            ToolTranscriptPolicy::ClearOnly {
                clear_on_error: false,
            }
        }
    }

    fn format_log(&self, args: &Value, output: &Value) -> (bool, String) {
        let extra = output
            .get("skill")
            .and_then(Value::as_str)
            .or_else(|| output.get("query").and_then(Value::as_str))
            .or_else(|| args.get("skill").and_then(Value::as_str));
        let parts: Vec<&str> = extra.into_iter().collect();
        default_format_tool_log("call_skill", args, output, &parts, Some("status"))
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

    fn changes_focus(&self, _args: &Value) -> bool {
        true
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
                    "value": { "type": "string", "description": "Optional value for set_model, set_effort, or set_plan_mode. For set_effort, pass a single level: minimal, low, medium, high, xhigh, or max (never combined values like 'high-medium')." },
                    "role": {
                        "type": "string",
                        "enum": ["planner", "executor", "both"],
                        "description": "Optional Orchestrator role for set_effort on AGY (defaults to planner when Orchestrator is active). Call set_effort separately for planner and executor when they need different levels."
                    }
                },
                "required": ["action"]
            }),
        }
    }

    fn changes_focus(&self, args: &Value) -> bool {
        has_non_empty_str_arg(args, "agent")
    }

    fn transcript_policy(&self, _args: &Value) -> ToolTranscriptPolicy {
        ToolTranscriptPolicy::ClearOnly {
            clear_on_error: true,
        }
    }

    fn format_log(&self, args: &Value, output: &Value) -> (bool, String) {
        let parts: Vec<&str> = args
            .get("action")
            .and_then(Value::as_str)
            .into_iter()
            .collect();
        default_format_tool_log("control_agent_cli", args, output, &parts, None)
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
                    .ok_or_else(|| "missing 'value' for set_effort".to_string())?;
                let role = opt_str(&args, "role");
                let encoded = match role {
                    None => effort.to_string(),
                    Some(r @ ("planner" | "executor" | "both")) => {
                        if effort.contains(':') {
                            effort.to_string()
                        } else {
                            format!("{r}:{effort}")
                        }
                    }
                    Some(other) => {
                        return Err(format!(
                            "invalid 'role' '{other}' for set_effort (expected planner, executor, or both)"
                        ));
                    }
                };
                CliControlAction::SetEffort(encoded)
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
