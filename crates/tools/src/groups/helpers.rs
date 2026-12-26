use hypersession_core::{Agent, AgentStatus, ResolveMode};
use hypersession_daemon::DaemonRuntime;
use serde_json::{Map, Value, json};

pub(crate) fn compact_agent_json(agent: &Agent) -> Value {
    let mut obj = Map::new();
    obj.insert("id".to_string(), json!(agent.id));
    obj.insert("name".to_string(), json!(agent.name));
    obj.insert("cli".to_string(), json!(agent.cli.as_str()));
    obj.insert("status".to_string(), json!(agent.status.as_str()));
    if let Some(prev) = agent.previous_status {
        obj.insert("previous_status".to_string(), json!(prev.as_str()));
    }
    if let Some(branch) = agent.branch_name.as_deref().filter(|s| !s.is_empty()) {
        obj.insert("branch_name".to_string(), json!(branch));
    }
    if let Some(model) = agent.model.as_deref().filter(|s| !s.is_empty()) {
        obj.insert("model".to_string(), json!(model));
    }
    if let Some(effort) = agent.effort.as_deref().filter(|s| !s.is_empty()) {
        obj.insert("effort".to_string(), json!(effort));
    }
    if let Some(summary) = agent.last_summary.as_deref().filter(|s| !s.is_empty()) {
        obj.insert("last_summary".to_string(), json!(summary));
    }
    if let Some(needs) = agent.needs_from_user.as_deref().filter(|s| !s.is_empty()) {
        obj.insert("needs_from_user".to_string(), json!(needs));
    }
    if agent.status == AgentStatus::NeedsInput
        && let Some(q) = &agent.pending_question
    {
        obj.insert("pending_question".to_string(), q.to_compact_json());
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

pub fn resolve_optional_agent_id(
    runtime: &DaemonRuntime,
    query: Option<&str>,
) -> Result<Option<String>, String> {
    match query {
        Some(q) => Ok(Some(resolve_agent_id(runtime, q)?)),
        None => Ok(None),
    }
}

pub fn resolve_agent_id(runtime: &DaemonRuntime, query: &str) -> Result<String, String> {
    runtime
        .store()
        .resolve_agent(Some(query), ResolveMode::Default)
        .map(|agent| agent.id)
        .map_err(|e| e.to_string())
}
