use std::ffi::{OsStr, OsString};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use async_trait::async_trait;
use hypersession_core::{
    BrowserBackend, BrowserCloseResult, BrowserError, BrowserFocusResult, BrowserHideResult,
    BrowserListResult, BrowserOpenRequest, BrowserOpenResult, DEFAULT_SPECIAL_WORKSPACE,
    validate_web_url,
};
use tokio::process::Command;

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

/// `BrowserBackend` backed by idempotent Hyprland `special:special` workspace control
/// and a Chrome CLI launcher fallback.
pub struct ChromeBrowserBackend {
    compositor: Arc<dyn CompositorControl>,
    chrome_bin: Option<PathBuf>,
    special_workspace: String,
    home_override: Option<PathBuf>,
    path_override: Option<OsString>,
}

impl ChromeBrowserBackend {
    pub fn new(compositor: Arc<dyn CompositorControl>, chrome_bin: Option<PathBuf>) -> Self {
        Self {
            compositor,
            chrome_bin,
            special_workspace: DEFAULT_SPECIAL_WORKSPACE.to_string(),
            home_override: None,
            path_override: None,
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
}

#[async_trait]
impl BrowserBackend for ChromeBrowserBackend {
    async fn open_url(
        &self,
        request: &BrowserOpenRequest,
    ) -> Result<BrowserOpenResult, BrowserError> {
        let url = validate_web_url(&request.url)?;
        let bin = self.resolve_binary()?;

        if !self.compositor.is_active() {
            spawn_detached(&bin, &url)?;
            return Ok(BrowserOpenResult {
                url,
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
            spawn_detached(&bin, &url)?;
        } else {
            let cmd = format!(
                "{} {}",
                shell_single_quote(&bin.to_string_lossy()),
                shell_single_quote(&url)
            );
            self.compositor
                .exec_in_workspace(&self.special_workspace, &cmd)
                .await
                .map_err(|e| BrowserError::Compositor(e.to_string()))?;
        }

        self.compositor
            .show_special_workspace(&self.special_workspace)
            .await
            .map_err(|e| BrowserError::Compositor(e.to_string()))?;

        Ok(BrowserOpenResult {
            url,
            tab_id: None,
            window_id: None,
            reused: false,
            reloaded: false,
            via_fallback: true,
            workspace_shown: true,
        })
    }

    async fn list_tabs(&self) -> Result<BrowserListResult, BrowserError> {
        Err(Self::disconnected_error())
    }

    async fn focus_tab(&self, _tab_id: i64) -> Result<BrowserFocusResult, BrowserError> {
        Err(Self::disconnected_error())
    }

    async fn close_tab(&self, _tab_id: i64) -> Result<BrowserCloseResult, BrowserError> {
        Err(Self::disconnected_error())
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
