use std::path::PathBuf;
use std::sync::Arc;

use std::path::Path;
use std::sync::Mutex;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use hypersession_cli::tui::{
    KeyAction, SettingsKeyOutcome, SettingsState, SpawnForm, SpawnKeyOutcome, TuiState,
    handle_key_event, handle_settings_key_event, handle_spawn_key_event, render_snapshot,
    render_snapshot_with_state,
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

#[test]
fn tui_footer_shows_settings_hint_and_s_key_opens_settings() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("tui_settings_open.db");
    let sock = dir.path().join("tui_settings_open.sock");
    let cfg = AppConfig::defaults(db.clone(), sock.clone());
    let store = Arc::new(Store::open(&db).unwrap());
    let runtime = Arc::new(DaemonRuntime::new(&cfg, store));

    let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
    terminal
        .draw(|frame| render_snapshot(frame, &runtime.snapshot()))
        .unwrap();
    let rendered = buffer_text(&terminal);
    assert!(
        rendered.contains("s:settings"),
        "expected main footer to include s:settings hint:\n{rendered}"
    );
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE)),
        KeyAction::OpenSettings
    );
}

#[test]
fn settings_screen_renders_all_sections_and_masks_api_keys() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("tui_settings_render.db");
    let sock = dir.path().join("tui_settings_render.sock");
    let mut cfg = AppConfig::defaults(db.clone(), sock.clone());
    cfg.elevenlabs_api_key = Some("sk-el-secret-123".into());
    cfg.openai_api_key = Some("sk-oa-secret-456".into());
    cfg.gemini_api_key = Some("sk-gem-secret-789".into());
    cfg.summarizer_api_key = Some("sk-sum-secret-000".into());

    let store = Arc::new(Store::open(&db).unwrap());
    store.save_settings(&cfg).unwrap();
    let runtime = Arc::new(DaemonRuntime::new(&cfg, store));

    let mut state = TuiState::default();
    state.settings = Some(SettingsState::new(cfg.clone()));

    let mut terminal = Terminal::new(TestBackend::new(110, 40)).unwrap();
    terminal
        .draw(|frame| render_snapshot_with_state(frame, &runtime.snapshot(), &state))
        .unwrap();
    let rendered = buffer_text(&terminal);

    // All 5 logical sections
    for section in ["Worker Defaults", "Projects", "Voice", "Summarizer", "API Keys"] {
        assert!(
            rendered.contains(section),
            "missing section '{section}':\n{rendered}"
        );
    }

    // All 23 SQLite-backed field keys
    for key in [
        "default_worker_cli",
        "default_worker_model",
        "project_roots",
        "voice_provider",
        "voice_speed",
        "voice_idle_sleep_ms",
        "elevenlabs_realtime_model",
        "elevenlabs_realtime_voice",
        "elevenlabs_language",
        "elevenlabs_api_base_url",
        "openai_realtime_model",
        "openai_realtime_voice",
        "gemini_live_model",
        "gemini_live_voice",
        "gemini_language",
        "gemini_thinking_level",
        "gemini_api_base_url",
        "summarizer_api_url",
        "summarizer_model",
        "elevenlabs_api_key",
        "openai_api_key",
        "gemini_api_key",
        "summarizer_api_key",
    ] {
        assert!(rendered.contains(key), "missing field '{key}':\n{rendered}");
    }

    // Secret values MUST NOT appear; masked placeholder MUST appear
    for secret in [
        "sk-el-secret-123",
        "sk-oa-secret-456",
        "sk-gem-secret-789",
        "sk-sum-secret-000",
    ] {
        assert!(
            !rendered.contains(secret),
            "secret '{secret}' leaked into Settings screen:\n{rendered}"
        );
    }
    assert!(
        rendered.contains("••••"),
        "expected masked secret indicator '••••':\n{rendered}"
    );
}

#[test]
fn settings_navigation_enum_toggling_editing_save_and_cancel_with_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("tui_settings_flow.db");
    let sock = dir.path().join("tui_settings_flow.sock");
    let mut initial = AppConfig::defaults(db.clone(), sock.clone());
    initial.openai_api_key = Some("sk-initial-openai".into());
    initial.gemini_api_key = Some("sk-initial-gemini".into());
    let store = Arc::new(Store::open(&db).unwrap());
    store.save_settings(&initial).unwrap();

    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
    let type_str = |s: &mut SettingsState, text: &str| {
        for ch in text.chars() {
            assert_eq!(
                handle_settings_key_event(s, key(KeyCode::Char(ch))),
                SettingsKeyOutcome::Continue
            );
        }
    };
    let jump_to = |s: &mut SettingsState, target: hypersession_cli::tui::SettingsField| {
        while s.selected_field() != target {
            handle_settings_key_event(s, key(KeyCode::Down));
        }
    };

    // 1. Discarding with Esc does not mutate SQLite
    let mut discard_state = SettingsState::new(initial.clone());
    assert_eq!(
        discard_state.selected_field(),
        hypersession_cli::tui::SettingsField::DefaultWorkerCli
    );
    // Toggle CLI to agy
    handle_settings_key_event(&mut discard_state, key(KeyCode::Char(' ')));
    assert_eq!(discard_state.config.default_worker_cli, WorkerCli::Agy);
    // Cancel Settings
    assert_eq!(
        handle_settings_key_event(&mut discard_state, key(KeyCode::Esc)),
        SettingsKeyOutcome::Cancel
    );
    let reloaded_after_cancel = store.load_settings(&db, &sock).unwrap().unwrap();
    assert_eq!(reloaded_after_cancel.default_worker_cli, WorkerCli::Omp);

    // 2. Navigation (j/k/Up/Down), enum toggling (omp/agy & elevenlabs/openai/gemini),
    //    text/numeric/list/secret editing, and saving with Enter
    let mut state = SettingsState::new(initial.clone());
    // Toggle default_worker_cli: omp -> agy
    handle_settings_key_event(&mut state, key(KeyCode::Char(' ')));
    assert_eq!(state.config.default_worker_cli, WorkerCli::Agy);

    // Navigate down with 'j' to default_worker_model, edit inline
    handle_settings_key_event(&mut state, key(KeyCode::Char('j')));
    assert_eq!(
        state.selected_field(),
        hypersession_cli::tui::SettingsField::DefaultWorkerModel
    );
    handle_settings_key_event(&mut state, key(KeyCode::Char('e')));
    type_str(&mut state, "claude-opus");
    handle_settings_key_event(&mut state, key(KeyCode::Enter));
    assert_eq!(
        state.config.default_worker_model.as_deref(),
        Some("claude-opus")
    );

    // Navigate down with Down, then Up/k check
    handle_settings_key_event(&mut state, key(KeyCode::Down));
    assert_eq!(
        state.selected_field(),
        hypersession_cli::tui::SettingsField::ProjectRoots
    );
    handle_settings_key_event(&mut state, key(KeyCode::Up));
    assert_eq!(
        state.selected_field(),
        hypersession_cli::tui::SettingsField::DefaultWorkerModel
    );
    handle_settings_key_event(&mut state, key(KeyCode::Char('k')));
    assert_eq!(
        state.selected_field(),
        hypersession_cli::tui::SettingsField::DefaultWorkerCli
    );

    // Edit project_roots (list)
    jump_to(
        &mut state,
        hypersession_cli::tui::SettingsField::ProjectRoots,
    );
    handle_settings_key_event(&mut state, key(KeyCode::Char('e')));
    handle_settings_key_event(&mut state, ctrl('u'));
    type_str(&mut state, "/tmp/proj-a, /tmp/proj-b");
    handle_settings_key_event(&mut state, key(KeyCode::Enter));
    assert_eq!(
        state.config.project_roots,
        vec![PathBuf::from("/tmp/proj-a"), PathBuf::from("/tmp/proj-b")]
    );

    // Cycle voice_provider: elevenlabs -> openai -> gemini -> elevenlabs -> openai -> gemini
    jump_to(
        &mut state,
        hypersession_cli::tui::SettingsField::VoiceProvider,
    );
    assert_eq!(state.config.voice_provider, VoiceProvider::Elevenlabs);
    handle_settings_key_event(&mut state, key(KeyCode::Char(' ')));
    assert_eq!(state.config.voice_provider, VoiceProvider::Openai);
    handle_settings_key_event(&mut state, key(KeyCode::Char(' ')));
    assert_eq!(state.config.voice_provider, VoiceProvider::Gemini);
    handle_settings_key_event(&mut state, key(KeyCode::Char(' ')));
    assert_eq!(state.config.voice_provider, VoiceProvider::Elevenlabs);
    handle_settings_key_event(&mut state, key(KeyCode::Char(' ')));
    handle_settings_key_event(&mut state, key(KeyCode::Char(' ')));
    assert_eq!(state.config.voice_provider, VoiceProvider::Gemini);

    // Edit numeric voice_speed: invalid rejected, valid saved
    jump_to(&mut state, hypersession_cli::tui::SettingsField::VoiceSpeed);
    handle_settings_key_event(&mut state, key(KeyCode::Char('e')));
    handle_settings_key_event(&mut state, ctrl('u'));
    type_str(&mut state, "nope");
    handle_settings_key_event(&mut state, key(KeyCode::Enter));
    assert!(state.error.is_some());
    assert!(state.is_editing());
    handle_settings_key_event(&mut state, ctrl('u'));
    type_str(&mut state, "1.25");
    handle_settings_key_event(&mut state, key(KeyCode::Enter));
    assert!(state.error.is_none());
    assert!((state.config.voice_speed - 1.25).abs() < f32::EPSILON);

    // Replace gemini_api_key (secret) and clear openai_api_key (secret)
    jump_to(
        &mut state,
        hypersession_cli::tui::SettingsField::OpenaiApiKey,
    );
    handle_settings_key_event(&mut state, key(KeyCode::Char('e')));
    handle_settings_key_event(&mut state, ctrl('u'));
    handle_settings_key_event(&mut state, key(KeyCode::Enter));
    assert_eq!(state.config.openai_api_key, None);

    jump_to(
        &mut state,
        hypersession_cli::tui::SettingsField::GeminiApiKey,
    );
    // While editing, buffer is visible; Esc cancels edit without changing secret
    handle_settings_key_event(&mut state, key(KeyCode::Char('e')));
    handle_settings_key_event(&mut state, ctrl('u'));
    type_str(&mut state, "sk-temp-discard");
    assert_eq!(
        handle_settings_key_event(&mut state, key(KeyCode::Esc)),
        SettingsKeyOutcome::Continue
    );
    assert_eq!(
        state.config.gemini_api_key.as_deref(),
        Some("sk-initial-gemini")
    );
    // Now actually replace it
    handle_settings_key_event(&mut state, key(KeyCode::Char('e')));
    handle_settings_key_event(&mut state, ctrl('u'));
    type_str(&mut state, "sk-new-gemini");
    handle_settings_key_event(&mut state, key(KeyCode::Enter));
    assert_eq!(
        state.config.gemini_api_key.as_deref(),
        Some("sk-new-gemini")
    );

    // Save with Enter
    let (saved_cfg, notice) = match handle_settings_key_event(&mut state, key(KeyCode::Enter)) {
        SettingsKeyOutcome::Save(c, n) => (c, n),
        other => panic!("expected Save, got {other:?}"),
    };
    assert!(notice.contains("Settings saved"), "unexpected notice: {notice}");
    assert!(notice.contains("immediately"), "unexpected notice: {notice}");
    assert!(
        notice.contains("reconnect") || notice.contains("restart"),
        "unexpected notice: {notice}"
    );
    store.save_settings(&saved_cfg).unwrap();

    // Verify real SQLite persistence
    let reloaded = store.load_settings(&db, &sock).unwrap().unwrap();
    assert_eq!(reloaded.default_worker_cli, WorkerCli::Agy);
    assert_eq!(reloaded.default_worker_model.as_deref(), Some("claude-opus"));
    assert_eq!(
        reloaded.project_roots,
        vec![PathBuf::from("/tmp/proj-a"), PathBuf::from("/tmp/proj-b")]
    );
    assert_eq!(reloaded.voice_provider, VoiceProvider::Gemini);
    assert!((reloaded.voice_speed - 1.25).abs() < f32::EPSILON);
    assert_eq!(reloaded.openai_api_key, None);
    assert_eq!(reloaded.gemini_api_key.as_deref(), Some("sk-new-gemini"));

    // 3. Ctrl+S saves directly even while editing a field
    let mut state2 = SettingsState::new(reloaded);
    jump_to(
        &mut state2,
        hypersession_cli::tui::SettingsField::GeminiLiveVoice,
    );
    handle_settings_key_event(&mut state2, key(KeyCode::Char('e')));
    handle_settings_key_event(&mut state2, ctrl('u'));
    type_str(&mut state2, "Aoede");
    let (saved2, notice2) = match handle_settings_key_event(&mut state2, ctrl('s')) {
        SettingsKeyOutcome::Save(c, n) => (c, n),
        other => panic!("expected Save on Ctrl+S, got {other:?}"),
    };
    assert!(
        notice2.contains("reconnect") || notice2.contains("restart"),
        "unexpected notice2: {notice2}"
    );
    store.save_settings(&saved2).unwrap();
    let reloaded2 = store.load_settings(&db, &sock).unwrap().unwrap();
    assert_eq!(reloaded2.gemini_live_voice, "Aoede");
}
