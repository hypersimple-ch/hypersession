use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hypersession_core::{
    BrowserBackend, BrowserCloseResult, BrowserError, BrowserFocusResult, BrowserHideResult,
    BrowserListResult, BrowserOpenRequest, BrowserOpenResult, BrowserTab,
    DEFAULT_SPECIAL_WORKSPACE, normalize_web_tabs, validate_web_url,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::chrome_bridge::{
    BridgeAction, BridgeRequest, BridgeResponse, DEFAULT_BRIDGE_REQUEST_TIMEOUT,
};
use crate::compositor::{CompositorClient, CompositorControl};

const DISCONNECTED_EXTENSION_MSG: &str = "Chrome extension bridge is not connected. Run `hypersession install` and load the unpacked extension in `chrome://extensions`.";

/// POSIX single-quote escapes a string for safe inclusion in a shell command.
pub fn shell_single_quote(input: &str) -> String {
    format!("'{}'", input.replace('\'', "'\\''"))
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    meta.is_file() && (meta.permissions().mode() & 0o111 != 0)
}

fn find_in_path(name: &str, path_env: Option<&OsStr>) -> Option<PathBuf> {
    let path_env = path_env?;
    for dir in std::env::split_paths(path_env) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Resolves the Chrome launcher binary in strict priority order:
/// 1. Explicit `override_bin` (`CHROME_BIN`)
/// 2. `$HOME/.local/bin/google-chrome` (if it exists and is executable)
/// 3. `google-chrome` in `PATH`
/// 4. `google-chrome-stable` in `PATH`
/// 5. `xdg-open` in `PATH`
pub fn resolve_chrome_binary(
    override_bin: Option<&Path>,
    home: Option<&Path>,
    path_env: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(bin) = override_bin.filter(|p| !p.as_os_str().is_empty()) {
        return Some(bin.to_path_buf());
    }
    if let Some(home_dir) = home.filter(|p| !p.as_os_str().is_empty()) {
        let local_wrapper = home_dir.join(".local").join("bin").join("google-chrome");
        if is_executable_file(&local_wrapper) {
            return Some(local_wrapper);
        }
    }
    for name in ["google-chrome", "google-chrome-stable", "xdg-open"] {
        if let Some(found) = find_in_path(name, path_env) {
            return Some(found);
        }
    }
    None
}

fn is_chrome_client(client: &CompositorClient) -> bool {
    let class = client.class.to_ascii_lowercase();
    class.contains("google-chrome") || class.contains("chromium")
}

fn spawn_detached(bin: &Path, url: &str) -> Result<(), BrowserError> {
    Command::new(bin)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| BrowserError::LaunchFailed(format!("failed to spawn {}: {e}", bin.display())))
}

enum BridgeCallError {
    Disconnected,
    Timeout,
}

struct ActiveBridgeConn {
    conn_id: u64,
    tx: mpsc::Sender<String>,
    reader_task: JoinHandle<()>,
    writer_task: JoinHandle<()>,
}

struct ChromeBridgeState {
    active: Mutex<Option<ActiveBridgeConn>>,
    pending: Mutex<HashMap<String, oneshot::Sender<BridgeResponse>>>,
    next_conn_id: AtomicU64,
}

impl ChromeBridgeState {
    fn new() -> Self {
        Self {
            active: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            next_conn_id: AtomicU64::new(1),
        }
    }

    fn is_connected(&self) -> bool {
        self.active
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|conn| !conn.tx.is_closed())
    }

    fn fail_all_pending(&self) {
        let mut pending = self.pending.lock().unwrap();
        pending.clear();
    }

    fn clear_active_if_matches(&self, conn_id: u64) {
        let mut active = self.active.lock().unwrap();
        if active.as_ref().is_some_and(|c| c.conn_id == conn_id) {
            active.take();
            drop(active);
            self.fail_all_pending();
        }
    }

    fn clear_active(&self) {
        let prev = self.active.lock().unwrap().take();
        if let Some(conn) = prev {
            conn.reader_task.abort();
            conn.writer_task.abort();
        }
        self.fail_all_pending();
    }

    fn attach_connection(self: &Arc<Self>, stream: UnixStream) {
        let conn_id = self.next_conn_id.fetch_add(1, Ordering::Relaxed);
        let (read_half, mut write_half) = stream.into_split();
        let (tx, mut rx) = mpsc::channel::<String>(64);

        let writer_state = self.clone();
        let writer_task = tokio::spawn(async move {
            while let Some(mut line) = rx.recv().await {
                line.push('\n');
                if write_half.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                if write_half.flush().await.is_err() {
                    break;
                }
            }
            writer_state.clear_active_if_matches(conn_id);
        });

        let reader_state = self.clone();
        let reader_task = tokio::spawn(async move {
            let mut lines = BufReader::new(read_half).lines();
            loop {
                match lines.next_line().await {
                    Ok(Some(line)) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        match serde_json::from_str::<BridgeResponse>(trimmed) {
                            Ok(resp) => {
                                let sender = reader_state.pending.lock().unwrap().remove(&resp.id);
                                if let Some(tx) = sender {
                                    let _ = tx.send(resp);
                                } else {
                                    debug!(id = %resp.id, "ignoring unsolicited or late chrome bridge response");
                                }
                            }
                            Err(err) => {
                                warn!(%err, "failed to parse chrome bridge response line");
                            }
                        }
                    }
                    Ok(None) | Err(_) => break,
                }
            }
            reader_state.clear_active_if_matches(conn_id);
        });

        let prev = self.active.lock().unwrap().replace(ActiveBridgeConn {
            conn_id,
            tx,
            reader_task,
            writer_task,
        });
        if let Some(old) = prev {
            old.reader_task.abort();
            old.writer_task.abort();
            self.fail_all_pending();
        }
    }

    async fn send_request(
        &self,
        mut request: BridgeRequest,
        timeout: Duration,
    ) -> Result<BridgeResponse, BridgeCallError> {
        let tx = {
            let active = self.active.lock().unwrap();
            match active.as_ref() {
                Some(conn) if !conn.tx.is_closed() => conn.tx.clone(),
                _ => return Err(BridgeCallError::Disconnected),
            }
        };

        if request.id.is_empty() {
            request.id = Uuid::new_v4().to_string();
        }
        let req_id = request.id.clone();
        let payload = serde_json::to_string(&request).expect("BridgeRequest serializes cleanly");

        let (resp_tx, resp_rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(req_id.clone(), resp_tx);

        if tx.send(payload).await.is_err() {
            self.pending.lock().unwrap().remove(&req_id);
            return Err(BridgeCallError::Disconnected);
        }

        match tokio::time::timeout(timeout, resp_rx).await {
            Ok(Ok(resp)) => Ok(resp),
            Ok(Err(_)) => Err(BridgeCallError::Disconnected),
            Err(_) => {
                self.pending.lock().unwrap().remove(&req_id);
                Err(BridgeCallError::Timeout)
            }
        }
    }
}

/// Guard for the active daemon Unix socket listener backing `ChromeBrowserBackend`.
pub struct ChromeBridgeHandle {
    socket_path: PathBuf,
    accept_task: Option<JoinHandle<()>>,
    state: Arc<ChromeBridgeState>,
}

impl ChromeBridgeHandle {
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub async fn shutdown(mut self) {
        if let Some(task) = self.accept_task.take() {
            task.abort();
            let _ = task.await;
        }
        self.state.clear_active();
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

impl Drop for ChromeBridgeHandle {
    fn drop(&mut self) {
        if let Some(task) = self.accept_task.take() {
            task.abort();
        }
        self.state.clear_active();
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

fn prepare_unix_listener(socket_path: &Path) -> io::Result<UnixListener> {
    if let Some(parent) = socket_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    if socket_path.exists() {
        match std::fs::remove_file(socket_path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    let listener = UnixListener::bind(socket_path)?;
    if let Ok(meta) = std::fs::metadata(socket_path) {
        let mut perms = meta.permissions();
        perms.set_mode(0o600);
        let _ = std::fs::set_permissions(socket_path, perms);
    }
    Ok(listener)
}

/// `BrowserBackend` backed by the Chrome Native Messaging Unix socket bridge,
/// idempotent Hyprland `special:special` workspace control, and a Chrome CLI launcher fallback.
pub struct ChromeBrowserBackend {
    compositor: Arc<dyn CompositorControl>,
    chrome_bin: Option<PathBuf>,
    special_workspace: String,
    home_override: Option<PathBuf>,
    path_override: Option<OsString>,
    bridge_state: Arc<ChromeBridgeState>,
    bridge_timeout: Duration,
}

impl ChromeBrowserBackend {
    pub fn new(compositor: Arc<dyn CompositorControl>, chrome_bin: Option<PathBuf>) -> Self {
        Self {
            compositor,
            chrome_bin,
            special_workspace: DEFAULT_SPECIAL_WORKSPACE.to_string(),
            home_override: None,
            path_override: None,
            bridge_state: Arc::new(ChromeBridgeState::new()),
            bridge_timeout: DEFAULT_BRIDGE_REQUEST_TIMEOUT,
        }
    }

    pub fn with_special_workspace(mut self, workspace: impl Into<String>) -> Self {
        self.special_workspace = workspace.into();
        self
    }

    pub fn with_env(mut self, home: Option<PathBuf>, path: Option<OsString>) -> Self {
        self.home_override = home;
        self.path_override = path;
        self
    }

    pub fn with_bridge_timeout(mut self, timeout: Duration) -> Self {
        self.bridge_timeout = timeout;
        self
    }

    pub fn is_bridge_connected(&self) -> bool {
        self.bridge_state.is_connected()
    }

    /// Binds a Unix socket listener at `socket_path` that accepts `hypersession chrome-host`
    /// connections and routes browser RPC requests to the active Chrome extension.
    pub async fn start_bridge(&self, socket_path: PathBuf) -> io::Result<ChromeBridgeHandle> {
        let listener = prepare_unix_listener(&socket_path)?;
        let state = self.bridge_state.clone();
        let accept_state = state.clone();
        let accept_task = tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        accept_state.attach_connection(stream);
                    }
                    Err(err) => {
                        warn!(%err, "failed to accept chrome-host bridge connection");
                    }
                }
            }
        });
        Ok(ChromeBridgeHandle {
            socket_path,
            accept_task: Some(accept_task),
            state,
        })
    }

    fn resolve_binary(&self) -> Result<PathBuf, BrowserError> {
        let env_home = self
            .home_override
            .clone()
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from));
        let env_path = self
            .path_override
            .clone()
            .or_else(|| std::env::var_os("PATH"));
        resolve_chrome_binary(
            self.chrome_bin.as_deref(),
            env_home.as_deref(),
            env_path.as_deref(),
        )
        .ok_or_else(|| {
            BrowserError::LaunchFailed(
                "could not find Chrome binary (checked CHROME_BIN, ~/.local/bin/google-chrome, google-chrome, google-chrome-stable, xdg-open)".into(),
            )
        })
    }

    fn disconnected_error() -> BrowserError {
        BrowserError::NotConnected(DISCONNECTED_EXTENSION_MSG.to_string())
    }

    async fn show_workspace_if_active(&self) -> Result<bool, BrowserError> {
        if !self.compositor.is_active() {
            return Ok(false);
        }
        self.compositor
            .show_special_workspace(&self.special_workspace)
            .await
            .map_err(|e| BrowserError::Compositor(e.to_string()))?;
        Ok(true)
    }

    async fn open_url_fallback(&self, url: &str) -> Result<BrowserOpenResult, BrowserError> {
        let bin = self.resolve_binary()?;

        if !self.compositor.is_active() {
            spawn_detached(&bin, url)?;
            return Ok(BrowserOpenResult {
                url: url.to_string(),
                tab_id: None,
                window_id: None,
                reused: false,
                reloaded: false,
                via_fallback: true,
                workspace_shown: false,
            });
        }

        let clients = self
            .compositor
            .list_clients()
            .await
            .map_err(|e| BrowserError::Compositor(e.to_string()))?;
        let chrome_running = clients.iter().any(is_chrome_client);

        if chrome_running {
            spawn_detached(&bin, url)?;
        } else {
            let cmd = format!(
                "{} {}",
                shell_single_quote(&bin.to_string_lossy()),
                shell_single_quote(url)
            );
            self.compositor
                .exec_in_workspace(&self.special_workspace, &cmd)
                .await
                .map_err(|e| BrowserError::Compositor(e.to_string()))?;
        }

        let workspace_shown = self.show_workspace_if_active().await?;

        Ok(BrowserOpenResult {
            url: url.to_string(),
            tab_id: None,
            window_id: None,
            reused: false,
            reloaded: false,
            via_fallback: true,
            workspace_shown,
        })
    }
}

fn parse_tabs_from_result(result: Option<serde_json::Value>) -> Result<Vec<BrowserTab>, BrowserError> {
    let Some(val) = result else {
        return Ok(Vec::new());
    };
    if let Some(tabs_val) = val.get("tabs") {
        serde_json::from_value::<Vec<BrowserTab>>(tabs_val.clone())
            .map_err(|e| BrowserError::Bridge(format!("invalid tabs payload from bridge: {e}")))
    } else if val.is_array() {
        serde_json::from_value::<Vec<BrowserTab>>(val)
            .map_err(|e| BrowserError::Bridge(format!("invalid tabs payload from bridge: {e}")))
    } else {
        Err(BrowserError::Bridge(
            "missing tabs array in bridge list response".into(),
        ))
    }
}

#[async_trait]
impl BrowserBackend for ChromeBrowserBackend {
    async fn open_url(
        &self,
        request: &BrowserOpenRequest,
    ) -> Result<BrowserOpenResult, BrowserError> {
        let url = validate_web_url(&request.url)?;

        if self.bridge_state.is_connected() {
            let bridge_req = BridgeRequest {
                id: String::new(),
                action: BridgeAction::Open,
                url: Some(url.clone()),
                new_tab: Some(request.new_tab),
                reload: Some(request.reload),
                tab_id: None,
            };
            match self
                .bridge_state
                .send_request(bridge_req, self.bridge_timeout)
                .await
            {
                Ok(resp) => {
                    if !resp.ok {
                        return Err(BrowserError::Bridge(
                            resp.error
                                .unwrap_or_else(|| "Chrome extension open failed".into()),
                        ));
                    }
                    let result = resp.result.unwrap_or(serde_json::Value::Null);
                    let tab_id = result.get("tabId").and_then(|v| v.as_i64());
                    let window_id = result.get("windowId").and_then(|v| v.as_i64());
                    let reused = result
                        .get("reused")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let reloaded = result
                        .get("reloaded")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let workspace_shown = self.show_workspace_if_active().await?;
                    return Ok(BrowserOpenResult {
                        url,
                        tab_id,
                        window_id,
                        reused,
                        reloaded,
                        via_fallback: false,
                        workspace_shown,
                    });
                }
                Err(BridgeCallError::Disconnected) => {
                    warn!("chrome bridge disconnected during open; falling back to CLI launcher");
                }
                Err(BridgeCallError::Timeout) => {
                    warn!("chrome bridge timed out during open; falling back to CLI launcher");
                }
            }
        }

        self.open_url_fallback(&url).await
    }

    async fn list_tabs(&self) -> Result<BrowserListResult, BrowserError> {
        let bridge_req = BridgeRequest {
            id: String::new(),
            action: BridgeAction::List,
            url: None,
            new_tab: None,
            reload: None,
            tab_id: None,
        };
        let resp = self
            .bridge_state
            .send_request(bridge_req, self.bridge_timeout)
            .await
            .map_err(|_| Self::disconnected_error())?;
        if !resp.ok {
            return Err(BrowserError::Bridge(
                resp.error
                    .unwrap_or_else(|| "Chrome extension list failed".into()),
            ));
        }
        let tabs = parse_tabs_from_result(resp.result)?;
        Ok(normalize_web_tabs(tabs))
    }

    async fn focus_tab(&self, tab_id: i64) -> Result<BrowserFocusResult, BrowserError> {
        let bridge_req = BridgeRequest {
            id: String::new(),
            action: BridgeAction::Focus,
            url: None,
            new_tab: None,
            reload: None,
            tab_id: Some(tab_id),
        };
        let resp = self
            .bridge_state
            .send_request(bridge_req, self.bridge_timeout)
            .await
            .map_err(|_| Self::disconnected_error())?;
        if !resp.ok {
            return Err(BrowserError::Bridge(
                resp.error
                    .unwrap_or_else(|| "Chrome extension focus failed".into()),
            ));
        }
        let window_id = resp
            .result
            .as_ref()
            .and_then(|v| v.get("windowId"))
            .and_then(|v| v.as_i64());
        let workspace_shown = self.show_workspace_if_active().await?;
        Ok(BrowserFocusResult {
            tab_id,
            window_id,
            workspace_shown,
        })
    }

    async fn close_tab(&self, tab_id: i64) -> Result<BrowserCloseResult, BrowserError> {
        let bridge_req = BridgeRequest {
            id: String::new(),
            action: BridgeAction::Close,
            url: None,
            new_tab: None,
            reload: None,
            tab_id: Some(tab_id),
        };
        let resp = self
            .bridge_state
            .send_request(bridge_req, self.bridge_timeout)
            .await
            .map_err(|_| Self::disconnected_error())?;
        if !resp.ok {
            return Err(BrowserError::Bridge(
                resp.error
                    .unwrap_or_else(|| "Chrome extension close failed".into()),
            ));
        }
        Ok(BrowserCloseResult { tab_id })
    }

    async fn hide(&self) -> Result<BrowserHideResult, BrowserError> {
        if !self.compositor.is_active() {
            return Ok(BrowserHideResult {
                hidden: false,
                compositor_active: false,
            });
        }
        let hidden = self
            .compositor
            .hide_special_workspace(&self.special_workspace)
            .await
            .map_err(|e| BrowserError::Compositor(e.to_string()))?;
        Ok(BrowserHideResult {
            hidden,
            compositor_active: true,
        })
    }
}
