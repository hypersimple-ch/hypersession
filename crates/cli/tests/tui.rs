use std::path::PathBuf;
use std::sync::Arc;

use std::path::Path;
use std::sync::Mutex;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use hypersession_cli::tui::{
    KeyAction, SpawnForm, SpawnKeyOutcome, TuiState, handle_key_event, handle_spawn_key_event,
    render_snapshot, render_snapshot_with_state,
};
use hypersession_core::{
    AppConfig, AttentionItem, AttentionReason, CtlRequest, OrchestratorMessage, OrchestratorRole,
    Store, TurnSource, VoiceProvider, Worker, WorkerCli, WorkerStatus,
};
use hypersession_daemon::DaemonRuntime;
use hypersession_terminal::{
    DiscoveryPaths, KittyWindowInfo, OmpIpcRequest, OmpIpcResponse, TerminalTransport,
    TransportError,
};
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

#[test]
fn tui_supports_quick_spawn_modal_ack_space_ptt_and_voice_toggle() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("tui2.db");
    let sock = dir.path().join("tui2.sock");
    let mut env = std::collections::HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open(&db).unwrap());
    store
        .upsert_attention(&AttentionItem {
            id: "att-1".into(),
            worker_id: "w-1".into(),
            worker_name: "api".into(),
            reason: AttentionReason::NeedsInput,
            summary: "Deploy now?".into(),
            needs_from_user: Some("Yes/no".into()),
            created_at: "2026-12-24T00:00:00Z".into(),
            updated_at: "2026-12-24T00:00:00Z".into(),
        })
        .unwrap();
    let runtime = Arc::new(DaemonRuntime::new(&cfg, store.clone()));
    let mut rev_rx = runtime.subscribe();
    let mut state = TuiState::default();

    let backend = TestBackend::new(100, 30);
    let mut terminal = Terminal::new(backend).unwrap();

    // 'v' toggles voice OFF / STANDBY
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE)),
        KeyAction::Ctl(CtlRequest::ToggleVoice)
    );
    runtime.handle_request(CtlRequest::ToggleVoice);
    terminal
        .draw(|frame| render_snapshot_with_state(frame, &runtime.snapshot(), &state))
        .unwrap();
    assert!(buffer_text(&terminal).contains("OFF"));
    runtime.handle_request(CtlRequest::ToggleVoice);
    assert!(runtime.status().voice_enabled);

    // Space PTT while muted
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)),
        KeyAction::PttSpace
    );
    runtime.handle_request(CtlRequest::Mute);
    runtime.handle_request(CtlRequest::PttToggle);
    terminal
        .draw(|frame| render_snapshot_with_state(frame, &runtime.snapshot(), &state))
        .unwrap();
    let txt = buffer_text(&terminal);
    assert!(txt.contains("MIC:MUTE") && txt.contains("PTT:ON"), "{txt}");

    // 'a' acknowledges Attention Queue item and notifies subscribers
    let _ = rev_rx.borrow_and_update();
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)),
        KeyAction::AcknowledgeAttention
    );
    let wid = runtime.snapshot().attention[0].worker_id.clone();
    assert!(runtime.acknowledge_attention(&wid).unwrap());
    assert!(store.list_attention().unwrap().is_empty());
    assert!(rev_rx.has_changed().unwrap());

    // 'n' opens quick-spawn prompt modal; typing + Tab + Space toggles CLI + Enter submits / Esc cancels
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE)),
        KeyAction::OpenSpawnPrompt
    );
    let mut form = SpawnForm::default();
    for ch in ['a', 'p', 'i'] {
        assert_eq!(
            handle_spawn_key_event(&mut form, KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)),
            SpawnKeyOutcome::Continue
        );
    }
    assert_eq!(
        handle_spawn_key_event(&mut form, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)),
        SpawnKeyOutcome::Continue
    );
    assert_eq!(
        handle_spawn_key_event(&mut form, KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)),
        SpawnKeyOutcome::Continue
    );
    assert_eq!(form.cli, WorkerCli::Agy);
    assert_eq!(
        handle_spawn_key_event(&mut form, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)),
        SpawnKeyOutcome::Continue
    );
    for ch in ['f', 'i', 'x'] {
        handle_spawn_key_event(&mut form, KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }

    state.spawn_form = Some(form.clone());
    terminal
        .draw(|frame| render_snapshot_with_state(frame, &runtime.snapshot(), &state))
        .unwrap();
    let modal_text = buffer_text(&terminal);
    assert!(modal_text.contains("Quick Spawn Worker"), "{modal_text}");
    assert!(modal_text.contains("api"), "{modal_text}");
    assert!(modal_text.contains("agy"), "{modal_text}");
    assert!(modal_text.contains("fix"), "{modal_text}");

    let submitted = handle_spawn_key_event(&mut form, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(submitted, SpawnKeyOutcome::Submit(form.clone()));

    let cancelled = handle_spawn_key_event(&mut form, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(cancelled, SpawnKeyOutcome::Cancel);
}

#[test]
fn tui_orchestrator_log_defaults_to_bottom_and_scrolls_with_keys() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("tui_scroll.db");
    let sock = dir.path().join("tui_scroll.sock");
    let mut env = std::collections::HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open(&db).unwrap());
    for i in 1..=20 {
        store
            .append_orchestrator_message(&OrchestratorMessage {
                id: format!("m-{i}"),
                role: OrchestratorRole::Assistant,
                text: format!("LOG_LINE_{i:02}"),
                tool_name: None,
                tool_ok: None,
                provider: Some(VoiceProvider::Elevenlabs),
                created_at: format!("2026-12-24T00:00:{i:02}Z"),
                updated_at: format!("2026-12-24T00:00:{i:02}Z"),
            })
            .unwrap();
    }
    let runtime = Arc::new(DaemonRuntime::new(&cfg, store));
    let mut state = TuiState::default();
    let backend = TestBackend::new(100, 30);
    let mut terminal = Terminal::new(backend).unwrap();

    // Defaults to newest entries at the bottom (auto-follow).
    terminal
        .draw(|frame| render_snapshot_with_state(frame, &runtime.snapshot(), &state))
        .unwrap();
    let bottom = buffer_text(&terminal);
    assert!(
        bottom.contains("LOG_LINE_20"),
        "expected newest line at bottom:\n{bottom}"
    );
    assert!(
        !bottom.contains("LOG_LINE_01"),
        "expected oldest line scrolled out at bottom:\n{bottom}"
    );

    // PageUp / '[' scrolls up to reveal earlier messages.
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE)),
        KeyAction::ScrollLogUp
    );
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Char('['), KeyModifiers::NONE)),
        KeyAction::ScrollLogUp
    );
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE)),
        KeyAction::ScrollLogDown
    );
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Char(']'), KeyModifiers::NONE)),
        KeyAction::ScrollLogDown
    );

    for _ in 0..10 {
        state.scroll_log_up(20, 6);
    }
    terminal
        .draw(|frame| render_snapshot_with_state(frame, &runtime.snapshot(), &state))
        .unwrap();
    let top = buffer_text(&terminal);
    assert!(
        top.contains("LOG_LINE_01"),
        "expected earliest line after scrolling up:\n{top}"
    );
    assert!(
        !top.contains("LOG_LINE_20"),
        "expected newest line out of view when scrolled to top:\n{top}"
    );

    // Scrolling back down returns to bottom follow mode.
    for _ in 0..10 {
        state.scroll_log_down(20, 6);
    }
    terminal
        .draw(|frame| render_snapshot_with_state(frame, &runtime.snapshot(), &state))
        .unwrap();
    let bottom_again = buffer_text(&terminal);
    assert!(
        bottom_again.contains("LOG_LINE_20"),
        "expected newest line after scrolling back down:\n{bottom_again}"
    );
}

struct RecordingTransport {
    focused: Mutex<Vec<(String, u64)>>,
}

#[async_trait::async_trait]
impl TerminalTransport for RecordingTransport {
    async fn discover_sockets(&self) -> Result<Vec<String>, TransportError> {
        Ok(Vec::new())
    }
    async fn list_windows(&self, _socket: &str) -> Result<Vec<KittyWindowInfo>, TransportError> {
        Ok(Vec::new())
    }
    async fn focus_window(&self, socket: &str, window_id: u64) -> Result<(), TransportError> {
        self.focused
            .lock()
            .unwrap()
            .push((socket.to_string(), window_id));
        Ok(())
    }
    async fn get_text(
        &self,
        _socket: &str,
        _window_id: u64,
        _lines: usize,
    ) -> Result<String, TransportError> {
        Ok(String::new())
    }
    async fn send_text(
        &self,
        _socket: &str,
        _window_id: u64,
        _text: &str,
        _bracketed_paste: bool,
    ) -> Result<(), TransportError> {
        Ok(())
    }
    async fn send_key(
        &self,
        _socket: &str,
        _window_id: u64,
        _keys: &[&str],
    ) -> Result<(), TransportError> {
        Ok(())
    }
    async fn launch_tab(
        &self,
        _socket: &str,
        _cwd: &Path,
        _title: Option<&str>,
        _cmd: &[String],
    ) -> Result<u64, TransportError> {
        Ok(0)
    }
    async fn omp_ipc_request(
        &self,
        _pid: u32,
        _request: &OmpIpcRequest,
    ) -> Result<OmpIpcResponse, TransportError> {
        Ok(OmpIpcResponse {
            ok: true,
            message: None,
            models: None,
            error: None,
        })
    }
}

#[tokio::test]
async fn tui_workers_pane_selection_and_enter_switches_focus_and_clears_attention() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("tui_focus.db");
    let sock = dir.path().join("tui_focus.sock");
    let mut env = std::collections::HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open(&db).unwrap());

    for (id, cli, name, pid, wid, branch, summary, ts) in [
        (
            "w-1",
            WorkerCli::Omp,
            "api-refactor",
            1001,
            11,
            "feat/api",
            "Split router handlers",
            "2026-12-24T00:00:01Z",
        ),
        (
            "w-2",
            WorkerCli::Agy,
            "ui-polish",
            1002,
            22,
            "fix/theme",
            "Fix contrast tokens",
            "2026-12-24T00:00:02Z",
        ),
    ] {
        store
            .upsert_worker(&Worker {
                id: id.into(),
                cli,
                name: name.into(),
                adopted: true,
                pid,
                proc_start_time: Some(123),
                kitty_socket: Some("unix:/tmp/kitty-test".into()),
                kitty_window_id: Some(wid),
                session_id: None,
                transcript_path: None,
                repo_path: PathBuf::from("/tmp/repo"),
                worktree_path: None,
                branch_name: Some(branch.into()),
                model: None,
                status: WorkerStatus::Running,
                last_summary: Some(summary.into()),
                needs_from_user: None,
                pending_question: None,
                last_turn_source: None,
                last_cursor: None,
                created_at: ts.into(),
                updated_at: ts.into(),
            })
            .unwrap();
    }
    store.set_focus(Some("w-1")).unwrap();
    store
        .upsert_attention(&AttentionItem {
            id: "a-2".into(),
            worker_id: "w-2".into(),
            worker_name: "ui-polish".into(),
            reason: AttentionReason::Completed,
            summary: "Done polishing".into(),
            needs_from_user: None,
            created_at: "2026-12-24T00:00:03Z".into(),
            updated_at: "2026-12-24T00:00:03Z".into(),
        })
        .unwrap();

    let transport = Arc::new(RecordingTransport {
        focused: Mutex::new(Vec::new()),
    });
    let runtime = Arc::new(DaemonRuntime::with_transport(
        &cfg,
        store.clone(),
        transport.clone(),
        DiscoveryPaths {
            hypersession_workers_dir: dir.path().join("none-hs"),
            session_bridge_dir: dir.path().join("none-sb"),
            proc_root: dir.path().join("none-proc"),
        },
    ));

    let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
    let mut state = TuiState::default();

    let snap = runtime.snapshot();
    terminal
        .draw(|frame| render_snapshot_with_state(frame, &snap, &state))
        .unwrap();
    let initial = buffer_text(&terminal);
    assert!(initial.contains("[omp] api-refactor (running) [feat/api]"));
    assert!(initial.contains("[agy] ui-polish (running) [fix/theme]"));
    assert!(initial.contains("* [omp] api-refactor"));

    // Move selection down with 'j' (and verify arrow keys map too).
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
        KeyAction::SelectNextWorker
    );
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)),
        KeyAction::SelectPrevWorker
    );
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE)),
        KeyAction::SelectPrevWorker
    );
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE)),
        KeyAction::SelectNextWorker
    );
    state.move_down(snap.workers.len());
    assert_eq!(state.selected_worker_id(&snap), Some("w-2"));

    // Press Enter -> triggers switch_focus to w-2, clears attention, calls Kitty focus-window.
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        KeyAction::FocusSelectedWorker
    );
    let target = state.selected_worker_id(&snap).unwrap();
    runtime.switch_focus(target).await.unwrap();

    assert_eq!(store.get_focus().unwrap().as_deref(), Some("w-2"));
    assert!(store.list_attention().unwrap().is_empty());
    assert_eq!(
        *transport.focused.lock().unwrap(),
        vec![("unix:/tmp/kitty-test".to_string(), 22)]
    );

    let after = runtime.snapshot();
    terminal
        .draw(|frame| render_snapshot_with_state(frame, &after, &state))
        .unwrap();
    let rendered_after = buffer_text(&terminal);
    assert!(rendered_after.contains("* [agy] ui-polish"));
    assert!(rendered_after.contains("Queue empty"));
}

#[test]
fn tui_renders_live_streaming_user_and_assistant_messages_until_finalized() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("tui_stream.db");
    let sock = dir.path().join("tui_stream.sock");
    let mut env = std::collections::HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open(&db).unwrap());
    let runtime = Arc::new(DaemonRuntime::new(&cfg, store.clone()));
    let mut rev_rx = runtime.subscribe();

    let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();

    // 1. User starts speaking -> placeholder ellipsis + STREAMING badge
    let _ = rev_rx.borrow_and_update();
    runtime.begin_streaming_message(OrchestratorRole::User, None);
    assert!(rev_rx.has_changed().unwrap());

    terminal
        .draw(|frame| render_snapshot(frame, &runtime.snapshot()))
        .unwrap();
    let frame1 = buffer_text(&terminal);
    assert!(frame1.contains("STREAMING"), "missing STREAMING badge:\n{frame1}");
    assert!(frame1.contains("[User] …"), "missing speech placeholder:\n{frame1}");
    assert!(frame1.contains("Orchestrator (1)"), "missing count:\n{frame1}");

    // 2. User transcript deltas stream in + assistant starts streaming in parallel
    runtime.append_streaming_delta(OrchestratorRole::User, Some("item-1"), "Bonjour ");
    runtime.append_streaming_delta(OrchestratorRole::User, Some("item-1"), "l'assistant");
    runtime.append_streaming_delta(OrchestratorRole::Assistant, None, "Salut, ");
    runtime.append_streaming_delta(OrchestratorRole::Assistant, None, "je vérifie");

    terminal
        .draw(|frame| render_snapshot(frame, &runtime.snapshot()))
        .unwrap();
    let frame2 = buffer_text(&terminal);
    assert!(
        frame2.contains("[User] Bonjour l'assistant▌"),
        "missing live user transcript:\n{frame2}"
    );
    assert!(
        frame2.contains("[Orchestrator] Salut, je vérifie▌"),
        "missing live assistant transcript:\n{frame2}"
    );
    assert!(frame2.contains("Orchestrator (2)"), "missing count:\n{frame2}");

    // 3. User transcript finalizes in SQLite -> transitions cleanly, assistant stays streaming
    store
        .append_orchestrator_message(&OrchestratorMessage {
            id: "u1".into(),
            role: OrchestratorRole::User,
            text: "Bonjour l'assistant".into(),
            tool_name: None,
            tool_ok: None,
            provider: Some(VoiceProvider::Openai),
            created_at: "2026-12-24T09:00:00Z".into(),
            updated_at: "2026-12-24T09:00:00Z".into(),
        })
        .unwrap();
    let _ = rev_rx.borrow_and_update();
    runtime.finish_streaming_message(OrchestratorRole::User, Some("item-1"));
    assert!(rev_rx.has_changed().unwrap());

    terminal
        .draw(|frame| render_snapshot(frame, &runtime.snapshot()))
        .unwrap();
    let frame3 = buffer_text(&terminal);
    assert!(
        frame3.contains("[User] Bonjour l'assistant") && !frame3.contains("l'assistant▌"),
        "user message should be finalized without cursor:\n{frame3}"
    );
    assert!(
        frame3.contains("[Orchestrator] Salut, je vérifie▌"),
        "assistant should still be streaming:\n{frame3}"
    );
    assert!(frame3.contains("STREAMING"), "still streaming assistant:\n{frame3}");

    // 4. Assistant finishes -> returns to LIVE badge, no streaming cursor
    store
        .append_orchestrator_message(&OrchestratorMessage {
            id: "a1".into(),
            role: OrchestratorRole::Assistant,
            text: "Salut, je vérifie tout ça.".into(),
            tool_name: None,
            tool_ok: None,
            provider: Some(VoiceProvider::Openai),
            created_at: "2026-12-24T09:00:01Z".into(),
            updated_at: "2026-12-24T09:00:01Z".into(),
        })
        .unwrap();
    runtime.finish_streaming_message(OrchestratorRole::Assistant, None);

    terminal
        .draw(|frame| render_snapshot(frame, &runtime.snapshot()))
        .unwrap();
    let frame4 = buffer_text(&terminal);
    assert!(frame4.contains("LIVE"), "should return to LIVE badge:\n{frame4}");
    assert!(!frame4.contains("STREAMING"), "should not show STREAMING:\n{frame4}");
    assert!(!frame4.contains('▌'), "cursor should disappear when finalized:\n{frame4}");
    assert!(
        frame4.contains("Salut, je vérifie tout ça."),
        "missing finalized assistant message:\n{frame4}"
    );
}
