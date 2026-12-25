use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hypersession_core::{BrowserError, BrowserHideResult, BrowserOpenRequest, BrowserBackend};
use hypersession_terminal::{
    ActiveWindow, ActiveWorkspace, ChromeBrowserBackend, CompositorClient, CompositorControl,
    CompositorError, resolve_chrome_binary, shell_single_quote,
};

#[derive(Debug, Clone, PartialEq, Eq)]
enum Call {
    ListClients,
    ShowSpecial(String),
    HideSpecial(String),
    ExecInWorkspace { workspace: String, command: String },
}

struct FakeCompositor {
    active: bool,
    visible: Mutex<bool>,
    clients: Mutex<Vec<CompositorClient>>,
    calls: Mutex<Vec<Call>>,
}

impl FakeCompositor {
    fn new(active: bool, visible: bool, clients: Vec<CompositorClient>) -> Self {
        Self {
            active,
            visible: Mutex::new(visible),
            clients: Mutex::new(clients),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    fn is_visible_state(&self) -> bool {
        *self.visible.lock().unwrap()
    }
}

#[async_trait]
impl CompositorControl for FakeCompositor {
    fn is_active(&self) -> bool {
        self.active
    }

    async fn active_window(&self) -> Result<Option<ActiveWindow>, CompositorError> {
        Ok(None)
    }

    async fn active_workspace(&self) -> Result<Option<ActiveWorkspace>, CompositorError> {
        Ok(None)
    }

    async fn focus_window_by_pid(&self, _pid: u32) -> Result<(), CompositorError> {
        Ok(())
    }

    async fn focus_window_by_address(&self, _address: &str) -> Result<(), CompositorError> {
        Ok(())
    }

    async fn switch_workspace(&self, _workspace_id: i64) -> Result<(), CompositorError> {
        Ok(())
    }

    async fn is_special_workspace_visible(&self, _name: &str) -> Result<bool, CompositorError> {
        Ok(*self.visible.lock().unwrap())
    }

    async fn show_special_workspace(&self, name: &str) -> Result<bool, CompositorError> {
        self.calls
            .lock()
            .unwrap()
            .push(Call::ShowSpecial(name.to_string()));
        let mut vis = self.visible.lock().unwrap();
        if *vis {
            Ok(false)
        } else {
            *vis = true;
            Ok(true)
        }
    }

    async fn hide_special_workspace(&self, name: &str) -> Result<bool, CompositorError> {
        self.calls
            .lock()
            .unwrap()
            .push(Call::HideSpecial(name.to_string()));
        let mut vis = self.visible.lock().unwrap();
        if *vis {
            *vis = false;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    async fn list_clients(&self) -> Result<Vec<CompositorClient>, CompositorError> {
        self.calls.lock().unwrap().push(Call::ListClients);
        Ok(self.clients.lock().unwrap().clone())
    }

    async fn exec_in_workspace(
        &self,
        workspace: &str,
        command: &str,
    ) -> Result<(), CompositorError> {
        self.calls.lock().unwrap().push(Call::ExecInWorkspace {
            workspace: workspace.to_string(),
            command: command.to_string(),
        });
        Ok(())
    }
}

fn write_executable(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, body).unwrap();
    let mut perms = std::fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).unwrap();
}

static SCRIPT_SPAWN_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn make_fake_chrome_script(dir: &Path, log_file: &Path) -> PathBuf {
    let script = dir.join("fake-chrome");
    let body = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\n",
        shell_single_quote(&log_file.to_string_lossy())
    );
    write_executable(&script, &body);
    script
}

async fn wait_for_file(path: &Path) -> String {
    for _ in 0..50 {
        if let Ok(content) = std::fs::read_to_string(path)
            && !content.is_empty()
        {
            return content;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for marker file {}", path.display());
}

#[test]
fn resolve_chrome_binary_follows_strict_priority_order() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let local_bin = home.join(".local/bin/google-chrome");
    let path_dir = dir.path().join("bin");
    let override_bin = dir.path().join("override-chrome");

    write_executable(&path_dir.join("xdg-open"), "#!/bin/sh\n");
    assert_eq!(
        resolve_chrome_binary(None, Some(&home), Some(path_dir.as_os_str())),
        Some(path_dir.join("xdg-open"))
    );

    write_executable(&path_dir.join("google-chrome-stable"), "#!/bin/sh\n");
    assert_eq!(
        resolve_chrome_binary(None, Some(&home), Some(path_dir.as_os_str())),
        Some(path_dir.join("google-chrome-stable"))
    );

    write_executable(&path_dir.join("google-chrome"), "#!/bin/sh\n");
    assert_eq!(
        resolve_chrome_binary(None, Some(&home), Some(path_dir.as_os_str())),
        Some(path_dir.join("google-chrome"))
    );

    // Non-executable local wrapper is skipped.
    std::fs::create_dir_all(local_bin.parent().unwrap()).unwrap();
    std::fs::write(&local_bin, "#!/bin/sh\n").unwrap();
    let mut perms = std::fs::metadata(&local_bin).unwrap().permissions();
    perms.set_mode(0o644);
    std::fs::set_permissions(&local_bin, perms).unwrap();
    assert_eq!(
        resolve_chrome_binary(None, Some(&home), Some(path_dir.as_os_str())),
        Some(path_dir.join("google-chrome"))
    );

    // Executable local wrapper beats PATH google-chrome.
    write_executable(&local_bin, "#!/bin/sh\n");
    assert_eq!(
        resolve_chrome_binary(None, Some(&home), Some(path_dir.as_os_str())),
        Some(local_bin.clone())
    );

    // CHROME_BIN override beats everything.
    assert_eq!(
        resolve_chrome_binary(Some(&override_bin), Some(&home), Some(path_dir.as_os_str())),
        Some(override_bin)
    );
}

#[tokio::test]
async fn open_url_cold_starts_into_special_workspace_and_escapes_args() {
    let dir = tempfile::tempdir().unwrap();
    let fake_bin = dir.path().join("chrome'bin");
    write_executable(&fake_bin, "#!/bin/sh\n");

    let compositor = Arc::new(FakeCompositor::new(true, false, vec![]));
    let backend = ChromeBrowserBackend::new(compositor.clone(), Some(fake_bin.clone()));

    let res = backend
        .open_url(&BrowserOpenRequest {
            url: "https://example.com/a?x=1&y='2'".into(),
            new_tab: false,
            reload: false,
        })
        .await
        .unwrap();

    assert!(res.via_fallback);
    assert!(res.workspace_shown);
    assert!(!res.reused);
    assert!(compositor.is_visible_state());

    let expected_cmd = format!(
        "{} {}",
        shell_single_quote(&fake_bin.to_string_lossy()),
        shell_single_quote("https://example.com/a?x=1&y='2'")
    );
    assert_eq!(
        compositor.calls(),
        vec![
            Call::ListClients,
            Call::ExecInWorkspace {
                workspace: "special:special".into(),
                command: expected_cmd,
            },
            Call::ShowSpecial("special:special".into()),
        ]
    );
}

#[tokio::test]
async fn open_url_with_running_chrome_spawns_singleton_and_shows_idempotently() {
    let _guard = SCRIPT_SPAWN_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let log_file = dir.path().join("args.log");
    let fake_bin = make_fake_chrome_script(dir.path(), &log_file);

    let chrome_client = CompositorClient {
        address: "0xabc".into(),
        pid: 4242,
        class: "Google-chrome".into(),
        workspace_name: "special:special".into(),
        workspace_id: Some(-99),
    };
    let compositor = Arc::new(FakeCompositor::new(true, true, vec![chrome_client]));
    let backend = ChromeBrowserBackend::new(compositor.clone(), Some(fake_bin));

    let res = backend
        .open_url(&BrowserOpenRequest {
            url: "https://example.com/docs".into(),
            new_tab: true,
            reload: false,
        })
        .await
        .unwrap();

    assert!(res.via_fallback);
    assert!(res.workspace_shown);
    assert_eq!(wait_for_file(&log_file).await.trim(), "https://example.com/docs");
    assert_eq!(
        compositor.calls(),
        vec![
            Call::ListClients,
            Call::ShowSpecial("special:special".into()),
        ]
    );
}

#[tokio::test]
async fn hide_is_idempotent_under_hyprland() {
    let compositor = Arc::new(FakeCompositor::new(true, true, vec![]));
    let backend = ChromeBrowserBackend::new(compositor.clone(), None);

    assert_eq!(
        backend.hide().await.unwrap(),
        BrowserHideResult {
            hidden: true,
            compositor_active: true,
        }
    );
    assert_eq!(
        backend.hide().await.unwrap(),
        BrowserHideResult {
            hidden: false,
            compositor_active: true,
        }
    );
    assert_eq!(
        compositor.calls(),
        vec![
            Call::HideSpecial("special:special".into()),
            Call::HideSpecial("special:special".into()),
        ]
    );
}

#[tokio::test]
async fn non_hyprland_skips_compositor_calls_and_hides_gracefully() {
    let _guard = SCRIPT_SPAWN_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let log_file = dir.path().join("args.log");
    let fake_bin = make_fake_chrome_script(dir.path(), &log_file);

    let compositor = Arc::new(FakeCompositor::new(false, false, vec![]));
    let backend = ChromeBrowserBackend::new(compositor.clone(), Some(fake_bin));

    let open_res = backend
        .open_url(&BrowserOpenRequest {
            url: "https://example.org".into(),
            new_tab: false,
            reload: false,
        })
        .await
        .unwrap();

    assert!(open_res.via_fallback);
    assert!(!open_res.workspace_shown);
    assert_eq!(wait_for_file(&log_file).await.trim(), "https://example.org");

    assert_eq!(
        backend.hide().await.unwrap(),
        BrowserHideResult {
            hidden: false,
            compositor_active: false,
        }
    );
    assert!(compositor.calls().is_empty());
}

#[tokio::test]
async fn list_focus_close_return_actionable_disconnected_errors() {
    let compositor = Arc::new(FakeCompositor::new(false, false, vec![]));
    let backend = ChromeBrowserBackend::new(compositor, None);

    for err in [
        backend.list_tabs().await.unwrap_err(),
        backend.focus_tab(1).await.unwrap_err(),
        backend.close_tab(1).await.unwrap_err(),
    ] {
        match err {
            BrowserError::NotConnected(msg) => {
                assert!(
                    msg.contains("hypersession install") && msg.contains("chrome://extensions"),
                    "unexpected error message: {msg}"
                );
            }
            other => panic!("expected NotConnected, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn open_url_rejects_invalid_url_without_compositor_calls() {
    let compositor = Arc::new(FakeCompositor::new(true, false, vec![]));
    let backend = ChromeBrowserBackend::new(compositor.clone(), None);

    let err = backend
        .open_url(&BrowserOpenRequest {
            url: "file:///etc/passwd".into(),
            new_tab: false,
            reload: false,
        })
        .await
        .unwrap_err();

    assert!(matches!(err, BrowserError::InvalidUrl(_)));
    assert!(compositor.calls().is_empty());
}
