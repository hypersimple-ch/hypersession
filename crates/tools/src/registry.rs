use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use hypersession_core::{ToolSpec, ToolSummary};
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::{Tool, ToolContext, ToolTranscriptPolicy, default_format_tool_log};

struct RegisteredTool {
    spec: ToolSpec,
    tool: Arc<dyn Tool>,
    enabled: bool,
}

#[derive(Default)]
struct RegistryInner {
    order: Vec<String>,
    tools: HashMap<String, RegisteredTool>,
    groups: HashMap<String, bool>,
}

impl RegistryInner {
    fn is_entry_active(&self, entry: &RegisteredTool) -> bool {
        let group_enabled = self.groups.get(&entry.spec.group).copied().unwrap_or(true);
        group_enabled && entry.enabled
    }

    fn upsert(&mut self, tool: Arc<dyn Tool>) {
        let spec = tool.spec();
        self.groups.entry(spec.group.clone()).or_insert(true);
        let name = spec.name.clone();
        if let Some(existing) = self.tools.get_mut(&name) {
            existing.spec = spec;
            existing.tool = tool;
        } else {
            self.order.push(name.clone());
            self.tools.insert(
                name,
                RegisteredTool {
                    spec,
                    tool,
                    enabled: true,
                },
            );
        }
    }
}

/// Dynamic thread-safe registry of Orchestrator tools supporting individual and
/// named-group registration, runtime per-tool and per-group enable/disable with
/// `watch::Receiver<u64>` revision notifications, active `ToolSpec` listing,
/// `ToolSummary` export, and structured error JSON rejection for unknown or
/// disabled tools.
pub struct ToolRegistry {
    inner: RwLock<RegistryInner>,
    revision_tx: watch::Sender<u64>,
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolRegistry {
    pub fn new() -> Self {
        let (revision_tx, _) = watch::channel(0u64);
        Self {
            inner: RwLock::new(RegistryInner::default()),
            revision_tx,
        }
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.revision_tx.subscribe()
    }

    pub fn register(&self, tool: Arc<dyn Tool>) {
        {
            let mut inner = self.inner.write().expect("tool registry lock poisoned");
            inner.upsert(tool);
        }
        self.bump_revision();
    }

    pub fn register_group(&self, group: &str, tools: Vec<Arc<dyn Tool>>) {
        {
            let mut inner = self.inner.write().expect("tool registry lock poisoned");
            inner.groups.entry(group.to_string()).or_insert(true);
            for tool in tools {
                inner.upsert(tool);
            }
        }
        self.bump_revision();
    }

    pub fn unregister(&self, name: &str) -> bool {
        let (removed, active_changed) = {
            let mut inner = self.inner.write().expect("tool registry lock poisoned");
            let Some(entry) = inner.tools.remove(name) else {
                return false;
            };
            let was_active = inner.is_entry_active(&entry);
            inner.order.retain(|n| n != name);
            (true, was_active)
        };
        if active_changed {
            self.bump_revision();
        }
        removed
    }

    pub fn unregister_group(&self, group: &str) -> usize {
        let (removed_count, active_changed) = {
            let mut inner = self.inner.write().expect("tool registry lock poisoned");
            let to_remove: Vec<String> = inner
                .tools
                .iter()
                .filter(|(_, entry)| entry.spec.group == group)
                .map(|(name, _)| name.clone())
                .collect();
            let mut had_active = false;
            for name in &to_remove {
                if let Some(entry) = inner.tools.remove(name)
                    && inner.is_entry_active(&entry)
                {
                    had_active = true;
                }
            }
            if !to_remove.is_empty() {
                inner.order.retain(|n| !to_remove.contains(n));
            }
            inner.groups.remove(group);
            (to_remove.len(), had_active)
        };
        if active_changed {
            self.bump_revision();
        }
        removed_count
    }

    pub fn set_tool_enabled(&self, name: &str, enabled: bool) -> Result<(), String> {
        let changed = {
            let mut inner = self.inner.write().expect("tool registry lock poisoned");
            let entry = inner
                .tools
                .get_mut(name)
                .ok_or_else(|| format!("unknown tool: {name}"))?;
            let changed = entry.enabled != enabled;
            entry.enabled = enabled;
            changed
        };
        if changed {
            self.bump_revision();
        }
        Ok(())
    }

    pub fn set_group_enabled(&self, group: &str, enabled: bool) -> Result<(), String> {
        let changed = {
            let mut inner = self.inner.write().expect("tool registry lock poisoned");
            let flag = inner
                .groups
                .get_mut(group)
                .ok_or_else(|| format!("unknown tool group: {group}"))?;
            let changed = *flag != enabled;
            *flag = enabled;
            changed
        };
        if changed {
            self.bump_revision();
        }
        Ok(())
    }

    pub fn is_tool_enabled(&self, name: &str) -> bool {
        let inner = self.inner.read().expect("tool registry lock poisoned");
        inner
            .tools
            .get(name)
            .is_some_and(|entry| inner.is_entry_active(entry))
    }

    pub fn is_group_enabled(&self, group: &str) -> bool {
        let inner = self.inner.read().expect("tool registry lock poisoned");
        inner.groups.get(group).copied().unwrap_or(false)
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        let inner = self.inner.read().expect("tool registry lock poisoned");
        inner.tools.get(name).map(|entry| entry.tool.clone())
    }

    /// Normalizes tool arguments using the registered tool's policy hook.
    pub fn normalize_args(&self, name: &str, args: &mut Value) {
        if let Some(tool) = self.get(name) {
            tool.normalize_args(args);
        }
    }

    /// Returns `true` if invoking `name` with `args` may shift logical Focus.
    pub fn changes_focus(&self, name: &str, args: &Value) -> bool {
        self.get(name)
            .is_some_and(|tool| tool.changes_focus(args))
    }

    /// Returns `true` if invoking `name` must wait for in-flight Focus-changing tools.
    pub fn waits_for_focus_changes(&self, name: &str) -> bool {
        self.get(name)
            .is_some_and(|tool| tool.waits_for_focus_changes())
    }

    /// Returns `true` if invoking `name` participates in dispatch deduplication.
    pub fn deduplicates_dispatch(&self, name: &str) -> bool {
        self.get(name)
            .is_some_and(|tool| tool.deduplicates_dispatch())
    }

    /// Returns the transcript handling policy declared by `name` for `args`.
    pub fn transcript_policy(&self, name: &str, args: &Value) -> ToolTranscriptPolicy {
        self.get(name)
            .map_or(ToolTranscriptPolicy::None, |tool| tool.transcript_policy(args))
    }

    /// Formats a structured `(ok, log_text)` summary using `name`'s log policy hook.
    pub fn format_log(&self, name: &str, args: &Value, output: &Value) -> (bool, String) {
        if let Some(tool) = self.get(name) {
            tool.format_log(args, output)
        } else {
            default_format_tool_log(name, args, output, &[], None)
        }
    }

    pub fn active_specs(&self) -> Vec<ToolSpec> {
        let inner = self.inner.read().expect("tool registry lock poisoned");
        inner
            .order
            .iter()
            .filter_map(|name| inner.tools.get(name))
            .filter(|entry| inner.is_entry_active(entry))
            .map(|entry| entry.spec.clone())
            .collect()
    }

    pub fn summaries(&self) -> Vec<ToolSummary> {
        let inner = self.inner.read().expect("tool registry lock poisoned");
        inner
            .order
            .iter()
            .filter_map(|name| inner.tools.get(name))
            .map(|entry| ToolSummary {
                name: entry.spec.name.clone(),
                group: entry.spec.group.clone(),
                enabled: inner.is_entry_active(entry),
            })
            .collect()
    }

    /// Executes a tool by name and returns structured JSON always containing `"ok": true|false`.
    pub async fn execute(&self, name: &str, args: Value, ctx: ToolContext) -> Value {
        let tool = {
            let inner = self.inner.read().expect("tool registry lock poisoned");
            let Some(entry) = inner.tools.get(name) else {
                return json!({
                    "ok": false,
                    "code": "unknown_tool",
                    "tool": name,
                    "error": format!("unknown tool: {name}"),
                });
            };
            if !inner.is_entry_active(entry) {
                return json!({
                    "ok": false,
                    "code": "tool_disabled",
                    "tool": name,
                    "error": format!("tool is disabled: {name}"),
                });
            }
            entry.tool.clone()
        };

        match tool.execute(args, ctx).await {
            Ok(mut val) => {
                if let Some(obj) = val.as_object_mut() {
                    obj.entry("ok".to_string()).or_insert(Value::Bool(true));
                }
                val
            }
            Err(err) => json!({ "ok": false, "error": err }),
        }
    }

    fn bump_revision(&self) {
        self.revision_tx.send_modify(|rev| *rev += 1);
    }
}
