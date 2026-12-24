use std::sync::Arc;

use async_trait::async_trait;
use hypersession_core::ToolSpec;
use hypersession_daemon::{DaemonError, DaemonRuntime, WorkerContext};
use serde_json::{Value, json};

use crate::groups::helpers::{opt_str, resolve_optional_worker_id};
use crate::{Tool, ToolContext};

pub const GROUP_WORKERS_READ: &str = "workers.read";

pub fn tools(runtime: Arc<DaemonRuntime>) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(ListWorkersTool {
            runtime: runtime.clone(),
        }),
        Arc::new(ListProjectsTool {
            runtime: runtime.clone(),
        }),
        Arc::new(ListModelsTool {
            runtime: runtime.clone(),
        }),
        Arc::new(ReadWorkerContextTool {
            runtime: runtime.clone(),
        }),
        Arc::new(GetWorkerDiffTool { runtime }),
    ]
}

struct ListWorkersTool {
    runtime: Arc<DaemonRuntime>,
}

#[async_trait]
impl Tool for ListWorkersTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "list_workers".to_string(),
            group: GROUP_WORKERS_READ.to_string(),
            description: "List active (or all) Workers with status, branch, Focus, summary, and needsFromUser.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "includeArchived": { "type": "boolean", "description": "Include archived Workers." }
                },
                "required": []
            }),
        }
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> Result<Value, String> {
        let include_archived = args
            .get("includeArchived")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let workers = self
            .runtime
            .store()
            .list_workers(include_archived)
            .map_err(|e| e.to_string())?;
        let focused = self
            .runtime
            .store()
            .get_focus()
            .map_err(|e| e.to_string())?;
        Ok(json!({
            "focusedWorkerId": focused,
            "workers": workers,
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
            group: GROUP_WORKERS_READ.to_string(),
            description: "List configured local git repos available for spawning Workers."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {},
                "required": []
            }),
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
            group: GROUP_WORKERS_READ.to_string(),
            description: "List available models for agy or omp Workers.".to_string(),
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

struct ReadWorkerContextTool {
    runtime: Arc<DaemonRuntime>,
}

#[async_trait]
impl Tool for ReadWorkerContextTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_worker_context".to_string(),
            group: GROUP_WORKERS_READ.to_string(),
            description: "Read recent transcript messages and tool calls for a Worker.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "worker": { "type": "string", "description": "Target Worker id or name (defaults to Focus)." },
                    "limit": { "type": "number", "description": "Number of entries to read (default 15, max 50)." }
                },
                "required": []
            }),
        }
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> Result<Value, String> {
        let worker_id = resolve_optional_worker_id(&self.runtime, opt_str(&args, "worker"))?;
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(15)
            .clamp(1, 50) as usize;
        let ctx = self
            .runtime
            .read_worker_context(worker_id.as_deref(), limit)
            .await
            .map_err(|e| e.to_string())?;
        match ctx {
            WorkerContext::Transcript { path, entries } => Ok(json!({
                "kind": "transcript",
                "path": path,
                "entries": entries,
            })),
            WorkerContext::ScreenText { text } => Ok(json!({
                "kind": "screen_text",
                "text": text,
            })),
        }
    }
}

struct GetWorkerDiffTool {
    runtime: Arc<DaemonRuntime>,
}

#[async_trait]
impl Tool for GetWorkerDiffTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "get_worker_diff".to_string(),
            group: GROUP_WORKERS_READ.to_string(),
            description: "Read current uncommitted git diff for a Worker's repo or worktree."
                .to_string(),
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
        let worker_id = match resolve_optional_worker_id(&self.runtime, opt_str(&args, "worker"))? {
            Some(id) => id,
            None => self
                .runtime
                .store()
                .get_focus()
                .map_err(|e| e.to_string())?
                .ok_or_else(|| DaemonError::WorkerNotFound("<focused>".into()).to_string())?,
        };
        let diff = self
            .runtime
            .get_worker_diff(&worker_id, 0)
            .map_err(|e| e.to_string())?;
        Ok(json!({ "workerId": worker_id, "diff": diff }))
    }
}
