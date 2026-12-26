use std::sync::Arc;

use async_trait::async_trait;
use hypersession_core::ToolSpec;
use hypersession_daemon::{DaemonRuntime, AgentContext};
use serde_json::{Value, json};

use crate::groups::helpers::{compact_agent_json, opt_str, resolve_optional_agent_id};
use crate::{Tool, ToolContext, ToolTranscriptPolicy, has_non_empty_str_arg};

pub const GROUP_AGENTS_READ: &str = "agents.read";
pub const MAX_CONTEXT_ENTRY_CHARS: usize = 600;
pub const MAX_CONTEXT_TOTAL_CHARS: usize = 4_000;

pub fn tools(runtime: Arc<DaemonRuntime>) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(ListAgentsTool {
            runtime: runtime.clone(),
        }),
        Arc::new(ListProjectsTool {
            runtime: runtime.clone(),
        }),
        Arc::new(ListModelsTool {
            runtime: runtime.clone(),
        }),
        Arc::new(ReadAgentContextTool { runtime }),
    ]
}

struct ListAgentsTool {
    runtime: Arc<DaemonRuntime>,
}

#[async_trait]
impl Tool for ListAgentsTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "list_agents".to_string(),
            group: GROUP_AGENTS_READ.to_string(),
            description: "List active (or all) Agents with cli, model, effort (thinking level), status, branch, Focus, summary, and needsFromUser.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "includeArchived": { "type": "boolean", "description": "Include archived Agents." }
                },
                "required": []
            }),
        }
    }

    fn transcript_policy(&self, _args: &Value) -> ToolTranscriptPolicy {
        ToolTranscriptPolicy::ClearOnly {
            clear_on_error: true,
        }
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> Result<Value, String> {
        let include_archived = args
            .get("includeArchived")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let agents = self
            .runtime
            .store()
            .list_agents(include_archived)
            .map_err(|e| e.to_string())?;
        let focused = self
            .runtime
            .store()
            .get_focus()
            .map_err(|e| e.to_string())?;
        let compact_agents: Vec<Value> = agents.iter().map(compact_agent_json).collect();
        Ok(json!({
            "focusedAgentId": focused,
            "agents": compact_agents,
        }))
    }
}

struct ListProjectsTool {
    runtime: Arc<DaemonRuntime>,
}

#[async_trait]
impl Tool for ListProjectsTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "list_projects".to_string(),
            group: GROUP_AGENTS_READ.to_string(),
            description: "List configured local git repos available for spawning Agents. Do NOT call this before create_agent when the user already named a project (create_agent resolves project names directly); only call when the user asks what projects exist or after create_agent fails to resolve a project."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {},
                "required": []
            }),
        }
    }

    fn transcript_policy(&self, _args: &Value) -> ToolTranscriptPolicy {
        ToolTranscriptPolicy::ClearOnly {
            clear_on_error: true,
        }
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> Result<Value, String> {
        let projects = self
            .runtime
            .list_projects(None)
            .map_err(|e| e.to_string())?;
        Ok(json!({ "projects": projects }))
    }
}

struct ListModelsTool {
    runtime: Arc<DaemonRuntime>,
}

#[async_trait]
impl Tool for ListModelsTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "list_models".to_string(),
            group: GROUP_AGENTS_READ.to_string(),
            description: "List available models for agy or omp Agents.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Optional search filter." },
                    "provider": { "type": "string", "description": "Optional CLI provider ('agy' or 'omp')." }
                },
                "required": []
            }),
        }
    }

    fn transcript_policy(&self, _args: &Value) -> ToolTranscriptPolicy {
        ToolTranscriptPolicy::ClearOnly {
            clear_on_error: true,
        }
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> Result<Value, String> {
        let query = opt_str(&args, "query");
        let provider_filter = opt_str(&args, "provider");
        let mut models = self.runtime.list_models(query).await;
        if let Some(provider) = provider_filter {
            match provider.to_ascii_lowercase().as_str() {
                "omp" => models.retain(|m| m.contains('/')),
                "agy" => models.retain(|m| !m.contains('/')),
                other => {
                    return Err(format!(
                        "invalid provider '{other}' (expected 'agy' or 'omp')"
                    ));
                }
            }
        }
        Ok(json!({ "models": models }))
    }
}

struct ReadAgentContextTool {
    runtime: Arc<DaemonRuntime>,
}

#[async_trait]
impl Tool for ReadAgentContextTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_agent_context".to_string(),
            group: GROUP_AGENTS_READ.to_string(),
            description: "Read recent transcript messages and tool calls for an Agent.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "agent": { "type": "string", "description": "Target Agent id or name (defaults to Focus)." },
                    "limit": { "type": "number", "description": "Number of entries to read (default 15, max 50)." }
                },
                "required": []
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

    async fn execute(&self, args: Value, _ctx: ToolContext) -> Result<Value, String> {
        let agent_id = resolve_optional_agent_id(&self.runtime, opt_str(&args, "agent"))?;
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(15)
            .clamp(1, 50) as usize;
        let ctx = self
            .runtime
            .read_agent_context(agent_id.as_deref(), limit)
            .await
            .map_err(|e| e.to_string())?;
        match ctx {
            AgentContext::Transcript { entries, .. } => {
                let mut total_chars = 0usize;
                let mut truncated = false;
                let mut kept_rev = Vec::new();
                for entry in entries.into_iter().rev() {
                    let collapsed = entry.text.split_whitespace().collect::<Vec<_>>().join(" ");
                    let text = if collapsed.chars().count() > MAX_CONTEXT_ENTRY_CHARS {
                        truncated = true;
                        let mut out: String = collapsed
                            .chars()
                            .take(MAX_CONTEXT_ENTRY_CHARS.saturating_sub(1))
                            .collect();
                        out.push('…');
                        out
                    } else {
                        collapsed
                    };
                    let len = text.chars().count();
                    if !kept_rev.is_empty() && total_chars + len > MAX_CONTEXT_TOTAL_CHARS {
                        truncated = true;
                        break;
                    }
                    total_chars += len;
                    kept_rev.push(json!({
                        "role": entry.role,
                        "text": text,
                    }));
                }
                kept_rev.reverse();
                let mut out = json!({
                    "kind": "transcript",
                    "entries": kept_rev,
                });
                if truncated {
                    out["truncated"] = json!(true);
                }
                Ok(out)
            }
            AgentContext::ScreenText { text } => {
                const TRUNCATION_PREFIX: &str = "… [truncated]\n";
                let char_count = text.chars().count();
                if char_count > MAX_CONTEXT_TOTAL_CHARS {
                    let keep = MAX_CONTEXT_TOTAL_CHARS
                        .saturating_sub(TRUNCATION_PREFIX.chars().count());
                    let skip = char_count.saturating_sub(keep);
                    let tail: String = text.chars().skip(skip).collect();
                    Ok(json!({
                        "kind": "screen_text",
                        "text": format!("{TRUNCATION_PREFIX}{tail}"),
                        "truncated": true,
                    }))
                } else {
                    Ok(json!({
                        "kind": "screen_text",
                        "text": text,
                    }))
                }
            }
        }
    }
}
