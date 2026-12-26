use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use hypersession_core::{AppConfig, Store};
use hypersession_daemon::DaemonRuntime;
use hypersession_terminal::test_support::FakeAgentBackend;

fn init_real_repo(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "test@example.com"][..],
        &["config", "user.name", "Test User"][..],
    ] {
        let out = Command::new("git").args(args).current_dir(dir).output().unwrap();
        assert!(out.status.success(), "git {:?} failed", args);
    }
    std::fs::write(dir.join("README.md"), "# test\n").unwrap();
    for args in [&["add", "README.md"][..], &["commit", "-m", "init"][..]] {
        let out = Command::new("git").args(args).current_dir(dir).output().unwrap();
        assert!(out.status.success(), "git {:?} failed", args);
    }
}

#[test]
fn runtime_reads_project_roots_live_from_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let root_a = dir.path().join("root-a");
    let root_b = dir.path().join("root-b");
    init_real_repo(&root_a.join("alpha"));
    init_real_repo(&root_b.join("beta"));

    let db = dir.path().join("settings.db");
    let sock = dir.path().join("daemon.sock");
    let mut env = HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    env.insert(
        "PROJECT_ROOTS".into(),
        root_a.to_string_lossy().into_owned(),
    );
    let mut cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open(&db).unwrap());
    store.save_settings(&cfg).unwrap();

    let runtime = DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        Arc::new(FakeAgentBackend::default()),
    );

    let initial = runtime.list_projects(None).unwrap();
    assert_eq!(initial.len(), 1);
    assert_eq!(initial[0].name, "alpha");

    // Update project_roots in SQLite without restarting DaemonRuntime.
    cfg.project_roots = vec![root_b.clone()];
    store.save_settings(&cfg).unwrap();

    let updated = runtime.list_projects(None).unwrap();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].name, "beta");

    // Clearing project_roots in SQLite immediately returns empty list.
    cfg.project_roots = Vec::new();
    store.save_settings(&cfg).unwrap();

    let cleared = runtime.list_projects(None).unwrap();
    assert!(cleared.is_empty());
}

#[tokio::test]
async fn runtime_apply_settings_config_updates_summarizer_live_and_notifies() {
    use hypersession_core::{AttentionReason, SummaryInput, TranscriptExcerpt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(tokio::sync::Mutex::new(None::<String>));
    let captured_clone = captured.clone();
    let body = serde_json::json!({
        "choices": [{
            "message": {
                "content": serde_json::json!({
                    "status": "completed",
                    "summary": "Live daemon refresh.",
                    "needs_from_user": null
                }).to_string()
            }
        }]
    })
    .to_string();

    let server = tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                match stream.read(&mut tmp).await {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&tmp[..n]);
                        let s = String::from_utf8_lossy(&buf);
                        if let Some(header_end) = s.find("\r\n\r\n") {
                            let content_len = s[..header_end]
                                .lines()
                                .find_map(|line| {
                                    let (k, v) = line.split_once(':')?;
                                    if k.eq_ignore_ascii_case("content-length") {
                                        v.trim().parse::<usize>().ok()
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(0);
                            if buf.len() >= header_end + 4 + content_len {
                                break;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            *captured_clone.lock().await = Some(String::from_utf8_lossy(&buf).into_owned());
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("settings.db");
    let sock = dir.path().join("daemon.sock");
    let mut cfg = AppConfig::defaults(db.clone(), sock);
    let store = Arc::new(Store::open(&db).unwrap());
    let runtime = DaemonRuntime::with_backend(
        &cfg,
        store,
        Arc::new(FakeAgentBackend::default()),
    );
    let rev_rx = runtime.subscribe();

    cfg.summarizer_api_url = format!("http://{addr}/v1/chat/completions");
    cfg.summarizer_api_key = Some("sk-live-daemon".into());
    cfg.summarizer_model = "gemini-live-test".into();
    runtime.apply_settings_config(&cfg);

    assert!(rev_rx.has_changed().unwrap());

    let res = runtime
        .summarizer()
        .summarize(&SummaryInput {
            agent_name: "Api".into(),
            reason: AttentionReason::Completed,
            pending_question_text: None,
            error_message: None,
            transcript: vec![TranscriptExcerpt {
                role: "assistant".into(),
                text: "Done.".into(),
            }],
        })
        .await;
    server.await.unwrap();

    assert!(!res.used_fallback);
    assert_eq!(res.summary, "Live daemon refresh.");
    let raw_req = captured.lock().await.clone().expect("request captured");
    assert!(raw_req.to_ascii_lowercase().contains("authorization: bearer sk-live-daemon"));
    assert!(raw_req.contains("\"model\":\"gemini-live-test\""));
}

#[test]
fn runtime_tracks_and_updates_prompt_clarification_mode_live() {
    use hypersession_core::PromptClarificationMode;

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("settings.db");
    let sock = dir.path().join("daemon.sock");
    let mut cfg = AppConfig::defaults(db.clone(), sock);
    let store = Arc::new(Store::open(&db).unwrap());
    let runtime = DaemonRuntime::with_backend(&cfg, store, Arc::new(FakeAgentBackend::default()));
    let rev_rx = runtime.subscribe();

    assert_eq!(
        runtime.prompt_clarification_mode(),
        PromptClarificationMode::Live
    );

    cfg.prompt_clarification_mode = PromptClarificationMode::Supervisor;
    runtime.apply_settings_config(&cfg);
    assert_eq!(
        runtime.prompt_clarification_mode(),
        PromptClarificationMode::Supervisor
    );
    assert!(rev_rx.has_changed().unwrap());

    runtime.set_prompt_clarification_mode(PromptClarificationMode::Live);
    assert_eq!(
        runtime.prompt_clarification_mode(),
        PromptClarificationMode::Live
    );
}

#[tokio::test]
async fn runtime_status_exposes_live_summarizer_state_and_notifies() {
    use hypersession_core::{
        PromptDialogueRole, PromptDialogueTurn, PromptRefinementInput, PromptRefinementMode,
        SummarizerState,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let body = serde_json::json!({
        "choices": [{
            "message": { "content": "Clean prompt." }
        }]
    })
    .to_string();

    let server = tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                match stream.read(&mut tmp).await {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&tmp[..n]);
                        let s = String::from_utf8_lossy(&buf);
                        if let Some(header_end) = s.find("\r\n\r\n") {
                            let content_len = s[..header_end]
                                .lines()
                                .find_map(|line| {
                                    let (k, v) = line.split_once(':')?;
                                    if k.eq_ignore_ascii_case("content-length") {
                                        v.trim().parse::<usize>().ok()
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(0);
                            if buf.len() >= header_end + 4 + content_len {
                                break;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            let _ = accepted_tx.send(());
            let _ = release_rx.await;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("settings.db");
    let sock = dir.path().join("daemon.sock");
    let mut cfg = AppConfig::defaults(db.clone(), sock);
    let store = Arc::new(Store::open(&db).unwrap());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store,
        Arc::new(FakeAgentBackend::default()),
    ));
    let mut rev_rx = runtime.subscribe();

    assert_eq!(runtime.status().summarizer_state, SummarizerState::Down);

    cfg.summarizer_api_url = format!("http://{addr}/v1/chat/completions");
    cfg.summarizer_api_key = Some("sk-live-state".into());
    runtime.apply_settings_config(&cfg);
    assert_eq!(runtime.status().summarizer_state, SummarizerState::Up);
    assert!(rev_rx.has_changed().unwrap());
    let _ = rev_rx.borrow_and_update();

    let rt_clone = runtime.clone();
    let task = tokio::spawn(async move {
        rt_clone
            .summarizer()
            .refine_prompt(&PromptRefinementInput {
                mode: PromptRefinementMode::Dispatch,
                dialogue: vec![PromptDialogueTurn {
                    role: PromptDialogueRole::User,
                    text: "Run tests.".into(),
                }],
            })
            .await
    });

    accepted_rx.await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), rev_rx.changed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(runtime.status().summarizer_state, SummarizerState::Working);

    let _ = release_tx.send(());
    assert_eq!(task.await.unwrap(), "Clean prompt.");
    server.await.unwrap();

    tokio::time::timeout(std::time::Duration::from_secs(2), rev_rx.changed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(runtime.status().summarizer_state, SummarizerState::Up);
}
