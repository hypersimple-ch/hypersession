use hypersession_core::{Worker, WorkerStatus};
use hypersession_daemon::{DaemonError, DaemonRuntime};
use serde_json::{Map, Value, json};

pub(crate) fn compact_worker_json(worker: &Worker) -> Value {
    let mut obj = Map::new();
    obj.insert("id".to_string(), json!(worker.id));
    obj.insert("name".to_string(), json!(worker.name));
    obj.insert("cli".to_string(), json!(worker.cli.as_str()));
    obj.insert("status".to_string(), json!(worker.status.as_str()));
    if let Some(branch) = worker.branch_name.as_deref().filter(|s| !s.is_empty()) {
        obj.insert("branch_name".to_string(), json!(branch));
    }
    if let Some(model) = worker.model.as_deref().filter(|s| !s.is_empty()) {
        obj.insert("model".to_string(), json!(model));
    }
    if let Some(summary) = worker.last_summary.as_deref().filter(|s| !s.is_empty()) {
        obj.insert("last_summary".to_string(), json!(summary));
    }
    if let Some(needs) = worker.needs_from_user.as_deref().filter(|s| !s.is_empty()) {
        obj.insert("needs_from_user".to_string(), json!(needs));
    }
    if worker.status == WorkerStatus::NeedsInput
        && let Some(q) = &worker.pending_question
    {
        let mut pq = Map::new();
        pq.insert("question".to_string(), json!(q.question));
        if !q.options.is_empty() {
            let options: Vec<String> = q
                .options
                .iter()
                .enumerate()
                .map(|(i, o)| format!("{}. {}", i + 1, o.label))
                .collect();
            pq.insert("options".to_string(), json!(options));
        }
        if q.multi_select {
            pq.insert("multi_select".to_string(), json!(true));
        }
        obj.insert("pending_question".to_string(), Value::Object(pq));
    }
    Value::Object(obj)
}

pub fn opt_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub fn req_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    opt_str(args, key).ok_or_else(|| format!("missing required parameter '{key}'"))
}

pub fn resolve_optional_worker_id(
    runtime: &DaemonRuntime,
    query: Option<&str>,
) -> Result<Option<String>, String> {
    match query {
        Some(q) => Ok(Some(resolve_worker_id(runtime, q)?)),
        None => Ok(None),
    }
}

pub fn resolve_worker_id(runtime: &DaemonRuntime, query: &str) -> Result<String, String> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err("empty worker identifier".to_string());
    }

    if let Some(exact) = runtime
        .store()
        .get_worker(trimmed)
        .map_err(|e| e.to_string())?
    {
        return Ok(exact.id);
    }

    let lower = trimmed.to_lowercase();
    let workers: Vec<Worker> = runtime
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
                && (w.id.to_lowercase().contains(&lower) || w.name.to_lowercase().contains(&lower))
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
