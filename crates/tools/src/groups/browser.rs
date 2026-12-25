use std::sync::Arc;

use async_trait::async_trait;
use hypersession_core::{BrowserOpenRequest, ToolSpec, validate_web_url};
use hypersession_daemon::DaemonRuntime;
use serde_json::{Value, json};

use crate::{Tool, ToolContext, ToolTranscriptPolicy, default_format_tool_log};

pub const GROUP_BROWSER: &str = "browser";

pub fn tools(runtime: Arc<DaemonRuntime>) -> Vec<Arc<dyn Tool>> {
    vec![Arc::new(BrowserTool { runtime })]
}

struct BrowserTool {
    runtime: Arc<DaemonRuntime>,
}

fn require_tab_id(args: &Value) -> Result<i64, String> {
    let tab_id = args
        .get("tabId")
        .and_then(Value::as_i64)
        .ok_or_else(|| "missing or invalid integer parameter 'tabId'".to_string())?;
    if tab_id <= 0 {
        return Err("parameter 'tabId' must be a positive integer".to_string());
    }
    Ok(tab_id)
}

#[async_trait]
impl Tool for BrowserTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser".to_string(),
            group: GROUP_BROWSER.to_string(),
            description: "Control the live Chrome browser on the user's desktop. Supports opening http/https URLs (reusing an existing matching tab by default), listing open web tabs across windows (active tab first, capped at 25), focusing a tab by tabId, closing a tab by tabId (ONLY on explicit user instruction), and hiding the browser overlay without changing logical Focus.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["open", "list", "focus", "close", "hide"],
                        "description": "Browser operation to perform."
                    },
                    "url": {
                        "type": "string",
                        "description": "Target http:// or https:// URL (required for action \"open\")."
                    },
                    "newTab": {
                        "type": "boolean",
                        "description": "When true with action \"open\", always open a new tab instead of reusing a matching tab."
                    },
                    "reload": {
                        "type": "boolean",
                        "description": "When true with action \"open\", reload the tab if an existing matching tab is reused."
                    },
                    "tabId": {
                        "type": "integer",
                        "description": "Chrome tab ID (required for actions \"focus\" and \"close\")."
                    }
                },
                "required": ["action"]
            }),
        }
    }

    fn changes_focus(&self, _args: &Value) -> bool {
        false
    }

    fn waits_for_focus_changes(&self) -> bool {
        false
    }

    fn deduplicates_dispatch(&self) -> bool {
        false
    }

    fn transcript_policy(&self, _args: &Value) -> ToolTranscriptPolicy {
        ToolTranscriptPolicy::None
    }

    fn format_log(&self, args: &Value, output: &Value) -> (bool, String) {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let tab_ctx = args
            .get("tabId")
            .and_then(Value::as_i64)
            .map(|id| format!("tab={id}"));
        let mut extra: Vec<&str> = Vec::new();
        if !action.is_empty() {
            extra.push(action);
        }
        if let Some(ref tc) = tab_ctx {
            extra.push(tc.as_str());
        }
        default_format_tool_log("browser", args, output, &extra, None)
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> Result<Value, String> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "missing or invalid string parameter 'action'".to_string())?;

        match action {
            "open" => {
                let raw_url = args
                    .get("url")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing string parameter 'url' for action 'open'".to_string())?;
                let url = validate_web_url(raw_url).map_err(|e| e.to_string())?;
                let new_tab = args
                    .get("newTab")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let reload = args
                    .get("reload")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let result = self
                    .runtime
                    .browser_open_url(&BrowserOpenRequest {
                        url,
                        new_tab,
                        reload,
                    })
                    .await
                    .map_err(|e| e.to_string())?;
                serde_json::to_value(result).map_err(|e| e.to_string())
            }
            "list" => {
                let result = self
                    .runtime
                    .browser_list_tabs()
                    .await
                    .map_err(|e| e.to_string())?;
                serde_json::to_value(result).map_err(|e| e.to_string())
            }
            "focus" => {
                let tab_id = require_tab_id(&args)?;
                let result = self
                    .runtime
                    .browser_focus_tab(tab_id)
                    .await
                    .map_err(|e| e.to_string())?;
                serde_json::to_value(result).map_err(|e| e.to_string())
            }
            "close" => {
                let tab_id = require_tab_id(&args)?;
                let result = self
                    .runtime
                    .browser_close_tab(tab_id)
                    .await
                    .map_err(|e| e.to_string())?;
                serde_json::to_value(result).map_err(|e| e.to_string())
            }
            "hide" => {
                let result = self
                    .runtime
                    .browser_hide()
                    .await
                    .map_err(|e| e.to_string())?;
                serde_json::to_value(result).map_err(|e| e.to_string())
            }
            other => Err(format!(
                "invalid browser action '{other}': expected one of open, list, focus, close, hide"
            )),
        }
    }
}
