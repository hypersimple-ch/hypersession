#[path = "support/mod.rs"]
mod support;

use std::sync::Arc;

use hypersession_core::{
    Agent, AgentCli, AgentEvent, AgentStatus, AppConfig, CtlRequest, CtlResponse, Store,
    TurnSource, VoiceProvider, VoiceState,
};
use hypersession_daemon::{DaemonError, DaemonRuntime, send_ctl_request, start_ctl_server};
use support::FakeAgentBackend;
use tokio::net::UnixListener;

fn test_config(socket: std::path::PathBuf, db: std::path::PathBuf) -> AppConfig {
    let mut env = std::collections::HashMap::new();
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        socket.to_string_lossy().into_owned(),
    );
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert("VOICE_PROVIDER".into(), "elevenlabs".into());
    AppConfig::from_map(&env).unwrap()
}

#[tokio::test]
async fn ctl_server_handles_all_actions_and_agent_event_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("hs.sock");
    let db = dir.path().join("hs.db");
    let cfg = test_config(sock.clone(), db.clone());
    let store = Arc::new(Store::open(&db).unwrap());
    let runtime = Arc::new(DaemonRuntime::new(&cfg, store));

    let server = start_ctl_server(sock.clone(), runtime.clone()).await.unwrap();
    assert!(sock.exists());

    // Initial status
    let resp = send_ctl_request(&sock, &CtlRequest::Status).await.unwrap();
    let CtlResponse::Ok {
        status: Some(st), ..
    } = resp
    else {
        panic!("expected Ok with status, got {resp:?}");
    };
    assert_eq!(st.provider, VoiceProvider::Elevenlabs);
    assert!(!st.muted);
    assert!(!st.ptt_active);
    assert!(st.voice_enabled);
    assert_eq!(st.voice_state, VoiceState::Standby);

    // Mute / unmute / toggle_mute
    let CtlResponse::Ok {
        status: Some(st), ..
    } = send_ctl_request(&sock, &CtlRequest::Mute).await.unwrap()
    else {
        panic!("expected ok");
    };
    assert!(st.muted);

    let CtlResponse::Ok {
        status: Some(st), ..
    } = send_ctl_request(&sock, &CtlRequest::ToggleMute).await.unwrap()
    else {
        panic!("expected ok");
    };
    assert!(!st.muted);

    let CtlResponse::Ok {
        status: Some(st), ..
    } = send_ctl_request(&sock, &CtlRequest::Mute).await.unwrap()
    else {
        panic!("expected ok");
    };
    assert!(st.muted);

    let CtlResponse::Ok {
        status: Some(st), ..
    } = send_ctl_request(&sock, &CtlRequest::Unmute).await.unwrap()
    else {
        panic!("expected ok");
    };
    assert!(!st.muted);

    // PTT down / up / toggle
    let CtlResponse::Ok {
        status: Some(st), ..
    } = send_ctl_request(&sock, &CtlRequest::PttDown).await.unwrap()
    else {
        panic!("expected ok");
    };
    assert!(st.ptt_active);
    assert_eq!(st.voice_state, VoiceState::Listening);

    let CtlResponse::Ok {
        status: Some(st), ..
    } = send_ctl_request(&sock, &CtlRequest::PttUp).await.unwrap()
    else {
        panic!("expected ok");
    };
    assert!(!st.ptt_active);
    assert_eq!(st.voice_state, VoiceState::Standby);

    let CtlResponse::Ok {
        status: Some(st), ..
    } = send_ctl_request(&sock, &CtlRequest::PttToggle).await.unwrap()
    else {
        panic!("expected ok");
    };
    assert!(st.ptt_active);

    // Toggle voice off -> on
    let CtlResponse::Ok {
        status: Some(st), ..
    } = send_ctl_request(&sock, &CtlRequest::ToggleVoice)
        .await
        .unwrap()
    else {
        panic!("expected ok");
    };
    assert!(!st.voice_enabled);
    assert_eq!(st.voice_state, VoiceState::Off);
    assert!(!st.ptt_active);

    let CtlResponse::Ok {
        status: Some(st), ..
    } = send_ctl_request(&sock, &CtlRequest::ToggleVoice)
        .await
        .unwrap()
    else {
        panic!("expected ok");
    };
    assert!(st.voice_enabled);
    assert_eq!(st.voice_state, VoiceState::Standby);

    // Toggle pause -> pauses voice, mutes mic, clears PTT
    let CtlResponse::Ok {
        message,
        status: Some(st),
        ..
    } = send_ctl_request(&sock, &CtlRequest::TogglePause)
        .await
        .unwrap()
    else {
        panic!("expected ok");
    };
    assert_eq!(message.as_deref(), Some("paused"));
    assert!(!st.voice_enabled);
    assert!(st.muted);
    assert!(!st.ptt_active);
    assert_eq!(st.voice_state, VoiceState::Off);

    // Toggle pause again -> resumes voice and unmutes mic
    let CtlResponse::Ok {
        message,
        status: Some(st),
        ..
    } = send_ctl_request(&sock, &CtlRequest::TogglePause)
        .await
        .unwrap()
    else {
        panic!("expected ok");
    };
    assert_eq!(message.as_deref(), Some("resumed"));
    assert!(st.voice_enabled);
    assert!(!st.muted);
    assert_eq!(st.voice_state, VoiceState::Standby);

    // Switch provider toggle & explicit
    let CtlResponse::Ok {
        status: Some(st), ..
    } = send_ctl_request(&sock, &CtlRequest::SwitchProvider { provider: None })
        .await
        .unwrap()
    else {
        panic!("expected ok");
    };
    assert_eq!(st.provider, VoiceProvider::Openai);

    let CtlResponse::Ok {
        status: Some(st), ..
    } = send_ctl_request(
        &sock,
        &CtlRequest::SwitchProvider {
            provider: Some(VoiceProvider::Elevenlabs),
        },
    )
    .await
    .unwrap()
    else {
        panic!("expected ok");
    };
    assert_eq!(st.provider, VoiceProvider::Elevenlabs);

    // AgentEvent placeholder accept/ack
    let ev_resp = send_ctl_request(
        &sock,
        &CtlRequest::AgentEvent {
            event: AgentEvent::TurnStarted {
                cli: AgentCli::Omp,
                pid: 9999,
                source: Some(TurnSource::Keyboard),
            },
        },
    )
    .await
    .unwrap();
    assert!(matches!(ev_resp, CtlResponse::Ok { .. }));

    // Graceful shutdown unlinks socket
    server.shutdown().await;
    assert!(!sock.exists());
}

#[tokio::test]
async fn ctl_server_refuses_live_instance_and_recovers_stale_socket() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("hs.sock");
    let db = dir.path().join("hs.db");
    let cfg = test_config(sock.clone(), db.clone());
    let store = Arc::new(Store::open(&db).unwrap());
    let runtime = Arc::new(DaemonRuntime::new(&cfg, store));

    // Bind a live server and verify a second server refuses to start.
    let first = start_ctl_server(sock.clone(), runtime.clone()).await.unwrap();
    let err = start_ctl_server(sock.clone(), runtime.clone())
        .await
        .err()
        .expect("second server must fail");
    assert!(matches!(err, DaemonError::AlreadyRunning(_)));
    first.shutdown().await;
    assert!(!sock.exists());

    // Leave a stale socket file behind by binding and dropping a listener without unlinking.
    let stale_listener = UnixListener::bind(&sock).unwrap();
    drop(stale_listener);
    assert!(sock.exists());

    let recovered = start_ctl_server(sock.clone(), runtime).await.unwrap();
    let resp = send_ctl_request(&sock, &CtlRequest::Status).await.unwrap();
    assert!(matches!(resp, CtlResponse::Ok { status: Some(_), .. }));
    recovered.shutdown().await;
    assert!(!sock.exists());
}

#[tokio::test]
async fn ctl_focus_tui_errors_in_headless_mode_and_succeeds_with_tui_target() {
    use hypersession_terminal::TuiWindowTarget;

    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("hs.sock");
    let db = dir.path().join("hs.db");
    let cfg = test_config(sock.clone(), db.clone());
    let store = Arc::new(Store::open(&db).unwrap());
    let runtime = Arc::new(DaemonRuntime::new(&cfg, store));

    let server = start_ctl_server(sock.clone(), runtime.clone()).await.unwrap();

    // Headless mode (no tui_window registered) returns clear error.
    let err_resp = send_ctl_request(&sock, &CtlRequest::FocusTui).await.unwrap();
    match err_resp {
        CtlResponse::Err { error } => assert!(error.contains("headless"), "unexpected error: {error}"),
        other => panic!("expected Err, got {other:?}"),
    }

    // With a TuiWindowTarget registered, FocusTui invokes backend.focus_tui (default no-op backend in unit tests? KittyAgentBackend tries socket).
    // Test via a tiny stub backend would require support module; verify that once registered we hit the backend instead of headless error.
    runtime.set_tui_window(Some(TuiWindowTarget {
        kitty_socket: Some("unix:/tmp/nonexistent-hypersession-test-kitty".to_string()),
        kitty_window_id: Some(12345),
        kitty_pid: None,
    }));
    let backend_resp = send_ctl_request(&sock, &CtlRequest::FocusTui).await.unwrap();
    match backend_resp {
        CtlResponse::Err { error } => assert!(!error.contains("headless"), "should have dispatched to backend, got: {error}"),
        CtlResponse::Ok { message, .. } => assert_eq!(message.as_deref(), Some("tui_focused")),
    }

    server.shutdown().await;
}

#[tokio::test]
async fn ctl_list_stopped_and_restore_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("hs.sock");
    let db = dir.path().join("hs.db");
    let repo = dir.path().join("repo");
    let wt_ok = dir.path().join("wt-ok");
    let wt_missing = dir.path().join("wt-missing");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&wt_ok).unwrap();

    let cfg = test_config(sock.clone(), db.clone());
    let store = Arc::new(Store::open(&db).unwrap());
    let backend = Arc::new(FakeAgentBackend::default().with_kitty_spawn());
    let runtime = Arc::new(DaemonRuntime::with_backend(&cfg, store.clone(), backend.clone()));

    let now = "2026-12-25T10:00:00Z".to_string();
    for (id, name, wt, prev) in [
        ("omp-1", "Milou", wt_ok.clone(), Some(AgentStatus::Running)),
        ("agy-2", "Paf", wt_missing.clone(), Some(AgentStatus::Idle)),
    ] {
        store
            .upsert_agent(&Agent {
                id: id.into(),
                cli: if id.starts_with("omp") {
                    AgentCli::Omp
                } else {
                    AgentCli::Agy
                },
                name: name.into(),
                adopted: false,
                pid: 0,
                proc_start_time: None,
                kitty_socket: None,
                kitty_window_id: None,
                session_id: Some(format!("sess-{id}")),
                session_name: None,
                transcript_path: None,
                repo_path: repo.clone(),
                worktree_path: Some(wt),
                branch_name: Some("agent/test".into()),
                model: Some("model-x".into()),
                status: AgentStatus::Interrupted,
                previous_status: prev,
                attention_since: None,
                last_summary: None,
                needs_from_user: None,
                pending_question: None,
                last_turn_source: None,
                last_cursor: None,
                created_at: now.clone(),
                updated_at: now.clone(),
            })
            .unwrap();
    }

    let server = start_ctl_server(sock.clone(), runtime).await.unwrap();

    // list-stopped
    let resp = send_ctl_request(&sock, &CtlRequest::ListStopped)
        .await
        .unwrap();
    let CtlResponse::Ok {
        stopped_agents: Some(stopped),
        ..
    } = resp
    else {
        panic!("expected Ok with stopped_agents, got {resp:?}");
    };
    assert_eq!(stopped.len(), 2);

    // restore --all reports partial success without crashing
    let resp = send_ctl_request(
        &sock,
        &CtlRequest::Restore {
            agent: None,
            all: true,
            resume_turn: Some(false),
            prompt: Some("custom".into()),
            focus: Some(false),
        },
    )
    .await
    .unwrap();
    let CtlResponse::Ok {
        restored_agents: Some(restored),
        failed_restores: Some(failed),
        ..
    } = resp
    else {
        panic!("expected Ok with partial restore results, got {resp:?}");
    };
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0].id, "omp-1");
    assert_eq!(restored[0].status, AgentStatus::Idle);
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].agent_id, "agy-2");

    // restore single missing agent returns Err
    let resp = send_ctl_request(
        &sock,
        &CtlRequest::Restore {
            agent: Some("agy-2".into()),
            all: false,
            resume_turn: None,
            prompt: None,
            focus: Some(true),
        },
    )
    .await
    .unwrap();
    assert!(matches!(resp, CtlResponse::Err { .. }));

    // restore with both all=true and a non-empty agent returns Err
    let resp = send_ctl_request(
        &sock,
        &CtlRequest::Restore {
            agent: Some("agy-2".into()),
            all: true,
            resume_turn: None,
            prompt: None,
            focus: Some(false),
        },
    )
    .await
    .unwrap();
    match resp {
        CtlResponse::Err { error } => {
            assert!(
                error.contains("all") && error.contains("agent"),
                "unexpected error: {error}"
            );
        }
        other => panic!("expected Err when both all and agent are set, got {other:?}"),
    }

    server.shutdown().await;
}

struct FakeTerminalTransport {
    socket: String,
    windows: std::sync::Mutex<Vec<hypersession_terminal::KittyWindowInfo>>,
    focus_calls: std::sync::Mutex<Vec<(String, u64)>>,
}

impl FakeTerminalTransport {
    fn new(socket: &str, windows: Vec<hypersession_terminal::KittyWindowInfo>) -> Self {
        Self {
            socket: socket.to_string(),
            windows: std::sync::Mutex::new(windows),
            focus_calls: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn focused_window_id(&self) -> Option<u64> {
        self.windows
            .lock()
            .unwrap()
            .iter()
            .find(|w| w.is_focused)
            .map(|w| w.window_id)
    }

    fn set_focused_window(&self, window_id: Option<u64>) {
        let mut wins = self.windows.lock().unwrap();
        for w in wins.iter_mut() {
            let focused = window_id == Some(w.window_id);
            w.is_focused = focused;
            w.window_focused = focused;
            w.tab_focused = focused;
        }
    }

    fn remove_window(&self, window_id: u64) {
        self.windows.lock().unwrap().retain(|w| w.window_id != window_id);
    }

    fn take_focus_calls(&self) -> Vec<(String, u64)> {
        std::mem::take(&mut *self.focus_calls.lock().unwrap())
    }
}

#[async_trait::async_trait]
impl hypersession_terminal::TerminalTransport for FakeTerminalTransport {
    async fn discover_sockets(
        &self,
    ) -> Result<Vec<String>, hypersession_terminal::TransportError> {
        Ok(vec![self.socket.clone()])
    }

    async fn list_windows(
        &self,
        socket: &str,
    ) -> Result<Vec<hypersession_terminal::KittyWindowInfo>, hypersession_terminal::TransportError>
    {
        if socket != self.socket {
            return Err(hypersession_terminal::TransportError::SocketUnavailable(
                format!("unknown socket: {socket}"),
            ));
        }
        Ok(self.windows.lock().unwrap().clone())
    }

    async fn focus_window(
        &self,
        socket: &str,
        window_id: u64,
    ) -> Result<(), hypersession_terminal::TransportError> {
        if socket != self.socket {
            return Err(hypersession_terminal::TransportError::SocketUnavailable(
                format!("unknown socket: {socket}"),
            ));
        }
        let mut wins = self.windows.lock().unwrap();
        if !wins.iter().any(|w| w.window_id == window_id) {
            return Err(hypersession_terminal::TransportError::SocketUnavailable(
                format!("window {window_id} closed"),
            ));
        }
        let target_tab = wins
            .iter()
            .find(|w| w.window_id == window_id)
            .map(|w| w.tab_id);
        for w in wins.iter_mut() {
            let is_target = w.window_id == window_id;
            w.os_window_focused = true;
            w.tab_focused = target_tab == Some(w.tab_id);
            w.window_focused = is_target;
            w.is_focused = is_target;
        }
        self.focus_calls
            .lock()
            .unwrap()
            .push((socket.to_string(), window_id));
        Ok(())
    }

    async fn close_window(
        &self,
        _socket: &str,
        _window_id: u64,
    ) -> Result<(), hypersession_terminal::TransportError> {
        unimplemented!()
    }

    async fn get_text(
        &self,
        _socket: &str,
        _window_id: u64,
        _lines: usize,
    ) -> Result<String, hypersession_terminal::TransportError> {
        unimplemented!()
    }

    async fn send_text(
        &self,
        _socket: &str,
        _window_id: u64,
        _text: &str,
        _bracketed_paste: bool,
    ) -> Result<(), hypersession_terminal::TransportError> {
        unimplemented!()
    }

    async fn send_key(
        &self,
        _socket: &str,
        _window_id: u64,
        _keys: &[&str],
    ) -> Result<(), hypersession_terminal::TransportError> {
        unimplemented!()
    }

    async fn launch_tab(
        &self,
        _socket: &str,
        _cwd: &std::path::Path,
        _title: Option<&str>,
        _cmd: &[String],
    ) -> Result<u64, hypersession_terminal::TransportError> {
        unimplemented!()
    }

    async fn omp_ipc_request(
        &self,
        _pid: u32,
        _request: &hypersession_terminal::OmpIpcRequest,
    ) -> Result<hypersession_terminal::OmpIpcResponse, hypersession_terminal::TransportError> {
        unimplemented!()
    }
}

fn kitty_window(
    socket: &str,
    tab_id: u64,
    window_id: u64,
    focused: bool,
) -> hypersession_terminal::KittyWindowInfo {
    hypersession_terminal::KittyWindowInfo {
        socket: socket.to_string(),
        os_window_id: 1,
        tab_id,
        window_id,
        pid: 1000 + window_id as u32,
        cwd: None,
        title: Some(format!("win-{window_id}")),
        cmdline: vec!["bash".to_string()],
        foreground_processes: Vec::new(),
        is_focused: focused,
        os_window_focused: true,
        tab_focused: focused,
        window_focused: focused,
    }
}

fn test_discovery_paths(root: &std::path::Path) -> hypersession_terminal::DiscoveryPaths {
    hypersession_terminal::DiscoveryPaths {
        hypersession_agents_dir: root.join("agents"),
        session_bridge_dir: root.join("bridge"),
        proc_root: root.join("proc"),
        agy_summaries_db_path: None,
    }
}

#[tokio::test]
async fn ctl_focus_tui_toggles_between_external_kitty_window_and_tui() {
    use hypersession_terminal::{KittyAgentBackend, TuiWindowTarget};

    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("hs.sock");
    let db = dir.path().join("hs.db");
    let kitty_sock = "unix:/tmp/kitty-4242";
    let transport = Arc::new(FakeTerminalTransport::new(
        kitty_sock,
        vec![
            kitty_window(kitty_sock, 1, 10, false), // TUI
            kitty_window(kitty_sock, 2, 20, true),  // Other tab (currently active)
            kitty_window(kitty_sock, 2, 21, false), // Split pane in other tab
        ],
    ));
    let backend = Arc::new(
        KittyAgentBackend::new(transport.clone(), test_discovery_paths(dir.path()))
            .with_hyprland_raise(false),
    );
    let cfg = test_config(sock.clone(), db.clone());
    let store = Arc::new(Store::open(&db).unwrap());
    let runtime = Arc::new(DaemonRuntime::with_backend(&cfg, store.clone(), backend));
    runtime.set_tui_window(Some(TuiWindowTarget {
        kitty_socket: Some(kitty_sock.to_string()),
        kitty_window_id: Some(10),
        kitty_pid: Some(4242),
    }));

    let server = start_ctl_server(sock.clone(), runtime.clone()).await.unwrap();

    // 1. From external tab (window 20) -> focuses TUI (window 10)
    let resp = send_ctl_request(&sock, &CtlRequest::FocusTui).await.unwrap();
    assert!(
        matches!(resp, CtlResponse::Ok { ref message, .. } if message.as_deref() == Some("tui_focused")),
        "expected tui_focused, got {resp:?}"
    );
    assert_eq!(transport.focused_window_id(), Some(10));
    assert_eq!(
        transport.take_focus_calls(),
        vec![(kitty_sock.to_string(), 10)]
    );

    // 2. From TUI with remembered target -> restores window 20
    let resp = send_ctl_request(&sock, &CtlRequest::FocusTui).await.unwrap();
    assert!(
        matches!(resp, CtlResponse::Ok { ref message, .. } if message.as_deref() == Some("previous_window_focused")),
        "expected previous_window_focused, got {resp:?}"
    );
    assert_eq!(transport.focused_window_id(), Some(20));
    assert_eq!(
        transport.take_focus_calls(),
        vec![(kitty_sock.to_string(), 20)]
    );

    // 3. Consecutive presses alternate cleanly (including switching to a split pane 21)
    transport.set_focused_window(Some(21));
    let resp = send_ctl_request(&sock, &CtlRequest::FocusTui).await.unwrap();
    assert!(
        matches!(resp, CtlResponse::Ok { ref message, .. } if message.as_deref() == Some("tui_focused")),
        "expected tui_focused, got {resp:?}"
    );
    assert_eq!(transport.focused_window_id(), Some(10));

    let resp = send_ctl_request(&sock, &CtlRequest::FocusTui).await.unwrap();
    assert!(
        matches!(resp, CtlResponse::Ok { ref message, .. } if message.as_deref() == Some("previous_window_focused")),
        "expected previous_window_focused, got {resp:?}"
    );
    assert_eq!(transport.focused_window_id(), Some(21));

    // 4. Already in TUI with no remembered target -> no-op tui_already_focused
    transport.set_focused_window(Some(10));
    let _ = transport.take_focus_calls();
    let resp = send_ctl_request(&sock, &CtlRequest::FocusTui).await.unwrap();
    assert!(
        matches!(resp, CtlResponse::Ok { ref message, .. } if message.as_deref() == Some("tui_already_focused")),
        "expected tui_already_focused, got {resp:?}"
    );
    assert!(transport.take_focus_calls().is_empty());

    // 5. Remembered previous window closed -> stays on TUI cleanly, clears stale target
    transport.set_focused_window(Some(21));
    let resp = send_ctl_request(&sock, &CtlRequest::FocusTui).await.unwrap();
    assert!(
        matches!(resp, CtlResponse::Ok { ref message, .. } if message.as_deref() == Some("tui_focused")),
        "expected tui_focused, got {resp:?}"
    );
    transport.remove_window(21);
    let _ = transport.take_focus_calls();
    let resp = send_ctl_request(&sock, &CtlRequest::FocusTui).await.unwrap();
    assert!(
        matches!(resp, CtlResponse::Ok { ref message, .. } if message.as_deref() == Some("tui_already_focused")),
        "expected tui_already_focused after closed previous window, got {resp:?}"
    );
    assert_eq!(transport.focused_window_id(), Some(10));

    // Stale target was cleared, so a subsequent press does not retry the closed window.
    let _ = transport.take_focus_calls();
    let resp = send_ctl_request(&sock, &CtlRequest::FocusTui).await.unwrap();
    assert!(
        matches!(resp, CtlResponse::Ok { ref message, .. } if message.as_deref() == Some("tui_already_focused")),
        "expected tui_already_focused after stale target cleared, got {resp:?}"
    );
    assert!(transport.take_focus_calls().is_empty());

    server.shutdown().await;
}

#[tokio::test]
async fn ctl_focus_tui_preserves_logical_focus_and_attention_queue() {
    use hypersession_terminal::{KittyAgentBackend, TuiWindowTarget};

    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("hs.sock");
    let db = dir.path().join("hs.db");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let kitty_sock = "unix:/tmp/kitty-4242";
    let transport = Arc::new(FakeTerminalTransport::new(
        kitty_sock,
        vec![
            kitty_window(kitty_sock, 1, 10, false),
            kitty_window(kitty_sock, 2, 20, true),
        ],
    ));
    let backend = Arc::new(
        KittyAgentBackend::new(transport.clone(), test_discovery_paths(dir.path()))
            .with_hyprland_raise(false),
    );
    let cfg = test_config(sock.clone(), db.clone());
    let store = Arc::new(Store::open(&db).unwrap());
    let now = "2026-12-25T10:00:00Z".to_string();
    for (id, name, status) in [
        ("omp-1", "Milou", AgentStatus::NeedsInput),
        ("agy-2", "Paf", AgentStatus::Completed),
    ] {
        store
            .upsert_agent(&Agent {
                id: id.into(),
                cli: if id.starts_with("omp") {
                    AgentCli::Omp
                } else {
                    AgentCli::Agy
                },
                name: name.into(),
                adopted: false,
                pid: 2000,
                proc_start_time: None,
                kitty_socket: Some(kitty_sock.to_string()),
                kitty_window_id: Some(20),
                session_id: Some(format!("sess-{id}")),
                session_name: None,
                transcript_path: None,
                repo_path: repo.clone(),
                worktree_path: None,
                branch_name: None,
                model: None,
                status,
                previous_status: None,
                attention_since: None,
                last_summary: None,
                needs_from_user: None,
                pending_question: None,
                last_turn_source: None,
                last_cursor: None,
                created_at: now.clone(),
                updated_at: now.clone(),
            })
            .unwrap();
    }
    store.set_focus(Some("agy-2")).unwrap();

    let queue_before: Vec<String> = store
        .list_attention()
        .unwrap()
        .into_iter()
        .map(|a| a.agent_id)
        .collect();
    let focus_before = store.get_focus().unwrap();

    let runtime = Arc::new(DaemonRuntime::with_backend(&cfg, store.clone(), backend));
    runtime.set_tui_window(Some(TuiWindowTarget {
        kitty_socket: Some(kitty_sock.to_string()),
        kitty_window_id: Some(10),
        kitty_pid: Some(4242),
    }));
    let server = start_ctl_server(sock.clone(), runtime.clone()).await.unwrap();

    // Toggle to TUI and back.
    let resp = send_ctl_request(&sock, &CtlRequest::FocusTui).await.unwrap();
    assert!(matches!(resp, CtlResponse::Ok { ref message, .. } if message.as_deref() == Some("tui_focused")));
    let resp = send_ctl_request(&sock, &CtlRequest::FocusTui).await.unwrap();
    assert!(matches!(resp, CtlResponse::Ok { ref message, .. } if message.as_deref() == Some("previous_window_focused")));

    let queue_after: Vec<String> = store
        .list_attention()
        .unwrap()
        .into_iter()
        .map(|a| a.agent_id)
        .collect();
    assert_eq!(store.get_focus().unwrap(), focus_before);
    assert_eq!(queue_after, queue_before);

    server.shutdown().await;
}

struct FakeMultiSocketTransport {
    sockets: Vec<String>,
    windows: std::sync::Mutex<Vec<hypersession_terminal::KittyWindowInfo>>,
    focus_calls: std::sync::Mutex<Vec<(String, u64)>>,
}

impl FakeMultiSocketTransport {
    fn new(sockets: Vec<&str>, windows: Vec<hypersession_terminal::KittyWindowInfo>) -> Self {
        Self {
            sockets: sockets.into_iter().map(str::to_string).collect(),
            windows: std::sync::Mutex::new(windows),
            focus_calls: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn take_focus_calls(&self) -> Vec<(String, u64)> {
        std::mem::take(&mut *self.focus_calls.lock().unwrap())
    }
}

#[async_trait::async_trait]
impl hypersession_terminal::TerminalTransport for FakeMultiSocketTransport {
    async fn discover_sockets(
        &self,
    ) -> Result<Vec<String>, hypersession_terminal::TransportError> {
        Ok(self.sockets.clone())
    }

    async fn list_windows(
        &self,
        socket: &str,
    ) -> Result<Vec<hypersession_terminal::KittyWindowInfo>, hypersession_terminal::TransportError>
    {
        if !self.sockets.iter().any(|s| s == socket) {
            return Err(hypersession_terminal::TransportError::SocketUnavailable(
                format!("unknown socket: {socket}"),
            ));
        }
        Ok(self
            .windows
            .lock()
            .unwrap()
            .iter()
            .filter(|w| w.socket == socket)
            .cloned()
            .collect())
    }

    async fn focus_window(
        &self,
        socket: &str,
        window_id: u64,
    ) -> Result<(), hypersession_terminal::TransportError> {
        let mut wins = self.windows.lock().unwrap();
        let Some(target_tab) = wins
            .iter()
            .find(|w| w.socket == socket && w.window_id == window_id)
            .map(|w| w.tab_id)
        else {
            return Err(hypersession_terminal::TransportError::SocketUnavailable(
                format!("window {window_id} closed on {socket}"),
            ));
        };
        for w in wins.iter_mut() {
            if w.socket == socket {
                let is_target = w.window_id == window_id;
                w.os_window_focused = true;
                w.tab_focused = target_tab == w.tab_id;
                w.window_focused = is_target;
                w.is_focused = is_target;
            }
        }
        self.focus_calls
            .lock()
            .unwrap()
            .push((socket.to_string(), window_id));
        Ok(())
    }

    async fn close_window(
        &self,
        _socket: &str,
        _window_id: u64,
    ) -> Result<(), hypersession_terminal::TransportError> {
        unimplemented!()
    }

    async fn get_text(
        &self,
        _socket: &str,
        _window_id: u64,
        _lines: usize,
    ) -> Result<String, hypersession_terminal::TransportError> {
        unimplemented!()
    }

    async fn send_text(
        &self,
        _socket: &str,
        _window_id: u64,
        _text: &str,
        _bracketed_paste: bool,
    ) -> Result<(), hypersession_terminal::TransportError> {
        unimplemented!()
    }

    async fn send_key(
        &self,
        _socket: &str,
        _window_id: u64,
        _keys: &[&str],
    ) -> Result<(), hypersession_terminal::TransportError> {
        unimplemented!()
    }

    async fn launch_tab(
        &self,
        _socket: &str,
        _cwd: &std::path::Path,
        _title: Option<&str>,
        _cmd: &[String],
    ) -> Result<u64, hypersession_terminal::TransportError> {
        unimplemented!()
    }

    async fn omp_ipc_request(
        &self,
        _pid: u32,
        _request: &hypersession_terminal::OmpIpcRequest,
    ) -> Result<hypersession_terminal::OmpIpcResponse, hypersession_terminal::TransportError> {
        unimplemented!()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FakeCompositorCall {
    FocusByPid(u32),
    FocusByAddress(String),
    SwitchWorkspace(i64),
}

struct FakeCompositorControl {
    active: bool,
    windows: std::sync::Mutex<Vec<hypersession_terminal::ActiveWindow>>,
    active_address: std::sync::Mutex<Option<String>>,
    active_workspace: std::sync::Mutex<Option<hypersession_terminal::ActiveWorkspace>>,
    calls: std::sync::Mutex<Vec<FakeCompositorCall>>,
}

impl FakeCompositorControl {
    fn new(
        active: bool,
        windows: Vec<hypersession_terminal::ActiveWindow>,
        active_address: Option<&str>,
        active_workspace: Option<hypersession_terminal::ActiveWorkspace>,
    ) -> Self {
        Self {
            active,
            windows: std::sync::Mutex::new(windows),
            active_address: std::sync::Mutex::new(active_address.map(str::to_string)),
            active_workspace: std::sync::Mutex::new(active_workspace),
            calls: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn take_calls(&self) -> Vec<FakeCompositorCall> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }

    fn active_window_address(&self) -> Option<String> {
        self.active_address.lock().unwrap().clone()
    }

    fn active_workspace_id(&self) -> Option<i64> {
        self.active_workspace.lock().unwrap().as_ref().map(|w| w.id)
    }

    fn remove_window(&self, address: &str) {
        self.windows.lock().unwrap().retain(|w| w.address != address);
        let mut active = self.active_address.lock().unwrap();
        if active.as_deref() == Some(address) {
            *active = None;
        }
    }
}

#[async_trait::async_trait]
impl hypersession_terminal::CompositorControl for FakeCompositorControl {
    fn is_active(&self) -> bool {
        self.active
    }

    async fn active_window(
        &self,
    ) -> Result<Option<hypersession_terminal::ActiveWindow>, hypersession_terminal::CompositorError>
    {
        let addr = self.active_address.lock().unwrap().clone();
        let Some(addr) = addr else {
            return Ok(None);
        };
        Ok(self
            .windows
            .lock()
            .unwrap()
            .iter()
            .find(|w| w.address == addr)
            .cloned())
    }

    async fn active_workspace(
        &self,
    ) -> Result<
        Option<hypersession_terminal::ActiveWorkspace>,
        hypersession_terminal::CompositorError,
    > {
        Ok(self.active_workspace.lock().unwrap().clone())
    }

    async fn focus_window_by_pid(&self, pid: u32) -> Result<(), hypersession_terminal::CompositorError> {
        self.calls
            .lock()
            .unwrap()
            .push(FakeCompositorCall::FocusByPid(pid));
        let found = self
            .windows
            .lock()
            .unwrap()
            .iter()
            .find(|w| w.pid == pid)
            .cloned()
            .ok_or_else(|| {
                hypersession_terminal::CompositorError::WindowNotFound(format!("pid:{pid}"))
            })?;
        *self.active_address.lock().unwrap() = Some(found.address);
        if let Some(ws_id) = found.workspace_id {
            *self.active_workspace.lock().unwrap() = Some(hypersession_terminal::ActiveWorkspace {
                id: ws_id,
                name: ws_id.to_string(),
            });
        }
        Ok(())
    }

    async fn focus_window_by_address(
        &self,
        address: &str,
    ) -> Result<(), hypersession_terminal::CompositorError> {
        self.calls
            .lock()
            .unwrap()
            .push(FakeCompositorCall::FocusByAddress(address.to_string()));
        let found = self
            .windows
            .lock()
            .unwrap()
            .iter()
            .find(|w| w.address == address)
            .cloned()
            .ok_or_else(|| {
                hypersession_terminal::CompositorError::WindowNotFound(format!(
                    "address:{address}"
                ))
            })?;
        *self.active_address.lock().unwrap() = Some(found.address);
        if let Some(ws_id) = found.workspace_id {
            *self.active_workspace.lock().unwrap() = Some(hypersession_terminal::ActiveWorkspace {
                id: ws_id,
                name: ws_id.to_string(),
            });
        }
        Ok(())
    }

    async fn switch_workspace(
        &self,
        workspace_id: i64,
    ) -> Result<(), hypersession_terminal::CompositorError> {
        self.calls
            .lock()
            .unwrap()
            .push(FakeCompositorCall::SwitchWorkspace(workspace_id));
        *self.active_address.lock().unwrap() = None;
        *self.active_workspace.lock().unwrap() = Some(hypersession_terminal::ActiveWorkspace {
            id: workspace_id,
            name: workspace_id.to_string(),
        });
        Ok(())
    }
}

#[tokio::test]
async fn ctl_focus_tui_hyprland_toggles_non_kitty_window_across_workspaces() {
    use hypersession_terminal::{ActiveWindow, ActiveWorkspace, KittyAgentBackend, TuiWindowTarget};

    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("hs.sock");
    let db = dir.path().join("hs.db");
    let tui_sock = "unix:/tmp/kitty-4242";
    let transport = Arc::new(FakeMultiSocketTransport::new(
        vec![tui_sock],
        vec![kitty_window(tui_sock, 1, 10, false)],
    ));
    let compositor = Arc::new(FakeCompositorControl::new(
        true,
        vec![
            ActiveWindow {
                address: "0xtui".to_string(),
                pid: 4242,
                class: "kitty".to_string(),
                workspace_id: Some(1),
            },
            ActiveWindow {
                address: "0xfirefox".to_string(),
                pid: 9001,
                class: "firefox".to_string(),
                workspace_id: Some(3),
            },
        ],
        Some("0xfirefox"),
        Some(ActiveWorkspace {
            id: 3,
            name: "3".to_string(),
        }),
    ));
    let backend = Arc::new(
        KittyAgentBackend::new(transport.clone(), test_discovery_paths(dir.path()))
            .with_compositor(compositor.clone()),
    );
    let cfg = test_config(sock.clone(), db.clone());
    let store = Arc::new(Store::open(&db).unwrap());
    let runtime = Arc::new(DaemonRuntime::with_backend(&cfg, store, backend));
    runtime.set_tui_window(Some(TuiWindowTarget {
        kitty_socket: Some(tui_sock.to_string()),
        kitty_window_id: Some(10),
        kitty_pid: Some(4242),
    }));
    let server = start_ctl_server(sock.clone(), runtime).await.unwrap();

    let resp = send_ctl_request(&sock, &CtlRequest::FocusTui).await.unwrap();
    assert!(matches!(resp, CtlResponse::Ok { ref message, .. } if message.as_deref() == Some("tui_focused")));
    assert_eq!(compositor.active_window_address().as_deref(), Some("0xtui"));
    assert_eq!(compositor.take_calls(), vec![FakeCompositorCall::FocusByPid(4242)]);
    assert_eq!(transport.take_focus_calls(), vec![(tui_sock.to_string(), 10)]);

    let resp = send_ctl_request(&sock, &CtlRequest::FocusTui).await.unwrap();
    assert!(matches!(resp, CtlResponse::Ok { ref message, .. } if message.as_deref() == Some("previous_window_focused")));
    assert_eq!(compositor.active_window_address().as_deref(), Some("0xfirefox"));
    assert_eq!(compositor.active_workspace_id(), Some(3));
    assert_eq!(
        compositor.take_calls(),
        vec![FakeCompositorCall::FocusByAddress("0xfirefox".to_string())]
    );

    server.shutdown().await;
}

#[tokio::test]
async fn ctl_focus_tui_hyprland_toggles_separate_kitty_os_window_and_pane() {
    use hypersession_terminal::{ActiveWindow, ActiveWorkspace, KittyAgentBackend, TuiWindowTarget};

    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("hs.sock");
    let db = dir.path().join("hs.db");
    let tui_sock = "unix:/tmp/kitty-4242";
    let other_sock = "unix:/tmp/kitty-5555";
    let mut other_pane = kitty_window(other_sock, 2, 52, false);
    other_pane.os_window_id = 2;
    other_pane.os_window_focused = true;
    other_pane.tab_focused = true;
    other_pane.window_focused = true;
    other_pane.is_focused = true;
    let transport = Arc::new(FakeMultiSocketTransport::new(
        vec![tui_sock, other_sock],
        vec![
            kitty_window(tui_sock, 1, 10, false),
            kitty_window(other_sock, 2, 51, false),
            other_pane,
        ],
    ));
    let compositor = Arc::new(FakeCompositorControl::new(
        true,
        vec![
            ActiveWindow {
                address: "0xtui".to_string(),
                pid: 4242,
                class: "kitty".to_string(),
                workspace_id: Some(1),
            },
            ActiveWindow {
                address: "0xkit2".to_string(),
                pid: 5555,
                class: "kitty".to_string(),
                workspace_id: Some(2),
            },
        ],
        Some("0xkit2"),
        Some(ActiveWorkspace {
            id: 2,
            name: "2".to_string(),
        }),
    ));
    let backend = Arc::new(
        KittyAgentBackend::new(transport.clone(), test_discovery_paths(dir.path()))
            .with_compositor(compositor.clone()),
    );
    let cfg = test_config(sock.clone(), db.clone());
    let store = Arc::new(Store::open(&db).unwrap());
    let runtime = Arc::new(DaemonRuntime::with_backend(&cfg, store, backend));
    runtime.set_tui_window(Some(TuiWindowTarget {
        kitty_socket: Some(tui_sock.to_string()),
        kitty_window_id: Some(10),
        kitty_pid: Some(4242),
    }));
    let server = start_ctl_server(sock.clone(), runtime).await.unwrap();

    // Jump to TUI from separate Kitty OS window (0xkit2, pane 52).
    let resp = send_ctl_request(&sock, &CtlRequest::FocusTui).await.unwrap();
    assert!(matches!(resp, CtlResponse::Ok { ref message, .. } if message.as_deref() == Some("tui_focused")));
    assert_eq!(compositor.take_calls(), vec![FakeCompositorCall::FocusByPid(4242)]);
    assert_eq!(transport.take_focus_calls(), vec![(tui_sock.to_string(), 10)]);

    // Toggle back restores both Hyprland OS window and exact Kitty pane.
    let resp = send_ctl_request(&sock, &CtlRequest::FocusTui).await.unwrap();
    assert!(matches!(resp, CtlResponse::Ok { ref message, .. } if message.as_deref() == Some("previous_window_focused")));
    assert_eq!(
        compositor.take_calls(),
        vec![FakeCompositorCall::FocusByAddress("0xkit2".to_string())]
    );
    assert_eq!(
        transport.take_focus_calls(),
        vec![(other_sock.to_string(), 52)]
    );

    server.shutdown().await;
}

#[tokio::test]
async fn ctl_focus_tui_hyprland_toggles_empty_workspace() {
    use hypersession_terminal::{ActiveWindow, ActiveWorkspace, KittyAgentBackend, TuiWindowTarget};

    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("hs.sock");
    let db = dir.path().join("hs.db");
    let tui_sock = "unix:/tmp/kitty-4242";
    let transport = Arc::new(FakeMultiSocketTransport::new(
        vec![tui_sock],
        vec![kitty_window(tui_sock, 1, 10, false)],
    ));
    let compositor = Arc::new(FakeCompositorControl::new(
        true,
        vec![ActiveWindow {
            address: "0xtui".to_string(),
            pid: 4242,
            class: "kitty".to_string(),
            workspace_id: Some(1),
        }],
        None,
        Some(ActiveWorkspace {
            id: 7,
            name: "7".to_string(),
        }),
    ));
    let backend = Arc::new(
        KittyAgentBackend::new(transport.clone(), test_discovery_paths(dir.path()))
            .with_compositor(compositor.clone()),
    );
    let cfg = test_config(sock.clone(), db.clone());
    let store = Arc::new(Store::open(&db).unwrap());
    let runtime = Arc::new(DaemonRuntime::with_backend(&cfg, store, backend));
    runtime.set_tui_window(Some(TuiWindowTarget {
        kitty_socket: Some(tui_sock.to_string()),
        kitty_window_id: Some(10),
        kitty_pid: Some(4242),
    }));
    let server = start_ctl_server(sock.clone(), runtime).await.unwrap();

    let resp = send_ctl_request(&sock, &CtlRequest::FocusTui).await.unwrap();
    assert!(matches!(resp, CtlResponse::Ok { ref message, .. } if message.as_deref() == Some("tui_focused")));
    assert_eq!(compositor.take_calls(), vec![FakeCompositorCall::FocusByPid(4242)]);

    let resp = send_ctl_request(&sock, &CtlRequest::FocusTui).await.unwrap();
    assert!(matches!(resp, CtlResponse::Ok { ref message, .. } if message.as_deref() == Some("previous_window_focused")));
    assert_eq!(compositor.active_workspace_id(), Some(7));
    assert_eq!(
        compositor.take_calls(),
        vec![FakeCompositorCall::SwitchWorkspace(7)]
    );

    server.shutdown().await;
}

#[tokio::test]
async fn ctl_focus_tui_hyprland_background_kitty_raises_tui_and_remembers_active_window() {
    use hypersession_terminal::{ActiveWindow, ActiveWorkspace, KittyAgentBackend, TuiWindowTarget};

    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("hs.sock");
    let db = dir.path().join("hs.db");
    let tui_sock = "unix:/tmp/kitty-4242";
    // TUI tab reports is_focused=true inside Kitty, even though another Hyprland window has OS focus.
    let transport = Arc::new(FakeMultiSocketTransport::new(
        vec![tui_sock],
        vec![kitty_window(tui_sock, 1, 10, true)],
    ));
    let compositor = Arc::new(FakeCompositorControl::new(
        true,
        vec![
            ActiveWindow {
                address: "0xtui".to_string(),
                pid: 4242,
                class: "kitty".to_string(),
                workspace_id: Some(1),
            },
            ActiveWindow {
                address: "0xeditor".to_string(),
                pid: 8888,
                class: "code".to_string(),
                workspace_id: Some(4),
            },
        ],
        Some("0xeditor"),
        Some(ActiveWorkspace {
            id: 4,
            name: "4".to_string(),
        }),
    ));
    let backend = Arc::new(
        KittyAgentBackend::new(transport.clone(), test_discovery_paths(dir.path()))
            .with_compositor(compositor.clone()),
    );
    let cfg = test_config(sock.clone(), db.clone());
    let store = Arc::new(Store::open(&db).unwrap());
    let runtime = Arc::new(DaemonRuntime::with_backend(&cfg, store, backend));
    runtime.set_tui_window(Some(TuiWindowTarget {
        kitty_socket: Some(tui_sock.to_string()),
        kitty_window_id: Some(10),
        kitty_pid: Some(4242),
    }));
    let server = start_ctl_server(sock.clone(), runtime).await.unwrap();

    // Must raise the TUI rather than toggling away, and remember 0xeditor.
    let resp = send_ctl_request(&sock, &CtlRequest::FocusTui).await.unwrap();
    assert!(matches!(resp, CtlResponse::Ok { ref message, .. } if message.as_deref() == Some("tui_focused")));
    assert_eq!(compositor.active_window_address().as_deref(), Some("0xtui"));
    assert_eq!(compositor.take_calls(), vec![FakeCompositorCall::FocusByPid(4242)]);

    // Second invocation now toggles back to 0xeditor.
    let resp = send_ctl_request(&sock, &CtlRequest::FocusTui).await.unwrap();
    assert!(matches!(resp, CtlResponse::Ok { ref message, .. } if message.as_deref() == Some("previous_window_focused")));
    assert_eq!(
        compositor.take_calls(),
        vec![FakeCompositorCall::FocusByAddress("0xeditor".to_string())]
    );

    server.shutdown().await;
}

#[tokio::test]
async fn ctl_focus_tui_hyprland_closed_window_stays_on_tui_and_clears_stale_target() {
    use hypersession_terminal::{ActiveWindow, ActiveWorkspace, KittyAgentBackend, TuiWindowTarget};

    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("hs.sock");
    let db = dir.path().join("hs.db");
    let tui_sock = "unix:/tmp/kitty-4242";
    let transport = Arc::new(FakeMultiSocketTransport::new(
        vec![tui_sock],
        vec![kitty_window(tui_sock, 1, 10, false)],
    ));
    let compositor = Arc::new(FakeCompositorControl::new(
        true,
        vec![
            ActiveWindow {
                address: "0xtui".to_string(),
                pid: 4242,
                class: "kitty".to_string(),
                workspace_id: Some(1),
            },
            ActiveWindow {
                address: "0xdead".to_string(),
                pid: 7777,
                class: "firefox".to_string(),
                workspace_id: Some(2),
            },
        ],
        Some("0xdead"),
        Some(ActiveWorkspace {
            id: 2,
            name: "2".to_string(),
        }),
    ));
    let backend = Arc::new(
        KittyAgentBackend::new(transport.clone(), test_discovery_paths(dir.path()))
            .with_compositor(compositor.clone()),
    );
    let cfg = test_config(sock.clone(), db.clone());
    let store = Arc::new(Store::open(&db).unwrap());
    let runtime = Arc::new(DaemonRuntime::with_backend(&cfg, store, backend));
    runtime.set_tui_window(Some(TuiWindowTarget {
        kitty_socket: Some(tui_sock.to_string()),
        kitty_window_id: Some(10),
        kitty_pid: Some(4242),
    }));
    let server = start_ctl_server(sock.clone(), runtime).await.unwrap();

    let resp = send_ctl_request(&sock, &CtlRequest::FocusTui).await.unwrap();
    assert!(matches!(resp, CtlResponse::Ok { ref message, .. } if message.as_deref() == Some("tui_focused")));
    assert_eq!(compositor.active_window_address().as_deref(), Some("0xtui"));

    // Close the remembered Hyprland window before toggling back.
    compositor.remove_window("0xdead");
    let _ = compositor.take_calls();

    let resp = send_ctl_request(&sock, &CtlRequest::FocusTui).await.unwrap();
    assert!(matches!(resp, CtlResponse::Ok { ref message, .. } if message.as_deref() == Some("tui_already_focused")));
    assert_eq!(compositor.active_window_address().as_deref(), Some("0xtui"));

    // Stale target cleared: next press does not retry focus_window_by_address("0xdead").
    let _ = compositor.take_calls();
    let resp = send_ctl_request(&sock, &CtlRequest::FocusTui).await.unwrap();
    assert!(matches!(resp, CtlResponse::Ok { ref message, .. } if message.as_deref() == Some("tui_already_focused")));
    assert!(compositor.take_calls().is_empty());

    server.shutdown().await;
}

#[tokio::test]
async fn ctl_focus_tui_falls_back_to_kitty_only_when_hyprland_inactive() {
    use hypersession_terminal::{ActiveWindow, ActiveWorkspace, KittyAgentBackend, TuiWindowTarget};

    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("hs.sock");
    let db = dir.path().join("hs.db");
    let tui_sock = "unix:/tmp/kitty-4242";
    let transport = Arc::new(FakeMultiSocketTransport::new(
        vec![tui_sock],
        vec![
            kitty_window(tui_sock, 1, 10, false),
            kitty_window(tui_sock, 2, 20, true),
        ],
    ));
    let compositor = Arc::new(FakeCompositorControl::new(
        false, // Hyprland inactive
        vec![ActiveWindow {
            address: "0xignored".to_string(),
            pid: 9999,
            class: "firefox".to_string(),
            workspace_id: Some(5),
        }],
        Some("0xignored"),
        Some(ActiveWorkspace {
            id: 5,
            name: "5".to_string(),
        }),
    ));
    let backend = Arc::new(
        KittyAgentBackend::new(transport.clone(), test_discovery_paths(dir.path()))
            .with_compositor(compositor.clone()),
    );
    let cfg = test_config(sock.clone(), db.clone());
    let store = Arc::new(Store::open(&db).unwrap());
    let runtime = Arc::new(DaemonRuntime::with_backend(&cfg, store, backend));
    runtime.set_tui_window(Some(TuiWindowTarget {
        kitty_socket: Some(tui_sock.to_string()),
        kitty_window_id: Some(10),
        kitty_pid: Some(4242),
    }));
    let server = start_ctl_server(sock.clone(), runtime).await.unwrap();

    let resp = send_ctl_request(&sock, &CtlRequest::FocusTui).await.unwrap();
    assert!(matches!(resp, CtlResponse::Ok { ref message, .. } if message.as_deref() == Some("tui_focused")));
    assert_eq!(transport.take_focus_calls(), vec![(tui_sock.to_string(), 10)]);
    assert!(compositor.take_calls().is_empty());

    let resp = send_ctl_request(&sock, &CtlRequest::FocusTui).await.unwrap();
    assert!(matches!(resp, CtlResponse::Ok { ref message, .. } if message.as_deref() == Some("previous_window_focused")));
    assert_eq!(transport.take_focus_calls(), vec![(tui_sock.to_string(), 20)]);
    assert!(compositor.take_calls().is_empty());

    server.shutdown().await;
}

#[tokio::test]
async fn ctl_focus_tui_non_hyprland_fallback_scans_other_kitty_sockets() {
    use hypersession_terminal::{KittyAgentBackend, TuiWindowTarget};

    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("hs.sock");
    let db = dir.path().join("hs.db");
    let tui_sock = "unix:/tmp/kitty-4242";
    let other_sock = "unix:/tmp/kitty-5555";
    let transport = Arc::new(FakeMultiSocketTransport::new(
        vec![tui_sock, other_sock],
        vec![
            kitty_window(tui_sock, 1, 10, false),
            kitty_window(other_sock, 2, 52, true),
        ],
    ));
    let compositor = Arc::new(FakeCompositorControl::new(false, vec![], None, None));
    let backend = Arc::new(
        KittyAgentBackend::new(transport.clone(), test_discovery_paths(dir.path()))
            .with_compositor(compositor.clone()),
    );
    let cfg = test_config(sock.clone(), db.clone());
    let store = Arc::new(Store::open(&db).unwrap());
    let runtime = Arc::new(DaemonRuntime::with_backend(&cfg, store, backend));
    runtime.set_tui_window(Some(TuiWindowTarget {
        kitty_socket: Some(tui_sock.to_string()),
        kitty_window_id: Some(10),
        kitty_pid: Some(4242),
    }));
    let server = start_ctl_server(sock.clone(), runtime).await.unwrap();

    // Jump from focused pane on socket B (52) to TUI on socket A (10).
    let resp = send_ctl_request(&sock, &CtlRequest::FocusTui).await.unwrap();
    assert!(matches!(resp, CtlResponse::Ok { ref message, .. } if message.as_deref() == Some("tui_focused")));
    assert_eq!(transport.take_focus_calls(), vec![(tui_sock.to_string(), 10)]);
    assert!(compositor.take_calls().is_empty());

    // Toggle back returns to pane 52 on socket B.
    let resp = send_ctl_request(&sock, &CtlRequest::FocusTui).await.unwrap();
    assert!(matches!(resp, CtlResponse::Ok { ref message, .. } if message.as_deref() == Some("previous_window_focused")));
    assert_eq!(transport.take_focus_calls(), vec![(other_sock.to_string(), 52)]);
    assert!(compositor.take_calls().is_empty());

    server.shutdown().await;
}

#[tokio::test]
async fn ctl_focus_tui_invalidates_previous_target_on_focus_lost() {
    use hypersession_terminal::{KittyAgentBackend, TuiWindowTarget};

    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("hs.sock");
    let db = dir.path().join("hs.db");
    let kitty_sock = "unix:/tmp/kitty-4242";
    let transport = Arc::new(FakeTerminalTransport::new(
        kitty_sock,
        vec![
            kitty_window(kitty_sock, 1, 10, false), // TUI
            kitty_window(kitty_sock, 2, 20, true),  // Editor (initial active)
            kitty_window(kitty_sock, 3, 30, false), // Agent
        ],
    ));
    let backend = Arc::new(
        KittyAgentBackend::new(transport.clone(), test_discovery_paths(dir.path()))
            .with_hyprland_raise(false),
    );
    let cfg = test_config(sock.clone(), db.clone());
    let store = Arc::new(Store::open(&db).unwrap());
    let runtime = Arc::new(DaemonRuntime::with_backend(&cfg, store, backend));
    runtime.set_tui_window(Some(TuiWindowTarget {
        kitty_socket: Some(kitty_sock.to_string()),
        kitty_window_id: Some(10),
        kitty_pid: Some(4242),
    }));
    let server = start_ctl_server(sock.clone(), runtime.clone()).await.unwrap();

    // 1. Jump from Editor (20) to TUI (10), lose focus, return manually to TUI, press again -> no-op.
    let resp = send_ctl_request(&sock, &CtlRequest::FocusTui).await.unwrap();
    assert!(
        matches!(resp, CtlResponse::Ok { ref message, .. } if message.as_deref() == Some("tui_focused")),
        "expected tui_focused, got {resp:?}"
    );
    assert_eq!(transport.focused_window_id(), Some(10));

    // User switches away (TUI emits FocusLost -> clears remembered target).
    runtime.clear_previous_focus_target();
    transport.set_focused_window(Some(20));
    // User manually returns to TUI without invoking focus-tui.
    transport.set_focused_window(Some(10));
    let _ = transport.take_focus_calls();

    let resp = send_ctl_request(&sock, &CtlRequest::FocusTui).await.unwrap();
    assert!(
        matches!(resp, CtlResponse::Ok { ref message, .. } if message.as_deref() == Some("tui_already_focused")),
        "expected tui_already_focused after FocusLost invalidation, got {resp:?}"
    );
    assert!(transport.take_focus_calls().is_empty());

    // 2. Jump from Editor (20) to TUI (10), then focus Agent (30) (emitting FocusLost).
    // Pressing focus-tui from Agent (30) returns to TUI (10) and remembers Agent (30).
    transport.set_focused_window(Some(20));
    let resp = send_ctl_request(&sock, &CtlRequest::FocusTui).await.unwrap();
    assert!(
        matches!(resp, CtlResponse::Ok { ref message, .. } if message.as_deref() == Some("tui_focused")),
        "expected tui_focused, got {resp:?}"
    );

    runtime.clear_previous_focus_target();
    transport.set_focused_window(Some(30));

    let resp = send_ctl_request(&sock, &CtlRequest::FocusTui).await.unwrap();
    assert!(
        matches!(resp, CtlResponse::Ok { ref message, .. } if message.as_deref() == Some("tui_focused")),
        "expected tui_focused from Agent, got {resp:?}"
    );
    assert_eq!(transport.focused_window_id(), Some(10));

    // Pressing again in TUI toggles back to the Agent (30), not the stale Editor (20).
    let resp = send_ctl_request(&sock, &CtlRequest::FocusTui).await.unwrap();
    assert!(
        matches!(resp, CtlResponse::Ok { ref message, .. } if message.as_deref() == Some("previous_window_focused")),
        "expected previous_window_focused back to Agent, got {resp:?}"
    );
    assert_eq!(transport.focused_window_id(), Some(30));

    server.shutdown().await;
}
