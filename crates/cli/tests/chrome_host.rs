use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hypersession_core::{BrowserBackend, BrowserOpenRequest, BrowserTab};
use hypersession_terminal::{
    ActiveWindow, ActiveWorkspace, BridgeAction, BridgeRequest, BridgeResponse,
    ChromeBrowserBackend, CompositorClient, CompositorControl, CompositorError,
    read_native_message, write_native_message,
};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

struct NoopCompositor {
    active: bool,
    shows: Mutex<Vec<String>>,
}

#[async_trait]
impl CompositorControl for NoopCompositor {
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
        Ok(false)
    }
    async fn show_special_workspace(&self, name: &str) -> Result<bool, CompositorError> {
        self.shows.lock().unwrap().push(name.to_string());
        Ok(true)
    }
    async fn hide_special_workspace(&self, _name: &str) -> Result<bool, CompositorError> {
        Ok(false)
    }
    async fn list_clients(&self) -> Result<Vec<CompositorClient>, CompositorError> {
        Ok(vec![])
    }
    async fn exec_in_workspace(
        &self,
        _workspace: &str,
        _command: &str,
    ) -> Result<(), CompositorError> {
        Ok(())
    }
}

#[tokio::test]
async fn chrome_host_binary_bridges_stdio_to_browser_backend_and_exits_on_eof() {
    let dir = tempfile::tempdir().unwrap();
    let socket_path = dir.path().join("hypersession-chrome.sock");

    let compositor = Arc::new(NoopCompositor {
        active: true,
        shows: Mutex::new(Vec::new()),
    });
    let backend = Arc::new(ChromeBrowserBackend::new(compositor.clone(), None));
    let handle = backend.start_bridge(socket_path.clone()).await.unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_hypersession"))
        .arg("chrome-host")
        .arg("--chrome-socket")
        .arg(&socket_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn hypersession chrome-host");

    let mut child_stdin = child.stdin.take().unwrap();
    let mut child_stdout = child.stdout.take().unwrap();

    tokio::time::timeout(Duration::from_secs(3), async {
        while !backend.is_bridge_connected() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("chrome-host binary did not connect");

    let ext_task = tokio::spawn(async move {
        for _ in 0..4 {
            let raw = read_native_message(&mut child_stdout)
                .await
                .unwrap()
                .expect("expected request frame");
            let req: BridgeRequest = serde_json::from_slice(&raw).unwrap();
            let resp = match req.action {
                BridgeAction::Open => BridgeResponse {
                    id: req.id,
                    ok: true,
                    result: Some(serde_json::json!({
                        "tabId": 10,
                        "windowId": 2,
                        "reused": false,
                        "reloaded": req.reload.unwrap_or(false),
                    })),
                    error: None,
                },
                BridgeAction::List => BridgeResponse {
                    id: req.id,
                    ok: true,
                    result: Some(serde_json::json!({
                        "tabs": [
                            BrowserTab { tab_id: 10, window_id: 2, title: "App".into(), url: "http://localhost:3000".into(), active: true }
                        ]
                    })),
                    error: None,
                },
                BridgeAction::Focus => BridgeResponse {
                    id: req.id,
                    ok: true,
                    result: Some(serde_json::json!({ "tabId": req.tab_id, "windowId": 2 })),
                    error: None,
                },
                BridgeAction::Close => BridgeResponse {
                    id: req.id,
                    ok: true,
                    result: Some(serde_json::json!({ "tabId": req.tab_id })),
                    error: None,
                },
            };
            write_native_message(&mut child_stdin, &serde_json::to_vec(&resp).unwrap())
                .await
                .unwrap();
        }
        // Close stdin to signal clean EOF exit.
        child_stdin.shutdown().await.unwrap();
        // Ensure no stray trailing bytes were emitted on stdout.
        assert_eq!(read_native_message(&mut child_stdout).await.unwrap(), None);
    });

    let opened = backend
        .open_url(&BrowserOpenRequest {
            url: "http://localhost:3000".into(),
            new_tab: false,
            reload: true,
        })
        .await
        .unwrap();
    assert!(!opened.via_fallback);
    assert!(opened.workspace_shown);
    assert_eq!(opened.tab_id, Some(10));

    let listed = backend.list_tabs().await.unwrap();
    assert_eq!(listed.total_count, 1);
    assert_eq!(listed.tabs[0].tab_id, 10);

    let focused = backend.focus_tab(10).await.unwrap();
    assert_eq!(focused.tab_id, 10);
    assert!(focused.workspace_shown);

    let closed = backend.close_tab(10).await.unwrap();
    assert_eq!(closed.tab_id, 10);

    assert_eq!(
        *compositor.shows.lock().unwrap(),
        vec!["special:special".to_string(), "special:special".to_string()]
    );

    ext_task.await.unwrap();
    let status = tokio::time::timeout(Duration::from_secs(3), child.wait())
        .await
        .expect("chrome-host did not exit on EOF")
        .unwrap();
    assert!(status.success(), "expected clean exit, got {status}");

    handle.shutdown().await;
}
