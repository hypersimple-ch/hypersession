use std::sync::Arc;

use async_trait::async_trait;
use hypersession_core::{ToolSpec, WorkerCli};
use hypersession_daemon::{CreateWorkerParams, DaemonRuntime};
use serde_json::{Value, json};

use crate::groups::helpers::{opt_str, req_str, resolve_optional_worker_id, resolve_worker_id};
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
        Arc::new(ArchiveWorkerTool { runtime }),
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
            description: "Fuzzy-match project, auto-create isolated git worktree when repo shared (or useWorktree: true), spawn Worker, and optionally set Focus. Ask user for model first if unspecified.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "Project name or path." },
                    "name": { "type": "string", "description": "Optional Worker display name." },
                    "model": { "type": "string", "description": "Model identifier to launch with." },
                    "provider": { "type": "string", "description": "CLI provider ('agy' or 'omp')." },
                    "prompt": { "type": "string", "description": "Initial task prompt." },
                    "useWorktree": { "type": "boolean", "description": "Create an isolated git worktree." },
                    "branchName": { "type": "string", "description": "Optional branch name for worktree." },
                    "focus": { "type": "boolean", "description": "Switch Focus to the new Worker (default true)." }
                },
                "required": ["project"]
            }),
        }
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> Result<Value, String> {
        let project = req_str(&args, "project")?;
        let cli = match opt_str(&args, "provider") {
            Some(raw) => WorkerCli::parse(&raw.to_ascii_lowercase())
                .ok_or_else(|| format!("invalid provider '{raw}' (expected 'agy' or 'omp')"))?,
            None => WorkerCli::Omp,
        };
        let params = CreateWorkerParams {
            project: project.to_string(),
            cli,
            name: opt_str(&args, "name").map(str::to_string),
            model: opt_str(&args, "model").map(str::to_string),
            prompt: opt_str(&args, "prompt").map(str::to_string),
            use_worktree: args.get("useWorktree").and_then(Value::as_bool),
            branch_name: opt_str(&args, "branchName").map(str::to_string),
            focus: args.get("focus").and_then(Value::as_bool).unwrap_or(true),
        };
        let worker = self
            .runtime
            .create_worker(params)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!({ "worker": worker }))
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
        Ok(json!({ "worker": worker }))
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
            description: "Archive a finished Worker; remove worktree only if clean (or force: true). Never auto-merge or delete branch.".to_string(),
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
        Ok(json!({ "worker": worker }))
    }
}
