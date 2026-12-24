use std::sync::Arc;

use hypersession_core::{
    AppConfig, CtlRequest, CtlResponse, Store, TurnSource, VoiceProvider, VoiceState, WorkerCli,
    WorkerEvent,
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
async fn ctl_server_handles_all_actions_and_worker_event_roundtrip() {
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

    // WorkerEvent placeholder accept/ack
    let ev_resp = send_ctl_request(
        &sock,
        &CtlRequest::WorkerEvent {
            event: WorkerEvent::TurnStarted {
                cli: WorkerCli::Omp,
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
