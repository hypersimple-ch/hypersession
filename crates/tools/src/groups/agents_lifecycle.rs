use std::sync::Arc;

use async_trait::async_trait;
use hypersession_core::{AgentCli, PromptRefinementMode, ToolSpec};
use hypersession_daemon::{CreateAgentParams, DaemonRuntime, RestoreAgentParams};
use serde_json::{Value, json};

use crate::groups::helpers::{
    compact_agent_json, opt_str, req_str, resolve_optional_agent_id, resolve_agent_id,
};
use crate::{Tool, ToolContext, ToolTranscriptPolicy, default_format_tool_log, has_non_empty_str_arg};

pub const GROUP_AGENTS_LIFECYCLE: &str = "agents.lifecycle";

pub fn tools(runtime: Arc<DaemonRuntime>) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(CreateAgentTool {
            runtime: runtime.clone(),
        }),
        Arc::new(CancelAgentTool {
            runtime: runtime.clone(),
        }),
        Arc::new(ArchiveAgentTool {
            runtime: runtime.clone(),
        }),
        Arc::new(ResetAgentBranchTool {
            runtime: runtime.clone(),
        }),
        Arc::new(RestoreAgentTool { runtime }),
    ]
}

struct CreateAgentTool {
    runtime: Arc<DaemonRuntime>,
}

#[async_trait]
impl Tool for CreateAgentTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "create_agent".to_string(),
            group: GROUP_AGENTS_LIFECYCLE.to_string(),
            description: "Fuzzy-match project, acquire a reusable git worktree from the sibling pool, assign a unique short fictional name if omitted, and spawn using configured SQLite defaults (never ask for a model or task first). Call immediately as soon as a project (plus any optional model, provider, branch, or name) is known, omitting prompt for an idle Agent so its terminal surface opens and receives Focus right away; include prompt only when a task is given in the same utterance. Returns the created Agent and resolved baseBranch.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "Project name or path." },
                    "name": { "type": "string", "description": "Optional Agent display name (auto-assigned if omitted)." },
                    "model": { "type": "string", "description": "Optional model identifier override (defaults to configured SQLite default)." },
                    "provider": { "type": "string", "description": "Optional CLI provider override ('agy' or 'omp'; defaults to configured SQLite default)." },
                    "prompt": { "type": "string", "description": "Optional full, faithful initial task prompt when the user states a task in the same utterance. Preserve all user details, constraints, examples, and context; do NOT over-summarize to match spoken brevity. Omit by default to spawn an idle Agent immediately." },
                    "useWorktree": { "type": "boolean", "description": "Use the reusable git worktree pool (default true)." },
                    "branchName": { "type": "string", "description": "Optional branch name to check out (defaults to a new agent/<name> branch). Pass an existing branch like 'main' to work directly on that branch." },
                    "baseBranch": { "type": "string", "description": "Optional local base branch or ref to branch from when creating a new branch (defaults to local main, master, then HEAD)." },
                    "focus": { "type": "boolean", "description": "Switch Focus to the new Agent (default true)." }
                },
                "required": ["project"]
            }),
        }
    }

    fn changes_focus(&self, args: &Value) -> bool {
        args.get("focus").and_then(Value::as_bool).unwrap_or(true)
    }

    fn transcript_policy(&self, args: &Value) -> ToolTranscriptPolicy {
        if has_non_empty_str_arg(args, "prompt") {
            ToolTranscriptPolicy::Refine {
                mode: PromptRefinementMode::InlineAgentCreate,
                target_field: "prompt",
            }
        } else {
            ToolTranscriptPolicy::None
        }
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> Result<Value, String> {
        let project = req_str(&args, "project")?;
        let cli = match opt_str(&args, "provider") {
            Some(raw) => Some(
                AgentCli::parse(&raw.to_ascii_lowercase())
                    .ok_or_else(|| format!("invalid provider '{raw}' (expected 'agy' or 'omp')"))?,
            ),
            None => None,
        };
        let params = CreateAgentParams {
            project: project.to_string(),
            cli,
            name: opt_str(&args, "name").map(str::to_string),
            model: opt_str(&args, "model").map(str::to_string),
            prompt: opt_str(&args, "prompt").map(str::to_string),
            use_worktree: args.get("useWorktree").and_then(Value::as_bool),
            branch_name: opt_str(&args, "branchName").map(str::to_string),
            base_branch: opt_str(&args, "baseBranch").map(str::to_string),
            focus: args.get("focus").and_then(Value::as_bool).unwrap_or(true),
        };
        let created = self
            .runtime
            .create_agent_detailed(params)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!({
            "agent": compact_agent_json(&created.agent),
            "baseBranch": created.base_branch,
        }))
    }
}

struct CancelAgentTool {
    runtime: Arc<DaemonRuntime>,
}

#[async_trait]
impl Tool for CancelAgentTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "cancel_agent".to_string(),
            group: GROUP_AGENTS_LIFECYCLE.to_string(),
            description: "Cancel an Agent's running turn. Only call on explicit user stop/cancel request.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "agent": { "type": "string", "description": "Target Agent id or name (defaults to Focus)." }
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
        let agent = self
            .runtime
            .cancel_agent(agent_id.as_deref())
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!({ "agent": compact_agent_json(&agent) }))
    }
}

struct ArchiveAgentTool {
    runtime: Arc<DaemonRuntime>,
}

#[async_trait]
impl Tool for ArchiveAgentTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "archive_agent".to_string(),
            group: GROUP_AGENTS_LIFECYCLE.to_string(),
            description: "Archive an Agent while retaining its worktree in the pool.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "agent": { "type": "string", "description": "Target Agent id or name." },
                    "force": { "type": "boolean", "description": "Force worktree removal even if dirty (default false)." }
                },
                "required": ["agent"]
            }),
        }
    }

    fn transcript_policy(&self, _args: &Value) -> ToolTranscriptPolicy {
        ToolTranscriptPolicy::ClearOnly {
            clear_on_error: true,
        }
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> Result<Value, String> {
        let target = req_str(&args, "agent")?;
        let agent_id = resolve_agent_id(&self.runtime, target)?;
        let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
        let agent = self
            .runtime
            .archive_agent(&agent_id, force)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!({ "agent": compact_agent_json(&agent) }))
    }
}

struct ResetAgentBranchTool {
    runtime: Arc<DaemonRuntime>,
}

#[async_trait]
impl Tool for ResetAgentBranchTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "reset_agent_branch".to_string(),
            group: GROUP_AGENTS_LIFECYCLE.to_string(),
            description: "Reset an Agent's branch from a local base branch via git checkout -B and send /clear.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "baseBranch": { "type": "string", "description": "Local base branch or commit ref to reset from." },
                    "agent": { "type": "string", "description": "Target Agent id or name (defaults to Focus)." },
                    "branchName": { "type": "string", "description": "Optional branch name (defaults to current branch or agent/<slug(name)>)." },
                    "force": { "type": "boolean", "description": "Force reset even if the worktree has uncommitted changes (default false)." }
                },
                "required": ["baseBranch"]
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
            .get("baseBranch")
            .and_then(Value::as_str)
            .into_iter()
            .collect();
        default_format_tool_log("reset_agent_branch", args, output, &parts, None)
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> Result<Value, String> {
        let base_branch = req_str(&args, "baseBranch")?;
        let agent_id = resolve_optional_agent_id(&self.runtime, opt_str(&args, "agent"))?;
        let branch_name = opt_str(&args, "branchName");
        let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
        let agent = self
            .runtime
            .reset_agent_branch(agent_id.as_deref(), base_branch, branch_name, force)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!({ "agent": compact_agent_json(&agent) }))
    }
}

struct RestoreAgentTool {
    runtime: Arc<DaemonRuntime>,
}

#[async_trait]
impl Tool for RestoreAgentTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "restore_agent".to_string(),
            group: GROUP_AGENTS_LIFECYCLE.to_string(),
            description: "Restore one Interrupted Agent (by name or ID) or all Interrupted Agents in place, preserving identity, worktree, branch, and session.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "agent": { "type": "string", "description": "Target Interrupted Agent id or name (mutually exclusive with all)." },
                    "all": { "type": "boolean", "description": "Restore all Interrupted Agents without shifting Focus (mutually exclusive with agent)." },
                    "resumeTurn": { "type": "boolean", "description": "Optional override to continue the interrupted turn (defaults to true when previous_status was running)." },
                    "prompt": { "type": "string", "description": "Optional resume prompt when continuing the turn." },
                    "focus": { "type": "boolean", "description": "Switch Focus to the restored Agent on single restore (default true; ignored when all is true)." }
                },
                "required": []
            }),
        }
    }

    fn changes_focus(&self, args: &Value) -> bool {
        let all = args.get("all").and_then(Value::as_bool).unwrap_or(false);
        if all {
            return false;
        }
        args.get("focus").and_then(Value::as_bool).unwrap_or(true)
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> Result<Value, String> {
        let agent_target = opt_str(&args, "agent");
        let all = args.get("all").and_then(Value::as_bool).unwrap_or(false);
        let resume_turn = args.get("resumeTurn").and_then(Value::as_bool);
        let prompt = opt_str(&args, "prompt");

        if all && agent_target.is_some() {
            return Err("parameters 'agent' and 'all' are mutually exclusive".to_string());
        }
        if !all && agent_target.is_none() {
            return Err("must specify either 'agent' or 'all': true".to_string());
        }

        if all {
            let batch = self
                .runtime
                .restore_all_interrupted(resume_turn, prompt)
                .await
                .map_err(|e| e.to_string())?;
            let restored: Vec<Value> = batch.restored.iter().map(compact_agent_json).collect();
            return Ok(json!({
                "restored": restored,
                "failed": batch.failed,
            }));
        }

        let agent_id = resolve_agent_id(&self.runtime, agent_target.unwrap())?;
        let focus = args.get("focus").and_then(Value::as_bool).unwrap_or(true);
        let params = RestoreAgentParams {
            agent: Some(agent_id),
            resume_turn,
            prompt: prompt.map(str::to_string),
            focus,
        };
        let agent = self
            .runtime
            .restore_agent(params)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!({ "agent": compact_agent_json(&agent) }))
    }
}
