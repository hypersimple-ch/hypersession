use std::io::Cursor;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hypersession_core::{
    BrowserBackend, BrowserError, BrowserOpenRequest, BrowserTab,
};
use hypersession_terminal::chrome_bridge::{
    BridgeAction, BridgeRequest, BridgeResponse, MAX_NATIVE_MESSAGE_BYTES, read_native_message,
    run_chrome_host_bridge, write_native_message,
};
use hypersession_terminal::{
    ActiveWindow, ActiveWorkspace, ChromeBrowserBackend, CompositorClient, CompositorControl,
    CompositorError,
};
use tokio::io::{AsyncWriteExt, DuplexStream};

struct FakeCompositor {
    active: bool,
    visible: Mutex<bool>,
    show_calls: Mutex<Vec<String>>,
}

impl FakeCompositor {
    fn new(active: bool, visible: bool) -> Self {
        Self {
            active,
            visible: Mutex::new(visible),
            show_calls: Mutex::new(Vec::new()),
        }
    }

    fn show_calls(&self) -> Vec<String> {
        self.show_calls.lock().unwrap().clone()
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
        self.show_calls.lock().unwrap().push(name.to_string());
        let mut vis = self.visible.lock().unwrap();
        if *vis {
            Ok(false)
        } else {
            *vis = true;
            Ok(true)
        }
    }
    async fn hide_special_workspace(&self, name: &str) -> Result<bool, CompositorError> {
        let _ = name;
        let mut vis = self.visible.lock().unwrap();
        if *vis {
            *vis = false;
            Ok(true)
        } else {
            Ok(false)
        }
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

fn write_fake_chrome_script(dir: &std::path::Path) -> std::path::PathBuf {
    let script = dir.join("fake-chrome.sh");
    let log = dir.join("fake-chrome.log");
    std::fs::write(
        &script,
        format!("#!/usr/bin/env bash\necho \"$@\" >> '{}'\n", log.display()),
    )
    .unwrap();
    let mut perms = std::fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script, perms).unwrap();
    script
}

/// Spawns `run_chrome_host_bridge` wired to duplex streams representing Chrome's stdio.
fn spawn_bridge_client(
    socket_path: std::path::PathBuf,
) -> (DuplexStream, DuplexStream, tokio::task::JoinHandle<std::io::Result<()>>) {
    let (ext_to_host, host_stdin) = tokio::io::duplex(65536);
    let (host_stdout, ext_from_host) = tokio::io::duplex(65536);
    let handle = tokio::spawn(async move {
        run_chrome_host_bridge(&socket_path, host_stdin, host_stdout).await
    });
    (ext_to_host, ext_from_host, handle)
}

async fn wait_for_connected_bridge(backend: &ChromeBrowserBackend) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while !backend.is_bridge_connected() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("bridge did not connect in time");
}

#[tokio::test]
async fn native_messaging_roundtrip_and_clean_eof() {
    let mut buf = Vec::new();
    let msg1 = br#"{"id":"1","ok":true,"result":{"tabs":[]}}"#;
    let msg2 = br#"{"id":"2","action":"list"}"#;

    write_native_message(&mut buf, msg1).await.unwrap();
    write_native_message(&mut buf, msg2).await.unwrap();

    // Verify exact 4-byte little-endian length prefix format.
    assert_eq!(&buf[..4], &(msg1.len() as u32).to_le_bytes());

    let mut reader = Cursor::new(buf);
    assert_eq!(read_native_message(&mut reader).await.unwrap(), Some(msg1.to_vec()));
    assert_eq!(read_native_message(&mut reader).await.unwrap(), Some(msg2.to_vec()));
    assert_eq!(read_native_message(&mut reader).await.unwrap(), None);
}

#[tokio::test]
async fn native_messaging_rejects_oversized_frames() {
    let oversized_len = (MAX_NATIVE_MESSAGE_BYTES as u32) + 1;
    let mut reader = Cursor::new(oversized_len.to_le_bytes().to_vec());
    let err = read_native_message(&mut reader).await.unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

    let big_payload = vec![b'a'; MAX_NATIVE_MESSAGE_BYTES + 1];
    let mut writer = Vec::new();
    let err = write_native_message(&mut writer, &big_payload).await.unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
}

#[tokio::test]
async fn native_messaging_rejects_truncated_header() {
    let mut reader = Cursor::new(vec![0x01, 0x02]);
    let err = read_native_message(&mut reader).await.unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
}

#[tokio::test]
async fn bridge_routes_open_list_focus_close_and_shows_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let socket_path = dir.path().join("chrome.sock");
    let compositor = Arc::new(FakeCompositor::new(true, false));
    let backend = Arc::new(ChromeBrowserBackend::new(compositor.clone(), None));
    let handle = backend.start_bridge(socket_path.clone()).await.unwrap();

    let (mut ext_to_host, mut ext_from_host, bridge_task) = spawn_bridge_client(socket_path);
    wait_for_connected_bridge(&backend).await;

    let seen_requests = Arc::new(Mutex::new(Vec::<BridgeRequest>::new()));
    let seen_clone = seen_requests.clone();
    let ext_task = tokio::spawn(async move {
        while let Some(raw) = read_native_message(&mut ext_from_host).await.unwrap() {
            let req: BridgeRequest = serde_json::from_slice(&raw).unwrap();
            seen_clone.lock().unwrap().push(req.clone());
            let resp = match req.action {
                BridgeAction::Open => BridgeResponse {
                    id: req.id,
                    ok: true,
                    result: Some(serde_json::json!({
                        "url": req.url,
                        "tabId": 42,
                        "windowId": 7,
                        "reused": true,
                        "reloaded": req.reload.unwrap_or(false),
                    })),
                    error: None,
                },
                BridgeAction::List => BridgeResponse {
                    id: req.id,
                    ok: true,
                    result: Some(serde_json::json!({
                        "tabs": [
                            BrowserTab { tab_id: 1, window_id: 7, title: "Settings".into(), url: "chrome://settings".into(), active: false },
                            BrowserTab { tab_id: 2, window_id: 7, title: "Docs".into(), url: "https://example.com".into(), active: false },
                            BrowserTab { tab_id: 3, window_id: 7, title: "Local".into(), url: "http://localhost:3000".into(), active: true },
                        ]
                    })),
                    error: None,
                },
                BridgeAction::Focus => BridgeResponse {
                    id: req.id,
                    ok: true,
                    result: Some(serde_json::json!({
                        "tabId": req.tab_id,
                        "windowId": 7,
                    })),
                    error: None,
                },
                BridgeAction::Close => BridgeResponse {
                    id: req.id,
                    ok: true,
                    result: Some(serde_json::json!({
                        "tabId": req.tab_id,
                    })),
                    error: None,
                },
            };
            let bytes = serde_json::to_vec(&resp).unwrap();
            write_native_message(&mut ext_to_host, &bytes).await.unwrap();
        }
        ext_to_host.shutdown().await.unwrap();
    });

    // open with newTab + reload
    let open_res = backend
        .open_url(&BrowserOpenRequest {
            url: "http://localhost:3000".into(),
            new_tab: true,
            reload: true,
        })
        .await
        .unwrap();
    assert!(!open_res.via_fallback);
    assert!(open_res.workspace_shown);
    assert_eq!(open_res.tab_id, Some(42));
    assert_eq!(open_res.window_id, Some(7));
    assert!(open_res.reused);
    assert!(open_res.reloaded);

    // list filters non-web URLs and orders active first
    let list_res = backend.list_tabs().await.unwrap();
    assert_eq!(list_res.total_count, 2);
    assert!(!list_res.truncated);
    assert_eq!(list_res.tabs[0].tab_id, 3);
    assert_eq!(list_res.tabs[1].tab_id, 2);

    // focus shows workspace
    let focus_res = backend.focus_tab(2).await.unwrap();
    assert_eq!(focus_res.tab_id, 2);
    assert_eq!(focus_res.window_id, Some(7));
    assert!(focus_res.workspace_shown);

    // close does not fail
    let close_res = backend.close_tab(2).await.unwrap();
    assert_eq!(close_res.tab_id, 2);

    assert_eq!(
        compositor.show_calls(),
        vec!["special:special".to_string(), "special:special".to_string()]
    );

    let reqs = seen_requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 4);
    assert_eq!(reqs[0].action, BridgeAction::Open);
    assert_eq!(reqs[0].new_tab, Some(true));
    assert_eq!(reqs[0].reload, Some(true));
    assert_eq!(reqs[1].action, BridgeAction::List);
    assert_eq!(reqs[2].action, BridgeAction::Focus);
    assert_eq!(reqs[2].tab_id, Some(2));
    assert_eq!(reqs[3].action, BridgeAction::Close);
    assert_eq!(reqs[3].tab_id, Some(2));

    ext_task.abort();
    let _ = ext_task.await;
    let _ = bridge_task.await;
    handle.shutdown().await;
}

#[tokio::test]
async fn bridge_correlates_concurrent_out_of_order_responses() {
    let dir = tempfile::tempdir().unwrap();
    let socket_path = dir.path().join("chrome.sock");
    let compositor = Arc::new(FakeCompositor::new(false, false));
    let backend = Arc::new(ChromeBrowserBackend::new(compositor, None));
    let handle = backend.start_bridge(socket_path.clone()).await.unwrap();

    let (mut ext_to_host, mut ext_from_host, bridge_task) = spawn_bridge_client(socket_path);
    wait_for_connected_bridge(&backend).await;

    let ext_task = tokio::spawn(async move {
        // Read two requests before replying in reverse order.
        let raw1 = read_native_message(&mut ext_from_host).await.unwrap().unwrap();
        let req1: BridgeRequest = serde_json::from_slice(&raw1).unwrap();
        let raw2 = read_native_message(&mut ext_from_host).await.unwrap().unwrap();
        let req2: BridgeRequest = serde_json::from_slice(&raw2).unwrap();

        let resp2 = BridgeResponse {
            id: req2.id,
            ok: true,
            result: Some(serde_json::json!({ "tabId": req2.tab_id, "windowId": 9 })),
            error: None,
        };
        let resp1 = BridgeResponse {
            id: req1.id,
            ok: true,
            result: Some(serde_json::json!({ "tabId": req1.tab_id, "windowId": 5 })),
            error: None,
        };
        write_native_message(&mut ext_to_host, &serde_json::to_vec(&resp2).unwrap())
            .await
            .unwrap();
        write_native_message(&mut ext_to_host, &serde_json::to_vec(&resp1).unwrap())
            .await
            .unwrap();
        ext_to_host.shutdown().await.unwrap();
    });

    let b1 = backend.clone();
    let b2 = backend.clone();
    let (r1, r2) = tokio::join!(b1.focus_tab(101), b2.focus_tab(202));
    let r1 = r1.unwrap();
    let r2 = r2.unwrap();
    assert_eq!(r1.tab_id, 101);
    assert_eq!(r1.window_id, Some(5));
    assert_eq!(r2.tab_id, 202);
    assert_eq!(r2.window_id, Some(9));

    handle.shutdown().await;
    let _ = bridge_task.await;
    let _ = ext_task.await;
}

#[tokio::test]
async fn bridge_timeout_falls_back_for_open_and_errors_for_tab_ops() {
    let dir = tempfile::tempdir().unwrap();
    let socket_path = dir.path().join("chrome.sock");
    let fake_chrome = write_fake_chrome_script(dir.path());
    let compositor = Arc::new(FakeCompositor::new(false, false));
    let backend = Arc::new(
        ChromeBrowserBackend::new(compositor, Some(fake_chrome))
            .with_bridge_timeout(Duration::from_millis(80)),
    );
    let handle = backend.start_bridge(socket_path.clone()).await.unwrap();

    // Connected client that never responds.
    let (_ext_to_host, _ext_from_host, bridge_task) = spawn_bridge_client(socket_path);
    wait_for_connected_bridge(&backend).await;

    let open_res = backend
        .open_url(&BrowserOpenRequest {
            url: "http://localhost:8080".into(),
            new_tab: false,
            reload: false,
        })
        .await
        .unwrap();
    assert!(open_res.via_fallback);

    for err in [
        backend.list_tabs().await.unwrap_err(),
        backend.focus_tab(1).await.unwrap_err(),
        backend.close_tab(1).await.unwrap_err(),
    ] {
        assert!(matches!(err, BrowserError::NotConnected(_)), "unexpected error: {err:?}");
        assert!(err.to_string().contains("hypersession install"));
    }

    drop(_ext_to_host);
    let _ = bridge_task.await;
    handle.shutdown().await;
}

#[tokio::test]
async fn bridge_recovers_cleanly_after_disconnect_and_reconnect() {
    let dir = tempfile::tempdir().unwrap();
    let socket_path = dir.path().join("chrome.sock");
    let compositor = Arc::new(FakeCompositor::new(false, false));
    let backend = Arc::new(ChromeBrowserBackend::new(compositor, None));
    let handle = backend.start_bridge(socket_path.clone()).await.unwrap();

    // First connection connects then disconnects on stdin EOF.
    let (mut ext1_in, _ext1_out, bridge1) = spawn_bridge_client(socket_path.clone());
    wait_for_connected_bridge(&backend).await;
    ext1_in.shutdown().await.unwrap();
    bridge1.await.unwrap().unwrap();

    tokio::time::timeout(Duration::from_secs(2), async {
        while backend.is_bridge_connected() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("bridge should report disconnected");

    // Second connection reconnects and serves requests normally.
    let (mut ext2_in, mut ext2_out, bridge2) = spawn_bridge_client(socket_path);
    wait_for_connected_bridge(&backend).await;

    let ext2_task = tokio::spawn(async move {
        let raw = read_native_message(&mut ext2_out).await.unwrap().unwrap();
        let req: BridgeRequest = serde_json::from_slice(&raw).unwrap();
        let resp = BridgeResponse {
            id: req.id,
            ok: true,
            result: Some(serde_json::json!({ "tabId": 77 })),
            error: None,
        };
        write_native_message(&mut ext2_in, &serde_json::to_vec(&resp).unwrap())
            .await
            .unwrap();
        ext2_in.shutdown().await.unwrap();
    });

    let close_res = backend.close_tab(77).await.unwrap();
    assert_eq!(close_res.tab_id, 77);

    ext2_task.await.unwrap();
    bridge2.await.unwrap().unwrap();
    handle.shutdown().await;
}
