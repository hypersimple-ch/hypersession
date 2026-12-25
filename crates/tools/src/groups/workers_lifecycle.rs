use std::sync::Arc;

use async_trait::async_trait;
use hypersession_core::{ToolSpec, WorkerCli};
use hypersession_daemon::{CreateWorkerParams, DaemonRuntime};
use serde_json::{Value, json};

use crate::groups::helpers::{
    compact_worker_json, opt_str, req_str, resolve_optional_worker_id, resolve_worker_id,
};
use crate::{Tool, ToolContext};

pub const GROUP_WORKERS_LIFECYCLE: &str = "workers.lifecycle";

pub fn tools(runtime: Arc<DaemonRuntime>) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(CreateWorkerTool {
            runtime: runtime.clone(),
        }),
        Arc::new(CancelWorkerTool {
            runtime: runtime.clone(),
        }),
        Arc::new(ArchiveWorkerTool {
            runtime: runtime.clone(),
        }),
        Arc::new(ResetWorkerBranchTool { runtime }),
    ]
}

struct CreateWorkerTool {
    runtime: Arc<DaemonRuntime>,
}

#[async_trait]
impl Tool for CreateWorkerTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "create_worker".to_string(),
            group: GROUP_WORKERS_LIFECYCLE.to_string(),
            description: "Fuzzy-match project, acquire a reusable git worktree from the sibling pool, assign a unique short fictional name if omitted, and spawn using configured SQLite defaults (never ask for a model or task first). Call immediately as soon as a project (plus any optional model, provider, branch, or name) is known, omitting prompt for an idle Worker so its terminal surface opens and receives Focus right away; include prompt only when a task is given in the same utterance. Returns the created Worker and resolved baseBranch.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "Project name or path." },
                    "name": { "type": "string", "description": "Optional Worker display name (auto-assigned if omitted)." },
                    "model": { "type": "string", "description": "Optional model identifier override (defaults to configured SQLite default)." },
                    "provider": { "type": "string", "description": "Optional CLI provider override ('agy' or 'omp'; defaults to configured SQLite default)." },
                    "prompt": { "type": "string", "description": "Optional full, faithful initial task prompt when the user states a task in the same utterance. Preserve all user details, constraints, examples, and context; do NOT over-summarize to match spoken brevity. Omit by default to spawn an idle Worker immediately." },
                    "useWorktree": { "type": "boolean", "description": "Use the reusable git worktree pool (default true)." },
                    "branchName": { "type": "string", "description": "Optional branch name to check out (defaults to a new worker/<name> branch). Pass an existing branch like 'main' to work directly on that branch." },
                    "baseBranch": { "type": "string", "description": "Optional local base branch or ref to branch from when creating a new branch (defaults to local main, master, then HEAD)." },
                    "focus": { "type": "boolean", "description": "Switch Focus to the new Worker (default true)." }
                },
                "required": ["project"]
            }),
        }
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> Result<Value, String> {
        let project = req_str(&args, "project")?;
        let cli = match opt_str(&args, "provider") {
            Some(raw) => Some(
                WorkerCli::parse(&raw.to_ascii_lowercase())
                    .ok_or_else(|| format!("invalid provider '{raw}' (expected 'agy' or 'omp')"))?,
            ),
            None => None,
        };
        let params = CreateWorkerParams {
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
            .create_worker_detailed(params)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!({
            "worker": compact_worker_json(&created.worker),
            "baseBranch": created.base_branch,
        }))
    }
}

struct CancelWorkerTool {
    runtime: Arc<DaemonRuntime>,
}

#[async_trait]
impl Tool for CancelWorkerTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "cancel_worker".to_string(),
            group: GROUP_WORKERS_LIFECYCLE.to_string(),
            description: "Cancel a Worker's running turn. Only call on explicit user stop/cancel request.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "worker": { "type": "string", "description": "Target Worker id or name (defaults to Focus)." }
                },
                "required": []
            }),
        }
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> Result<Value, String> {
        let worker_id = resolve_optional_worker_id(&self.runtime, opt_str(&args, "worker"))?;
        let worker = self
            .runtime
            .cancel_worker(worker_id.as_deref())
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!({ "worker": compact_worker_json(&worker) }))
    }
}

struct ArchiveWorkerTool {
    runtime: Arc<DaemonRuntime>,
}

#[async_trait]
impl Tool for ArchiveWorkerTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "archive_worker".to_string(),
            group: GROUP_WORKERS_LIFECYCLE.to_string(),
            description: "Archive a Worker while retaining its worktree in the pool.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "worker": { "type": "string", "description": "Target Worker id or name." },
                    "force": { "type": "boolean", "description": "Force worktree removal even if dirty (default false)." }
                },
                "required": ["worker"]
            }),
        }
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> Result<Value, String> {
        let target = req_str(&args, "worker")?;
        let worker_id = resolve_worker_id(&self.runtime, target)?;
        let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
        let worker = self
            .runtime
            .archive_worker(&worker_id, force)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!({ "worker": compact_worker_json(&worker) }))
    }
}

struct ResetWorkerBranchTool {
    runtime: Arc<DaemonRuntime>,
}

#[async_trait]
impl Tool for ResetWorkerBranchTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "reset_worker_branch".to_string(),
            group: GROUP_WORKERS_LIFECYCLE.to_string(),
            description: "Reset a Worker's branch from a local base branch via git checkout -B and send /clear.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "baseBranch": { "type": "string", "description": "Local base branch or commit ref to reset from." },
                    "worker": { "type": "string", "description": "Target Worker id or name (defaults to Focus)." },
                    "branchName": { "type": "string", "description": "Optional branch name (defaults to current branch or worker/<slug(name)>)." },
                    "force": { "type": "boolean", "description": "Force reset even if the worktree has uncommitted changes (default false)." }
                },
                "required": ["baseBranch"]
            }),
        }
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> Result<Value, String> {
        let base_branch = req_str(&args, "baseBranch")?;
        let worker_id = resolve_optional_worker_id(&self.runtime, opt_str(&args, "worker"))?;
        let branch_name = opt_str(&args, "branchName");
        let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
        let worker = self
            .runtime
            .reset_worker_branch(worker_id.as_deref(), base_branch, branch_name, force)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!({ "worker": compact_worker_json(&worker) }))
    }
}
