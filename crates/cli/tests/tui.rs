use std::path::PathBuf;
use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use hypersession_cli::tui::{handle_key_event, render_snapshot, KeyAction};
use hypersession_core::{
    AppConfig, AttentionItem, AttentionReason, CtlRequest, OrchestratorMessage, OrchestratorRole,
    Store, TurnSource, VoiceProvider, Worker, WorkerCli, WorkerStatus,
};
use hypersession_daemon::DaemonRuntime;
use ratatui::Terminal;
use ratatui::backend::TestBackend;

fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
    let buf = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

#[test]
fn tui_renders_all_panes_and_handles_m_p_q_ctrl_c() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("tui.db");
    let sock = dir.path().join("tui.sock");
    let mut env = std::collections::HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    env.insert("VOICE_PROVIDER".into(), "elevenlabs".into());
    let cfg = AppConfig::from_map(&env).unwrap();

    let store = Arc::new(Store::open(&db).unwrap());
    store
        .upsert_worker(&Worker {
            id: "w-auth".into(),
            cli: WorkerCli::Omp,
            name: "auth-fix".into(),
            adopted: true,
            pid: 4100,
            proc_start_time: Some(12345),
            kitty_socket: None,
            kitty_window_id: None,
            session_id: None,
            transcript_path: None,
            repo_path: PathBuf::from("/tmp/repo"),
            worktree_path: None,
            branch_name: Some("feat/auth".into()),
            model: None,
            status: WorkerStatus::Running,
            last_summary: Some("Updating JWT middleware".into()),
            needs_from_user: None,
            pending_question: None,
            last_turn_source: Some(TurnSource::Voice),
            last_cursor: None,
            created_at: "2026-12-24T00:00:00Z".into(),
            updated_at: "2026-12-24T00:00:00Z".into(),
        })
        .unwrap();
    store.set_focus(Some("w-auth")).unwrap();
    store
        .upsert_attention(&AttentionItem {
            id: "a1".into(),
            worker_id: "w-auth".into(),
            worker_name: "auth-fix".into(),
            reason: AttentionReason::NeedsInput,
            summary: "Rotate refresh tokens?".into(),
            needs_from_user: Some("Yes or no".into()),
            created_at: "2026-12-24T00:00:01Z".into(),
            updated_at: "2026-12-24T00:00:01Z".into(),
        })
        .unwrap();
    store
        .append_orchestrator_message(&OrchestratorMessage {
            id: "m1".into(),
            role: OrchestratorRole::Assistant,
            text: "Focus on auth-fix.".into(),
            tool_name: None,
            tool_ok: None,
            provider: Some(VoiceProvider::Elevenlabs),
            created_at: "2026-12-24T00:00:02Z".into(),
            updated_at: "2026-12-24T00:00:02Z".into(),
        })
        .unwrap();

    let runtime = Arc::new(DaemonRuntime::new(&cfg, store));

    let backend = TestBackend::new(100, 30);
    let mut terminal = Terminal::new(backend).unwrap();

    terminal
        .draw(|frame| render_snapshot(frame, &runtime.snapshot()))
        .unwrap();
    let rendered = buffer_text(&terminal);

    // Top status bar indicators
    assert!(rendered.contains("STANDBY"), "missing voice state:\n{rendered}");
    assert!(rendered.contains("elevenlabs"), "missing provider:\n{rendered}");
    assert!(rendered.contains("MIC:ON"), "missing mic indicator:\n{rendered}");
    assert!(rendered.contains("PTT:OFF"), "missing ptt indicator:\n{rendered}");
    assert!(rendered.contains("AEC:ON"), "missing aec indicator:\n{rendered}");
    assert!(rendered.contains("W:1"), "missing worker count:\n{rendered}");
    assert!(rendered.contains("Q:1"), "missing attention count:\n{rendered}");

    // Panes & content
    assert!(rendered.contains("Workers"), "missing Workers pane");
    assert!(rendered.contains("auth-fix"), "missing worker row");
    assert!(rendered.contains("Attention Queue"), "missing Attention Queue pane");
    assert!(
        rendered.contains("Rotate refresh") && rendered.contains("tokens?"),
        "missing attention summary:\n{rendered}"
    );
    assert!(rendered.contains("Orchestrator"), "missing Orchestrator pane");
    assert!(rendered.contains("Focus on auth-fix."), "missing orchestrator log message");

    // Key 'm' toggles mute
    let action = handle_key_event(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE));
    assert_eq!(action, KeyAction::Ctl(CtlRequest::ToggleMute));
    if let KeyAction::Ctl(req) = action {
        runtime.handle_request(req);
    }
    terminal
        .draw(|frame| render_snapshot(frame, &runtime.snapshot()))
        .unwrap();
    assert!(buffer_text(&terminal).contains("MIC:MUTE"));

    // Key 'p' switches provider
    let action = handle_key_event(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE));
    assert_eq!(
        action,
        KeyAction::Ctl(CtlRequest::SwitchProvider { provider: None })
    );
    if let KeyAction::Ctl(req) = action {
        runtime.handle_request(req);
    }
    terminal
        .draw(|frame| render_snapshot(frame, &runtime.snapshot()))
        .unwrap();
    assert!(buffer_text(&terminal).contains("openai"));

    // Key 'q' and Ctrl+C quit cleanly
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)),
        KeyAction::Quit
    );
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        KeyAction::Quit
    );
}
