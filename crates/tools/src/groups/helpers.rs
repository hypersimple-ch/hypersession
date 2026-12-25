use hypersession_core::{Agent, AgentStatus, PendingQuestion};
use hypersession_daemon::{DaemonError, DaemonRuntime};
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
    if let Some(summary) = agent.last_summary.as_deref().filter(|s| !s.is_empty()) {
        obj.insert("last_summary".to_string(), json!(summary));
    }
    if let Some(needs) = agent.needs_from_user.as_deref().filter(|s| !s.is_empty()) {
        obj.insert("needs_from_user".to_string(), json!(needs));
    }
    if agent.status == AgentStatus::NeedsInput
        && let Some(q) = &agent.pending_question
    {
        let mut pq = Map::new();
        pq.insert("question".to_string(), json!(q.question));
        let current_item = q.current_item();
        if let Some(ref item) = current_item {
            if !item.options.is_empty() {
                let options: Vec<String> = (0..item.options.len())
                    .map(|i| PendingQuestion::format_option_label(item, i))
                    .collect();
                pq.insert("options".to_string(), json!(options));
            }
            if item.multi_select {
                pq.insert("multi_select".to_string(), json!(true));
            }
        } else {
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
        }
        if q.is_multi_question() {
            pq.insert("question_number".to_string(), json!(q.current_index + 1));
            pq.insert("total_questions".to_string(), json!(q.total_questions()));
            let remaining: Vec<Value> = q
                .remaining_items()
                .into_iter()
                .map(|(idx, item)| {
                    let mut entry = Map::new();
                    entry.insert("number".to_string(), json!(idx + 1));
                    entry.insert("question".to_string(), json!(item.question));
                    if let Some(header) = item.header.as_deref().filter(|s| !s.is_empty()) {
                        entry.insert("header".to_string(), json!(header));
                    }
                    if !item.options.is_empty() {
                        let opts: Vec<String> = (0..item.options.len())
                            .map(|i| PendingQuestion::format_option_label(&item, i))
                            .collect();
                        entry.insert("options".to_string(), json!(opts));
                    }
                    if item.multi_select {
                        entry.insert("multi_select".to_string(), json!(true));
                    }
                    Value::Object(entry)
                })
                .collect();
            pq.insert("remaining_questions".to_string(), Value::Array(remaining));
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
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err("empty agent identifier".to_string());
    }

    if let Some(exact) = runtime
        .store()
        .get_agent(trimmed)
        .map_err(|e| e.to_string())?
    {
        return Ok(exact.id);
    }

    let lower = trimmed.to_lowercase();
    let agents: Vec<Agent> = runtime
        .store()
        .list_agents(true)
        .map_err(|e| e.to_string())?;

    // Prefer live exact name match, then live substring match, then archived exact name match.
    if let Some(w) = agents
        .iter()
        .find(|w| w.status != AgentStatus::Archived && w.name.to_lowercase() == lower)
    {
        return Ok(w.id.clone());
    }
    let live_matches: Vec<&Agent> = agents
        .iter()
        .filter(|w| {
            w.status != AgentStatus::Archived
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
        return Err(format!("ambiguous agent '{trimmed}': matches {names}"));
    }
    if let Some(w) = agents.iter().find(|w| w.name.to_lowercase() == lower) {
        return Ok(w.id.clone());
    }

    Err(DaemonError::AgentNotFound(trimmed.to_string()).to_string())
}
