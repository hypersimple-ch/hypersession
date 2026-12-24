use std::path::Path;

use hypersession_core::DispatchMode;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum TransportError {
    #[error("kitty socket unavailable: {0}")]
    SocketUnavailable(String),
    #[error("kitty window {window_id} closed on socket {socket}")]
    WindowClosed { socket: String, window_id: u64 },
    #[error("omp IPC socket unavailable for pid {0}")]
    OmpIpcUnavailable(u32),
    #[error("terminal transport operation timed out")]
    Timeout,
    #[error("terminal transport error: {0}")]
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KittyForegroundProcess {
    pub pid: u32,
    #[serde(default)]
    pub cmdline: Vec<String>,
    #[serde(default)]
    pub cwd: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KittyWindowInfo {
    pub socket: String,
    pub os_window_id: u64,
    pub tab_id: u64,
    pub window_id: u64,
    pub pid: u32,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub cmdline: Vec<String>,
    #[serde(default)]
    pub foreground_processes: Vec<KittyForegroundProcess>,
    /// True ONLY when `os_window.is_focused && tab.is_focused && window.is_focused`.
    pub is_focused: bool,
    pub os_window_focused: bool,
    pub tab_focused: bool,
    pub window_focused: bool,
}

impl KittyWindowInfo {
    /// Returns true if the given PID matches the window shell PID or any foreground process PID.
    pub fn contains_pid(&self, pid: u32) -> bool {
        self.pid == pid || self.foreground_processes.iter().any(|p| p.pid == pid)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum OmpIpcRequest {
    Dispatch {
        text: String,
        #[serde(default)]
        mode: Option<DispatchMode>,
    },
    Cancel,
    SetModel {
        model: String,
    },
    SetEffort {
        effort: String,
    },
    Compact {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instructions: Option<String>,
    },
    ListModels,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OmpIpcResponse {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[async_trait::async_trait]
pub trait TerminalTransport: Send + Sync {
    async fn discover_sockets(&self) -> Result<Vec<String>, TransportError>;
    async fn list_windows(&self, socket: &str) -> Result<Vec<KittyWindowInfo>, TransportError>;
    async fn focus_window(&self, socket: &str, window_id: u64) -> Result<(), TransportError>;
    async fn close_window(&self, socket: &str, window_id: u64) -> Result<(), TransportError>;
    async fn get_text(
        &self,
        socket: &str,
        window_id: u64,
        lines: usize,
    ) -> Result<String, TransportError>;
    async fn send_text(
        &self,
        socket: &str,
        window_id: u64,
        text: &str,
        bracketed_paste: bool,
    ) -> Result<(), TransportError>;
    async fn send_key(
        &self,
        socket: &str,
        window_id: u64,
        keys: &[&str],
    ) -> Result<(), TransportError>;
    async fn launch_tab(
        &self,
        socket: &str,
        cwd: &Path,
        title: Option<&str>,
        cmd: &[String],
    ) -> Result<u64, TransportError>;
    async fn omp_ipc_request(
        &self,
        pid: u32,
        request: &OmpIpcRequest,
    ) -> Result<OmpIpcResponse, TransportError>;
}
