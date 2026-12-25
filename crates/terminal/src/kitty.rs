use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::Command;

use crate::transport::{
    KittyForegroundProcess, KittyWindowInfo, OmpIpcRequest, OmpIpcResponse, TerminalTransport,
    TransportError,
};

const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_IPC_TIMEOUT: Duration = Duration::from_secs(5);

pub struct KittyOmpTransport {
    kitty_bin: PathBuf,
    command_timeout: Duration,
    ipc_timeout: Duration,
    ipc_socket_dir: Option<PathBuf>,
    shell_override: Option<Option<String>>,
}

impl Default for KittyOmpTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl KittyOmpTransport {
    pub fn new() -> Self {
        Self {
            kitty_bin: PathBuf::from("kitty"),
            command_timeout: DEFAULT_COMMAND_TIMEOUT,
            ipc_timeout: DEFAULT_IPC_TIMEOUT,
            ipc_socket_dir: None,
            shell_override: None,
        }
    }

    pub fn with_timeouts(mut self, command_timeout: Duration, ipc_timeout: Duration) -> Self {
        self.command_timeout = command_timeout;
        self.ipc_timeout = ipc_timeout;
        self
    }

    pub fn with_kitty_bin(mut self, kitty_bin: PathBuf) -> Self {
        self.kitty_bin = kitty_bin;
        self
    }

    pub fn with_ipc_socket_dir(mut self, dir: PathBuf) -> Self {
        self.ipc_socket_dir = Some(dir);
        self
    }

    pub fn with_shell(mut self, shell: Option<String>) -> Self {
        self.shell_override = Some(shell);
        self
    }

    pub fn omp_socket_path(&self, pid: u32) -> PathBuf {
        if let Some(dir) = &self.ipc_socket_dir {
            return dir.join(format!("hypersession-omp-{pid}.sock"));
        }
        let base = std::env::var("XDG_RUNTIME_DIR")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/tmp".to_string());
        PathBuf::from(base).join(format!("hypersession-omp-{pid}.sock"))
    }

    async fn run_kitty(
        &self,
        socket: &str,
        args: &[String],
        stdin_bytes: Option<&[u8]>,
        window_id_hint: Option<u64>,
    ) -> Result<String, TransportError> {
        let mut cmd = Command::new(&self.kitty_bin);
        cmd.arg("@").arg("--to").arg(socket);
        cmd.args(args);
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        if stdin_bytes.is_some() {
            cmd.stdin(Stdio::piped());
        } else {
            cmd.stdin(Stdio::null());
        }

        let mut child = cmd
            .spawn()
            .map_err(|err| TransportError::Other(format!("failed to spawn kitty @: {err}")))?;

        if let Some(bytes) = stdin_bytes
            && let Some(mut stdin) = child.stdin.take()
        {
            stdin.write_all(bytes).await.map_err(|err| {
                TransportError::Other(format!("failed writing stdin to kitty @: {err}"))
            })?;
            stdin.flush().await.map_err(|err| {
                TransportError::Other(format!("failed flushing stdin to kitty @: {err}"))
            })?;
            drop(stdin);
        }

        let output = tokio::time::timeout(self.command_timeout, child.wait_with_output())
            .await
            .map_err(|_| TransportError::Timeout)?
            .map_err(|err| TransportError::Other(format!("kitty @ wait failed: {err}")))?;

        if output.status.success() {
            return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
        }

        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let lower = stderr.to_ascii_lowercase();
        if is_socket_unavailable_error(&lower) {
            return Err(TransportError::SocketUnavailable(format!(
                "{socket}: {stderr}"
            )));
        }
        if let Some(wid) = window_id_hint
            && is_window_closed_error(&lower)
        {
            return Err(TransportError::WindowClosed {
                socket: socket.to_string(),
                window_id: wid,
            });
        }
        Err(TransportError::Other(format!(
            "kitty @ {} failed: {stderr}",
            args.join(" ")
        )))
    }
}

fn is_socket_unavailable_error(lower_stderr: &str) -> bool {
    lower_stderr.contains("connection refused")
        || lower_stderr.contains("no such file or directory")
        || lower_stderr.contains("failed to connect")
        || lower_stderr.contains("socket")
}

fn is_window_closed_error(lower_stderr: &str) -> bool {
    lower_stderr.contains("no matching window")
        || lower_stderr.contains("window not found")
        || lower_stderr.contains("could not find window")
        || lower_stderr.contains("no window")
}

#[derive(Deserialize)]
struct RawOsWindow {
    id: u64,
    #[serde(default)]
    is_focused: bool,
    #[serde(default)]
    tabs: Vec<RawTab>,
}

#[derive(Deserialize)]
struct RawTab {
    id: u64,
    #[serde(default)]
    is_focused: bool,
    #[serde(default)]
    windows: Vec<RawWindow>,
}

#[derive(Deserialize)]
struct RawWindow {
    id: u64,
    #[serde(default)]
    pid: u32,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    cmdline: Vec<String>,
    #[serde(default)]
    foreground_processes: Vec<RawForegroundProcess>,
    #[serde(default)]
    is_focused: bool,
}

#[derive(Deserialize)]
struct RawForegroundProcess {
    pid: u32,
    #[serde(default)]
    cmdline: Vec<String>,
    #[serde(default)]
    cwd: Option<String>,
}

/// Parses `kitty @ ls` JSON enforcing Kitty's 3-flag focus invariant:
/// `os_window.is_focused && tab.is_focused && window.is_focused`.
pub fn parse_kitty_ls_json(socket: &str, json: &str) -> Result<Vec<KittyWindowInfo>, TransportError> {
    let os_windows: Vec<RawOsWindow> = serde_json::from_str(json)
        .map_err(|err| TransportError::Other(format!("invalid kitty @ ls JSON: {err}")))?;

    let mut out = Vec::new();
    for os_win in os_windows {
        for tab in os_win.tabs {
            for win in tab.windows {
                let is_focused = os_win.is_focused && tab.is_focused && win.is_focused;
                let foreground_processes = win
                    .foreground_processes
                    .into_iter()
                    .map(|p| KittyForegroundProcess {
                        pid: p.pid,
                        cmdline: p.cmdline,
                        cwd: p.cwd,
                    })
                    .collect();
                out.push(KittyWindowInfo {
                    socket: socket.to_string(),
                    os_window_id: os_win.id,
                    tab_id: tab.id,
                    window_id: win.id,
                    pid: win.pid,
                    cwd: win.cwd,
                    title: win.title,
                    cmdline: win.cmdline,
                    foreground_processes,
                    is_focused,
                    os_window_focused: os_win.is_focused,
                    tab_focused: tab.is_focused,
                    window_focused: win.is_focused,
                });
            }
        }
    }
    Ok(out)
}

/// Discovers candidate Kitty remote-control socket URIs (`$KITTY_LISTEN_ON` and `/tmp/kitty-*`).
pub fn discover_kitty_sockets_in(tmp_dir: &Path, env_socket: Option<&str>) -> Vec<String> {
    let mut sockets = Vec::new();
    if let Some(s) = env_socket.map(str::trim).filter(|s| !s.is_empty()) {
        sockets.push(s.to_string());
    }
    if let Ok(entries) = std::fs::read_dir(tmp_dir) {
        let mut discovered = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("kitty-") {
                let uri = format!("unix:{}", entry.path().display());
                if !sockets.contains(&uri) && !discovered.contains(&uri) {
                    discovered.push(uri);
                }
            }
        }
        discovered.sort();
        sockets.extend(discovered);
    }
    sockets
}

pub fn format_send_text_payload(text: &str, bracketed_paste: bool) -> Vec<u8> {
    if bracketed_paste {
        format!("\x1b[200~{text}\x1b[201~").into_bytes()
    } else {
        text.as_bytes().to_vec()
    }
}

/// Wraps `cmd` in an interactive shell invocation for supported shells (`zsh`, `bash`, `fish`)
/// so spawned agents inherit shell-initialized tools (`nvm`, `pnpm`, `deno`, `nix`, etc.)
/// and exported variables instead of Kitty's bare desktop-session environment.
pub fn wrap_command_in_interactive_shell(cmd: &[String], shell: Option<&str>) -> Vec<String> {
    if cmd.is_empty() {
        return Vec::new();
    }
    let Some(shell_path) = shell.map(str::trim).filter(|s| !s.is_empty()) else {
        return cmd.to_vec();
    };
    let shell_name = Path::new(shell_path).file_name().and_then(|n| n.to_str());
    match shell_name {
        Some("zsh") | Some("bash") => {
            let mut wrapped = Vec::with_capacity(cmd.len() + 4);
            wrapped.push(shell_path.to_string());
            wrapped.push("-ic".to_string());
            wrapped.push("exec -- \"$@\"".to_string());
            wrapped.push("_".to_string());
            wrapped.extend(cmd.iter().cloned());
            wrapped
        }
        Some("fish") => {
            let mut wrapped = Vec::with_capacity(cmd.len() + 4);
            wrapped.push(shell_path.to_string());
            wrapped.push("-ic".to_string());
            wrapped.push("exec $argv".to_string());
            wrapped.push("--".to_string());
            wrapped.extend(cmd.iter().cloned());
            wrapped
        }
        _ => cmd.to_vec(),
    }
}

#[async_trait::async_trait]
impl TerminalTransport for KittyOmpTransport {
    async fn discover_sockets(&self) -> Result<Vec<String>, TransportError> {
        let env_socket = std::env::var("KITTY_LISTEN_ON").ok();
        Ok(discover_kitty_sockets_in(
            Path::new("/tmp"),
            env_socket.as_deref(),
        ))
    }

    async fn list_windows(&self, socket: &str) -> Result<Vec<KittyWindowInfo>, TransportError> {
        let stdout = self
            .run_kitty(socket, &["ls".to_string()], None, None)
            .await?;
        parse_kitty_ls_json(socket, &stdout)
    }

    async fn focus_window(&self, socket: &str, window_id: u64) -> Result<(), TransportError> {
        let args = vec![
            "focus-window".to_string(),
            "--match".to_string(),
            format!("id:{window_id}"),
        ];
        self.run_kitty(socket, &args, None, Some(window_id)).await?;
        Ok(())
    }

    async fn close_window(&self, socket: &str, window_id: u64) -> Result<(), TransportError> {
        let args = vec![
            "close-window".to_string(),
            "--match".to_string(),
            format!("id:{window_id}"),
        ];
        self.run_kitty(socket, &args, None, Some(window_id)).await?;
        Ok(())
    }

    async fn get_text(
        &self,
        socket: &str,
        window_id: u64,
        lines: usize,
    ) -> Result<String, TransportError> {
        let args = vec![
            "get-text".to_string(),
            "--match".to_string(),
            format!("id:{window_id}"),
            "--extent".to_string(),
            "all".to_string(),
        ];
        let text = self.run_kitty(socket, &args, None, Some(window_id)).await?;
        if lines == 0 {
            return Ok(text);
        }
        let all_lines: Vec<&str> = text.lines().collect();
        let start = all_lines.len().saturating_sub(lines);
        Ok(all_lines[start..].join("\n"))
    }

    async fn send_text(
        &self,
        socket: &str,
        window_id: u64,
        text: &str,
        bracketed_paste: bool,
    ) -> Result<(), TransportError> {
        let args = vec![
            "send-text".to_string(),
            "--match".to_string(),
            format!("id:{window_id}"),
            "--stdin".to_string(),
        ];
        let payload = format_send_text_payload(text, bracketed_paste);
        self.run_kitty(socket, &args, Some(&payload), Some(window_id))
            .await?;
        Ok(())
    }

    async fn send_key(
        &self,
        socket: &str,
        window_id: u64,
        keys: &[&str],
    ) -> Result<(), TransportError> {
        let mut args = vec![
            "send-key".to_string(),
            "--match".to_string(),
            format!("id:{window_id}"),
        ];
        for key in keys {
            args.push((*key).to_string());
        }
        self.run_kitty(socket, &args, None, Some(window_id)).await?;
        Ok(())
    }

    async fn launch_tab(
        &self,
        socket: &str,
        cwd: &Path,
        title: Option<&str>,
        cmd: &[String],
    ) -> Result<u64, TransportError> {
        let mut args = vec![
            "launch".to_string(),
            "--type=tab".to_string(),
            "--cwd".to_string(),
            cwd.to_string_lossy().into_owned(),
        ];
        if let Some(t) = title {
            args.push("--tab-title".to_string());
            args.push(t.to_string());
        }
        let shell = match &self.shell_override {
            Some(override_shell) => override_shell.clone(),
            None => std::env::var("SHELL").ok(),
        };
        let effective_cmd = wrap_command_in_interactive_shell(cmd, shell.as_deref());
        if effective_cmd == cmd
            && let Ok(path) = std::env::var("PATH")
            && !path.is_empty()
        {
            args.push("--env".to_string());
            args.push(format!("PATH={path}"));
        }
        if !effective_cmd.is_empty() {
            args.push("--".to_string());
            args.extend(effective_cmd);
        }
        let stdout = self.run_kitty(socket, &args, None, None).await?;
        let trimmed = stdout.trim();
        trimmed.parse::<u64>().map_err(|err| {
            TransportError::Other(format!("unexpected kitty @ launch window id '{trimmed}': {err}"))
        })
    }

    async fn omp_ipc_request(
        &self,
        pid: u32,
        request: &OmpIpcRequest,
    ) -> Result<OmpIpcResponse, TransportError> {
        let socket_path = self.omp_socket_path(pid);
        let fut = async {
            let stream = UnixStream::connect(&socket_path)
                .await
                .map_err(|_| TransportError::OmpIpcUnavailable(pid))?;
            let (reader, mut writer) = stream.into_split();
            let mut line = serde_json::to_string(request)
                .map_err(|err| TransportError::Other(format!("omp IPC encode error: {err}")))?;
            line.push('\n');
            writer
                .write_all(line.as_bytes())
                .await
                .map_err(|err| TransportError::Other(format!("omp IPC write error: {err}")))?;
            writer
                .flush()
                .await
                .map_err(|err| TransportError::Other(format!("omp IPC flush error: {err}")))?;

            let mut resp_line = String::new();
            let n = BufReader::new(reader)
                .read_line(&mut resp_line)
                .await
                .map_err(|err| TransportError::Other(format!("omp IPC read error: {err}")))?;
            if n == 0 {
                return Err(TransportError::Other(format!(
                    "omp IPC closed before response for pid {pid}"
                )));
            }
            serde_json::from_str::<OmpIpcResponse>(resp_line.trim())
                .map_err(|err| TransportError::Other(format!("omp IPC decode error: {err}")))
        };

        tokio::time::timeout(self.ipc_timeout, fut)
            .await
            .map_err(|_| TransportError::Timeout)?
    }
}
