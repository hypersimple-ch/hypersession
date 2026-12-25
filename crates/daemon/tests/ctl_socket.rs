use std::sync::Arc;

use hypersession_core::{
    AppConfig, CtlRequest, CtlResponse, Store, TurnSource, VoiceProvider, VoiceState, AgentCli,
    AgentEvent,
};
use hypersession_daemon::{DaemonError, DaemonRuntime, send_ctl_request, start_ctl_server};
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
