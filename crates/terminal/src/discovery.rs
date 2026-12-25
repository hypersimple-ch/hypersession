use std::path::{Path, PathBuf};

use hypersession_core::{AgentCli, AgentStatus};
use serde::Deserialize;

use crate::proc::{is_pid_alive_with_start_time, read_proc_stat_from};
use crate::transport::KittyWindowInfo;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DescriptorSource {
    Hypersession,
    SessionBridge,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredAgent {
    pub source: DescriptorSource,
    pub cli: AgentCli,
    pub pid: u32,
    pub proc_start_time: Option<u64>,
    pub name: String,
    pub cwd: PathBuf,
    pub kitty_socket: Option<String>,
    pub kitty_window_id: Option<u64>,
    pub kitty_focused: Option<bool>,
    pub session_id: Option<String>,
    pub session_name: Option<String>,
    pub status: AgentStatus,
    pub ipc_socket: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct DiscoveryPaths {
    pub hypersession_agents_dir: PathBuf,
    pub session_bridge_dir: PathBuf,
    pub proc_root: PathBuf,
    pub agy_summaries_db_path: Option<PathBuf>,
}

impl DiscoveryPaths {
    pub fn default_paths() -> Self {
        let state_base = std::env::var("XDG_STATE_HOME")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| dirs::home_dir().map(|h| h.join(".local").join("state")))
            .unwrap_or_else(|| PathBuf::from("/tmp"));

        let session_bridge_dir = dirs::home_dir()
            .map(|h| h.join(".omp").join("agent").join("session-bridge"))
            .unwrap_or_else(|| PathBuf::from("/tmp/session-bridge"));

        Self {
            hypersession_agents_dir: state_base.join("hypersession").join("agents"),
            session_bridge_dir,
            proc_root: PathBuf::from("/proc"),
            agy_summaries_db_path: crate::transcripts::default_agy_summaries_db_path(),
        }
    }

    /// Returns the clean exit markers directory alongside `hypersession_agents_dir`.
    pub fn clean_exits_dir(&self) -> PathBuf {
        self.hypersession_agents_dir
            .parent()
            .map(|p| p.join("clean-exits"))
            .unwrap_or_else(|| self.hypersession_agents_dir.join("clean-exits"))
    }
}

#[derive(Debug, Deserialize)]
struct RawHypersessionDescriptor {
    cli: AgentCli,
    pid: u32,
    #[serde(default)]
    proc_start_time: Option<u64>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    cwd: PathBuf,
    #[serde(default)]
    kitty_socket: Option<String>,
    #[serde(default)]
    kitty_window_id: Option<u64>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    ipc_socket: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
struct RawSessionBridgeDescriptor {
    pid: u32,
    #[serde(default, rename = "sessionName")]
    session_name: Option<String>,
    #[serde(default, rename = "kittyWindowId")]
    kitty_window_id: Option<u64>,
    #[serde(default, rename = "kittySocketPath")]
    kitty_socket_path: Option<String>,
    #[serde(default)]
    state: Option<String>,
    cwd: PathBuf,
    #[serde(default, rename = "sessionId")]
    session_id: Option<String>,
    #[serde(default, rename = "startTime")]
    start_time: Option<u64>,
    #[serde(default, rename = "agyConversationId")]
    agy_conversation_id: Option<String>,
    #[serde(default, rename = "conversationTitle")]
    conversation_title: Option<String>,
}

fn map_descriptor_state(raw: Option<&str>) -> AgentStatus {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("working") | Some("running") => AgentStatus::Running,
        Some("waiting") | Some("needs_input") => AgentStatus::NeedsInput,
        _ => AgentStatus::Idle,
    }
}

fn clean_session_name(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .map(|s| s.trim_start_matches("✦ ").trim())
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn default_agent_name(title: Option<&str>, cwd: &Path, cli: AgentCli, pid: u32) -> String {
    if let Some(t) = clean_session_name(title) {
        return t;
    }
    if let Some(base) = cwd.file_name().and_then(|n| n.to_str()).filter(|s| !s.is_empty()) {
        return base.to_string();
    }
    format!("{}-{pid}", cli.as_str())
}

fn infer_session_bridge_cli(
    raw: &RawSessionBridgeDescriptor,
    proc_root: &Path,
) -> AgentCli {
    if raw.agy_conversation_id.as_deref().is_some_and(|s| !s.is_empty()) {
        return AgentCli::Agy;
    }
    if raw.session_name.as_deref().is_some_and(|s| s.starts_with("✦ ")) {
        return AgentCli::Agy;
    }
    if let Some(stat) = read_proc_stat_from(proc_root, raw.pid)
        && stat.comm == "agy"
    {
        return AgentCli::Agy;
    }
    AgentCli::Omp
}

fn correlate_kitty_window<'a>(
    windows: &'a [KittyWindowInfo],
    pid: u32,
    kitty_socket: Option<&str>,
    kitty_window_id: Option<u64>,
) -> Option<&'a KittyWindowInfo> {
    if let Some(wid) = kitty_window_id {
        if let Some(sock) = kitty_socket
            && let Some(win) = windows
                .iter()
                .find(|w| w.socket == sock && w.window_id == wid)
        {
            return Some(win);
        }
        if let Some(win) = windows.iter().find(|w| w.window_id == wid) {
            return Some(win);
        }
    }
    windows.iter().find(|w| w.contains_pid(pid))
}

fn is_json_descriptor_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if name.starts_with('.') || name.ends_with(".tmp") || name.ends_with(".lock") {
        return false;
    }
    name.ends_with(".json")
}

/// Scans Hypersession's own per-PID agent descriptors and (strictly read-only)
/// `session-bridge` descriptors, guards against PID reuse via `/proc/<pid>/stat`
/// start times, and correlates entries with live Kitty windows.
///
/// Hypersession descriptors take precedence over `session-bridge` entries for the same PID.
/// This function NEVER creates, modifies, or deletes files in `session_bridge_dir`.
pub fn discover_agents(
    paths: &DiscoveryPaths,
    kitty_windows: &[KittyWindowInfo],
) -> Vec<DiscoveredAgent> {
    let mut results: Vec<DiscoveredAgent> = Vec::new();
    let mut seen_pids = std::collections::HashSet::new();

    // 1. Hypersession's own descriptors (preferred source).
    if let Ok(entries) = std::fs::read_dir(&paths.hypersession_agents_dir) {
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| is_json_descriptor_file(p))
            .collect();
        files.sort();

        for path in files {
            let Ok(content) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(raw) = serde_json::from_str::<RawHypersessionDescriptor>(&content) else {
                continue;
            };
            if !is_pid_alive_with_start_time(&paths.proc_root, raw.pid, raw.proc_start_time) {
                continue;
            }
            let proc_start_time = raw
                .proc_start_time
                .or_else(|| read_proc_stat_from(&paths.proc_root, raw.pid).map(|s| s.start_time));
            let win = correlate_kitty_window(
                kitty_windows,
                raw.pid,
                raw.kitty_socket.as_deref(),
                raw.kitty_window_id,
            );
            let name = default_agent_name(raw.title.as_deref(), &raw.cwd, raw.cli, raw.pid);
            let session_name = if raw.cli == AgentCli::Agy {
                raw.session_id
                    .as_deref()
                    .and_then(|id| {
                        paths
                            .agy_summaries_db_path
                            .as_deref()
                            .and_then(|db| crate::transcripts::lookup_agy_conversation_title(db, id))
                    })
                    .or_else(|| clean_session_name(raw.title.as_deref()))
            } else {
                clean_session_name(raw.title.as_deref())
            };
            seen_pids.insert(raw.pid);
            results.push(DiscoveredAgent {
                source: DescriptorSource::Hypersession,
                cli: raw.cli,
                pid: raw.pid,
                proc_start_time,
                name,
                cwd: raw.cwd,
                kitty_socket: win.map(|w| w.socket.clone()).or(raw.kitty_socket),
                kitty_window_id: win.map(|w| w.window_id).or(raw.kitty_window_id),
                kitty_focused: win.map(|w| w.is_focused),
                session_id: raw.session_id,
                session_name,
                status: map_descriptor_state(raw.state.as_deref()),
                ipc_socket: raw.ipc_socket,
            });
        }
    }

    // 2. Read-only fallback scan of `session-bridge` descriptors.
    if let Ok(entries) = std::fs::read_dir(&paths.session_bridge_dir) {
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| is_json_descriptor_file(p))
            .collect();
        files.sort();

        for path in files {
            let Ok(content) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(raw) = serde_json::from_str::<RawSessionBridgeDescriptor>(&content) else {
                continue;
            };
            if seen_pids.contains(&raw.pid) {
                continue;
            }
            if !is_pid_alive_with_start_time(&paths.proc_root, raw.pid, raw.start_time) {
                continue;
            }
            let cli = infer_session_bridge_cli(&raw, &paths.proc_root);
            let proc_start_time = raw
                .start_time
                .or_else(|| read_proc_stat_from(&paths.proc_root, raw.pid).map(|s| s.start_time));
            let win = correlate_kitty_window(
                kitty_windows,
                raw.pid,
                raw.kitty_socket_path.as_deref(),
                raw.kitty_window_id,
            );
            let title = raw
                .conversation_title
                .as_deref()
                .or(raw.session_name.as_deref());
            let name = default_agent_name(title, &raw.cwd, cli, raw.pid);
            let session_id = raw.agy_conversation_id.or(raw.session_id);
            let session_name = clean_session_name(title).or_else(|| {
                if cli == AgentCli::Agy {
                    session_id.as_deref().and_then(|id| {
                        paths
                            .agy_summaries_db_path
                            .as_deref()
                            .and_then(|db| crate::transcripts::lookup_agy_conversation_title(db, id))
                    })
                } else {
                    None
                }
            });
            seen_pids.insert(raw.pid);
            results.push(DiscoveredAgent {
                source: DescriptorSource::SessionBridge,
                cli,
                pid: raw.pid,
                proc_start_time,
                name,
                cwd: raw.cwd,
                kitty_socket: win.map(|w| w.socket.clone()).or(raw.kitty_socket_path),
                kitty_window_id: win.map(|w| w.window_id).or(raw.kitty_window_id),
                kitty_focused: win.map(|w| w.is_focused),
                session_id,
                session_name,
                status: map_descriptor_state(raw.state.as_deref()),
                ipc_socket: None,
            });
        }
    }

    results
}
