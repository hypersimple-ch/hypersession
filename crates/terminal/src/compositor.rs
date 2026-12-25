use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::process::Command;

pub const DEFAULT_HYPRCTL_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum CompositorError {
    #[error("compositor command failed: {0}")]
    CommandFailed(String),
    #[error("compositor window not found: {0}")]
    WindowNotFound(String),
    #[error("compositor command timed out")]
    Timeout,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveWindow {
    pub address: String,
    pub pid: u32,
    #[serde(default)]
    pub class: String,
    #[serde(default)]
    pub workspace_id: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveWorkspace {
    pub id: i64,
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompositorClient {
    pub address: String,
    pub pid: u32,
    #[serde(default)]
    pub class: String,
    #[serde(default)]
    pub workspace_name: String,
    #[serde(default)]
    pub workspace_id: Option<i64>,
}

#[async_trait::async_trait]
pub trait CompositorControl: Send + Sync {
    /// Returns true if the compositor session is currently active.
    fn is_active(&self) -> bool;

    /// Returns the currently focused OS window, or `Ok(None)` on an empty workspace.
    async fn active_window(&self) -> Result<Option<ActiveWindow>, CompositorError>;

    /// Returns the currently active workspace, if any.
    async fn active_workspace(&self) -> Result<Option<ActiveWorkspace>, CompositorError>;

    /// Focuses an OS window by process ID.
    async fn focus_window_by_pid(&self, pid: u32) -> Result<(), CompositorError>;

    /// Focuses an OS window by compositor address (e.g. `0x55a1b2c3d4e0`).
    async fn focus_window_by_address(&self, address: &str) -> Result<(), CompositorError>;

    /// Switches to the given workspace ID.
    async fn switch_workspace(&self, workspace_id: i64) -> Result<(), CompositorError>;

    /// Returns true if the named special workspace is currently visible on the active monitor.
    async fn is_special_workspace_visible(&self, name: &str) -> Result<bool, CompositorError>;

    /// Shows the named special workspace idempotently. Returns `Ok(true)` if toggled visible,
    /// `Ok(false)` if it was already visible.
    async fn show_special_workspace(&self, name: &str) -> Result<bool, CompositorError>;

    /// Hides the named special workspace idempotently. Returns `Ok(true)` if toggled hidden,
    /// `Ok(false)` if it was already hidden.
    async fn hide_special_workspace(&self, name: &str) -> Result<bool, CompositorError>;

    /// Lists all client windows known to the compositor.
    async fn list_clients(&self) -> Result<Vec<CompositorClient>, CompositorError>;

    /// Executes a shell command placed into the given workspace.
    async fn exec_in_workspace(&self, workspace: &str, command: &str) -> Result<(), CompositorError>;
}

#[derive(Debug, Deserialize)]
struct HyprWorkspaceRef {
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    name: String,
}

#[derive(Debug, Deserialize)]
struct HyprSpecialWorkspaceJson {
    #[serde(default)]
    #[allow(dead_code)]
    id: Option<i64>,
    #[serde(default)]
    name: String,
}

#[derive(Debug, Deserialize)]
struct HyprMonitorJson {
    #[serde(default)]
    focused: bool,
    #[serde(default, rename = "specialWorkspace")]
    special_workspace: Option<HyprSpecialWorkspaceJson>,
}

#[derive(Debug, Deserialize)]
struct HyprClientJson {
    #[serde(default)]
    address: Option<String>,
    #[serde(default)]
    pid: Option<u32>,
    #[serde(default)]
    class: String,
    #[serde(default)]
    workspace: Option<HyprWorkspaceRef>,
}

#[derive(Debug, Deserialize)]
struct HyprActiveWindowJson {
    #[serde(default)]
    address: Option<String>,
    #[serde(default)]
    pid: Option<u32>,
    #[serde(default)]
    class: String,
    #[serde(default)]
    workspace: Option<HyprWorkspaceRef>,
}

#[derive(Debug, Deserialize)]
struct HyprActiveWorkspaceJson {
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    name: String,
}

/// Normalizes a special workspace name into `(full_name, toggle_arg)`.
/// For example `"special:special"` or `"special"` both yield `("special:special", "special")`,
/// and `"special:browser"` or `"browser"` both yield `("special:browser", "browser")`.
pub fn normalize_special_workspace(name: &str) -> (String, String) {
    let trimmed = name.trim();
    let short = trimmed
        .strip_prefix("special:")
        .unwrap_or(trimmed)
        .trim();
    let short = if short.is_empty() { "special" } else { short };
    (format!("special:{short}"), short.to_string())
}

/// Parses `hyprctl -j monitors` output and returns whether `workspace_name` is visible
/// on the focused monitor (falling back to the first monitor when none is marked focused).
pub fn parse_monitors_special_workspace_visible(
    raw: &str,
    workspace_name: &str,
) -> Result<bool, CompositorError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(false);
    }
    let monitors: Vec<HyprMonitorJson> = serde_json::from_str(trimmed)
        .map_err(|e| CompositorError::CommandFailed(format!("invalid monitors json: {e}")))?;
    let Some(monitor) = monitors.iter().find(|m| m.focused).or_else(|| monitors.first()) else {
        return Ok(false);
    };
    let (target_full, _) = normalize_special_workspace(workspace_name);
    let current = monitor
        .special_workspace
        .as_ref()
        .map(|ws| ws.name.trim())
        .unwrap_or("");
    Ok(!current.is_empty() && current == target_full)
}

/// Parses `hyprctl -j clients` output into normalized `CompositorClient` records.
pub fn parse_clients_json(raw: &str) -> Result<Vec<CompositorClient>, CompositorError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let clients: Vec<HyprClientJson> = serde_json::from_str(trimmed)
        .map_err(|e| CompositorError::CommandFailed(format!("invalid clients json: {e}")))?;
    Ok(clients
        .into_iter()
        .filter_map(|c| {
            let address = c.address.filter(|a| !a.is_empty())?;
            let pid = c.pid?;
            let (workspace_name, workspace_id) = match c.workspace {
                Some(ws) => (ws.name, ws.id),
                None => (String::new(), None),
            };
            Some(CompositorClient {
                address,
                pid,
                class: c.class,
                workspace_name,
                workspace_id,
            })
        })
        .collect())
}

pub fn parse_active_window_json(raw: &str) -> Result<Option<ActiveWindow>, CompositorError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "{}" {
        return Ok(None);
    }
    let parsed: HyprActiveWindowJson = serde_json::from_str(trimmed)
        .map_err(|e| CompositorError::CommandFailed(format!("invalid activewindow json: {e}")))?;
    let Some(address) = parsed.address.filter(|a| !a.is_empty()) else {
        return Ok(None);
    };
    let Some(pid) = parsed.pid else {
        return Ok(None);
    };
    Ok(Some(ActiveWindow {
        address,
        pid,
        class: parsed.class,
        workspace_id: parsed.workspace.and_then(|w| w.id),
    }))
}

pub fn parse_active_workspace_json(raw: &str) -> Result<Option<ActiveWorkspace>, CompositorError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "{}" {
        return Ok(None);
    }
    let parsed: HyprActiveWorkspaceJson = serde_json::from_str(trimmed).map_err(|e| {
        CompositorError::CommandFailed(format!("invalid activeworkspace json: {e}"))
    })?;
    let Some(id) = parsed.id else {
        return Ok(None);
    };
    Ok(Some(ActiveWorkspace {
        id,
        name: parsed.name,
    }))
}

fn is_window_not_found_output(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    lower.contains("window not found") || lower.contains("no such window")
}

pub fn check_dispatch_response(stdout: &str) -> Result<(), CompositorError> {
    let trimmed = stdout.trim();
    if trimmed.eq_ignore_ascii_case("ok") {
        return Ok(());
    }
    if trimmed.is_empty() {
        return Err(CompositorError::CommandFailed(
            "empty dispatch response".to_string(),
        ));
    }
    if is_window_not_found_output(trimmed) {
        return Err(CompositorError::WindowNotFound(trimmed.to_string()));
    }
    Err(CompositorError::CommandFailed(trimmed.to_string()))
}

/// Real `CompositorControl` implementation backed by `hyprctl` with timeouts.
#[derive(Debug, Clone)]
pub struct HyprlandCompositor {
    timeout: Duration,
}

impl Default for HyprlandCompositor {
    fn default() -> Self {
        Self::new()
    }
}

impl HyprlandCompositor {
    pub fn new() -> Self {
        Self {
            timeout: DEFAULT_HYPRCTL_TIMEOUT,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    async fn run_hyprctl(&self, args: &[&str]) -> Result<String, CompositorError> {
        let mut cmd = Command::new("hyprctl");
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let child = cmd
            .spawn()
            .map_err(|e| CompositorError::CommandFailed(format!("spawn hyprctl failed: {e}")))?;
        let output = tokio::time::timeout(self.timeout, child.wait_with_output())
            .await
            .map_err(|_| CompositorError::Timeout)?
            .map_err(|e| CompositorError::CommandFailed(format!("wait hyprctl failed: {e}")))?;
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let combined = if stderr.is_empty() {
            stdout.clone()
        } else if stdout.is_empty() {
            stderr
        } else {
            format!("{stdout} ({stderr})")
        };
        if !output.status.success() {
            if is_window_not_found_output(&combined) {
                return Err(CompositorError::WindowNotFound(combined));
            }
            return Err(CompositorError::CommandFailed(combined));
        }
        Ok(stdout)
    }

    async fn dispatch_focus(&self, target: &str) -> Result<(), CompositorError> {
        let stdout = self.run_hyprctl(&["dispatch", "focuswindow", target]).await?;
        check_dispatch_response(&stdout)
    }
}

#[async_trait::async_trait]
impl CompositorControl for HyprlandCompositor {
    fn is_active(&self) -> bool {
        std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some_and(|v| !v.is_empty())
    }

    async fn active_window(&self) -> Result<Option<ActiveWindow>, CompositorError> {
        let stdout = self.run_hyprctl(&["-j", "activewindow"]).await?;
        parse_active_window_json(&stdout)
    }

    async fn active_workspace(&self) -> Result<Option<ActiveWorkspace>, CompositorError> {
        let stdout = self.run_hyprctl(&["-j", "activeworkspace"]).await?;
        parse_active_workspace_json(&stdout)
    }

    async fn focus_window_by_pid(&self, pid: u32) -> Result<(), CompositorError> {
        self.dispatch_focus(&format!("pid:{pid}")).await
    }

    async fn focus_window_by_address(&self, address: &str) -> Result<(), CompositorError> {
        self.dispatch_focus(&format!("address:{address}")).await
    }

    async fn switch_workspace(&self, workspace_id: i64) -> Result<(), CompositorError> {
        let id = workspace_id.to_string();
        let stdout = self.run_hyprctl(&["dispatch", "workspace", &id]).await?;
        check_dispatch_response(&stdout)
    }

    async fn is_special_workspace_visible(&self, name: &str) -> Result<bool, CompositorError> {
        let stdout = self.run_hyprctl(&["-j", "monitors"]).await?;
        parse_monitors_special_workspace_visible(&stdout, name)
    }

    async fn show_special_workspace(&self, name: &str) -> Result<bool, CompositorError> {
        if self.is_special_workspace_visible(name).await? {
            return Ok(false);
        }
        let (_, toggle_arg) = normalize_special_workspace(name);
        let stdout = self
            .run_hyprctl(&["dispatch", "togglespecialworkspace", &toggle_arg])
            .await?;
        check_dispatch_response(&stdout)?;
        Ok(true)
    }

    async fn hide_special_workspace(&self, name: &str) -> Result<bool, CompositorError> {
        if !self.is_special_workspace_visible(name).await? {
            return Ok(false);
        }
        let (_, toggle_arg) = normalize_special_workspace(name);
        let stdout = self
            .run_hyprctl(&["dispatch", "togglespecialworkspace", &toggle_arg])
            .await?;
        check_dispatch_response(&stdout)?;
        Ok(true)
    }

    async fn list_clients(&self) -> Result<Vec<CompositorClient>, CompositorError> {
        let stdout = self.run_hyprctl(&["-j", "clients"]).await?;
        parse_clients_json(&stdout)
    }

    async fn exec_in_workspace(
        &self,
        workspace: &str,
        command: &str,
    ) -> Result<(), CompositorError> {
        let arg = format!("[workspace {workspace}] {command}");
        let stdout = self.run_hyprctl(&["dispatch", "exec", &arg]).await?;
        check_dispatch_response(&stdout)
    }
}
