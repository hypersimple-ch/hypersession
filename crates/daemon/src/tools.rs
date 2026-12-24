use std::sync::Arc;

use chrono::Utc;
use hypersession_core::{
    DispatchMode, OrchestratorMessage, OrchestratorRole, Worker, WorkerCli, WorkerStatus,
};
use hypersession_terminal::CliControlAction;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{CreateWorkerParams, DaemonError, DaemonRuntime, WorkerContext};

/// Executes all 14 Orchestrator tools declared in `hypersession_voice::prompt`
/// against `DaemonRuntime`, logging every invocation as an `OrchestratorRole::Tool`
/// message in SQLite, notifying TUI subscribers, and returning structured JSON so
/// domain errors never crash the live voice session.
pub struct OrchestratorToolExecutor {
    runtime: Arc<DaemonRuntime>,
}

impl OrchestratorToolExecutor {
    pub fn new(runtime: Arc<DaemonRuntime>) -> Self {
        Self { runtime }
    }

    pub fn runtime(&self) -> &Arc<DaemonRuntime> {
        &self.runtime
    }

    /// Executes a tool call by name and JSON arguments, returning structured JSON.
    /// Always includes `"ok": true | false`.
    pub async fn execute(&self, name: &str, args: &Value) -> Value {
        let result = self.dispatch(name, args).await;
        let (ok, payload) = match result {
            Ok(mut val) => {
                if let Some(obj) = val.as_object_mut() {
                    obj.entry("ok".to_string()).or_insert(Value::Bool(true));
                }
                (true, val)
            }
            Err(err) => (false, json!({ "ok": false, "error": err })),
        };

        self.log_tool_call(name, ok, &payload);
        payload
    }

    async fn dispatch(&self, name: &str, args: &Value) -> Result<Value, String> {
        match name {
            "list_workers" => self.list_workers(args),
            "list_projects" => self.list_projects(),
            "list_models" => self.list_models(args).await,
            "create_worker" => self.create_worker(args).await,
            "dispatch_to_worker" => self.dispatch_to_worker(args).await,
            "answer_worker_question" => self.answer_worker_question(args).await,
            "switch_focus" => self.switch_focus(args).await,
            "read_worker_context" => self.read_worker_context(args).await,
            "get_worker_diff" => self.get_worker_diff(args),
            "cancel_worker" => self.cancel_worker(args).await,
            "archive_worker" => self.archive_worker(args).await,
            "drain_attention_queue" => self.drain_attention_queue().await,
            "control_worker_cli" => self.control_worker_cli(args).await,
            "reset_worker_branch" => self.reset_worker_branch(args).await,
            other => Err(format!("unknown tool: {other}")),
        }
    }

    fn list_workers(&self, args: &Value) -> Result<Value, String> {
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

    fn list_projects(&self) -> Result<Value, String> {
        let projects = self
            .runtime
            .list_projects(None)
            .map_err(|e| e.to_string())?;
        Ok(json!({ "projects": projects }))
    }

    async fn list_models(&self, args: &Value) -> Result<Value, String> {
        let query = opt_str(args, "query");
        let provider_filter = opt_str(args, "provider");
        let mut models = self.runtime.list_models(query).await;
        if let Some(provider) = provider_filter {
            match provider.to_ascii_lowercase().as_str() {
                "omp" => models.retain(|m| m.contains('/')),
                "agy" => models.retain(|m| !m.contains('/')),
                other => return Err(format!("invalid provider '{other}' (expected 'agy' or 'omp')")),
            }
        }
        Ok(json!({ "models": models }))
    }

    async fn create_worker(&self, args: &Value) -> Result<Value, String> {
        let project = req_str(args, "project")?;
        let cli = match opt_str(args, "provider") {
            Some(raw) => Some(
                WorkerCli::parse(&raw.to_ascii_lowercase())
                    .ok_or_else(|| format!("invalid provider '{raw}' (expected 'agy' or 'omp')"))?,
            ),
            None => None,
        };
        let params = CreateWorkerParams {
            project: project.to_string(),
            cli,
            name: opt_str(args, "name").map(str::to_string),
            model: opt_str(args, "model").map(str::to_string),
            prompt: opt_str(args, "prompt").map(str::to_string),
            use_worktree: args.get("useWorktree").and_then(Value::as_bool),
            branch_name: opt_str(args, "branchName").map(str::to_string),
            base_branch: opt_str(args, "baseBranch").map(str::to_string),
            focus: args.get("focus").and_then(Value::as_bool).unwrap_or(true),
        };
        let created = self
            .runtime
            .create_worker_detailed(params)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!({
            "worker": created.worker,
            "baseBranch": created.base_branch,
        }))
    }

    async fn dispatch_to_worker(&self, args: &Value) -> Result<Value, String> {
        let message = req_str(args, "message")?;
        let worker_id = self.resolve_optional_worker_id(opt_str(args, "worker"))?;
        let mode = match opt_str(args, "mode") {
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
        Ok(json!({ "worker": worker, "mode": mode }))
    }

    async fn answer_worker_question(&self, args: &Value) -> Result<Value, String> {
        let answer = req_str(args, "answer")?;
        let worker_id = self.resolve_optional_worker_id(opt_str(args, "worker"))?;
        let _approve = args.get("approve").and_then(Value::as_bool).unwrap_or(true);
        let (worker, result) = self
            .runtime
            .answer_worker_question(worker_id.as_deref(), answer)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!({
            "worker": worker,
            "delivery": result,
        }))
    }

    async fn switch_focus(&self, args: &Value) -> Result<Value, String> {
        let target = req_str(args, "worker")?;
        let worker_id = self.resolve_worker_id(target)?;
        let worker = self
            .runtime
            .switch_focus(&worker_id)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!({ "worker": worker }))
    }

    async fn read_worker_context(&self, args: &Value) -> Result<Value, String> {
        let worker_id = self.resolve_optional_worker_id(opt_str(args, "worker"))?;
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

    fn get_worker_diff(&self, args: &Value) -> Result<Value, String> {
        let worker_id = match self.resolve_optional_worker_id(opt_str(args, "worker"))? {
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

    async fn cancel_worker(&self, args: &Value) -> Result<Value, String> {
        let worker_id = self.resolve_optional_worker_id(opt_str(args, "worker"))?;
        let worker = self
            .runtime
            .cancel_worker(worker_id.as_deref())
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!({ "worker": worker }))
    }

    async fn archive_worker(&self, args: &Value) -> Result<Value, String> {
        let target = req_str(args, "worker")?;
        let worker_id = self.resolve_worker_id(target)?;
        let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
        let worker = self
            .runtime
            .archive_worker(&worker_id, force)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!({ "worker": worker }))
    }

    async fn drain_attention_queue(&self) -> Result<Value, String> {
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

    async fn control_worker_cli(&self, args: &Value) -> Result<Value, String> {
        let worker_id = self.resolve_optional_worker_id(opt_str(args, "worker"))?;
        let action_str = req_str(args, "action")?;
        let value = opt_str(args, "value");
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
        Ok(json!({ "worker": worker }))
    }

    async fn reset_worker_branch(&self, args: &Value) -> Result<Value, String> {
        let base_branch = req_str(args, "baseBranch")?;
        let worker_id = self.resolve_optional_worker_id(opt_str(args, "worker"))?;
        let branch_name = opt_str(args, "branchName");
        let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
        let worker = self
            .runtime
            .reset_worker_branch(worker_id.as_deref(), base_branch, branch_name, force)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!({ "worker": worker }))
    }

    fn resolve_optional_worker_id(&self, query: Option<&str>) -> Result<Option<String>, String> {
        match query {
            Some(q) => Ok(Some(self.resolve_worker_id(q)?)),
            None => Ok(None),
        }
    }

    fn resolve_worker_id(&self, query: &str) -> Result<String, String> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Err("empty worker identifier".to_string());
        }

        if let Some(exact) = self
            .runtime
            .store()
            .get_worker(trimmed)
            .map_err(|e| e.to_string())?
        {
            return Ok(exact.id);
        }

        let lower = trimmed.to_lowercase();
        let workers: Vec<Worker> = self
            .runtime
            .store()
            .list_workers(true)
            .map_err(|e| e.to_string())?;

        // Prefer live exact name match, then live substring match, then archived exact name match.
        if let Some(w) = workers
            .iter()
            .find(|w| w.status != WorkerStatus::Archived && w.name.to_lowercase() == lower)
        {
            return Ok(w.id.clone());
        }
        let live_matches: Vec<&Worker> = workers
            .iter()
            .filter(|w| {
                w.status != WorkerStatus::Archived
                    && (w.id.to_lowercase().contains(&lower)
                        || w.name.to_lowercase().contains(&lower))
            })
            .collect();
        if live_matches.len() == 1 {
            return Ok(live_matches[0].id.clone());
        }
        if live_matches.len() > 1 {
            let names = live_matches
                .iter()
                .map(|w| w.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            return Err(format!("ambiguous worker '{trimmed}': matches {names}"));
        }
        if let Some(w) = workers.iter().find(|w| w.name.to_lowercase() == lower) {
            return Ok(w.id.clone());
        }

        Err(DaemonError::WorkerNotFound(trimmed.to_string()).to_string())
    }

    fn log_tool_call(&self, name: &str, ok: bool, payload: &Value) {
        let now = Utc::now().to_rfc3339();
        let summary = if ok {
            format!("{name} ok")
        } else {
            let err = payload
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("error");
            format!("{name} error: {err}")
        };
        let provider = self.runtime.status().provider;
        let msg = OrchestratorMessage {
            id: format!("tool-{}", Uuid::new_v4().simple()),
            role: OrchestratorRole::Tool,
            text: summary,
            tool_name: Some(name.to_string()),
            tool_ok: Some(ok),
            provider: Some(provider),
            created_at: now.clone(),
            updated_at: now,
        };
        let _ = self.runtime.record_orchestrator_message(&msg);
    }
}

fn opt_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn req_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    opt_str(args, key).ok_or_else(|| format!("missing required parameter '{key}'"))
}
