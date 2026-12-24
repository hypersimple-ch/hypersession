use std::path::PathBuf;
use std::sync::Mutex;

use async_trait::async_trait;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use hypersession_core::{
    AttentionItem, AttentionReason, CtlRequest, CtlResponse, DaemonStatus, FrontendCommand,
    FrontendError, FrontendOutcome, FrontendSnapshot, OrchestratorMessage, OrchestratorRole,
    RuntimeFrontend, StreamingMessage, TurnSource, VoiceProvider, VoiceState, Worker, WorkerCli,
    WorkerStatus,
};
use hypersession_tui::{
    KeyAction, SpawnForm, SpawnKeyOutcome, TuiState, handle_key_event, handle_spawn_key_event,
    render_snapshot, render_snapshot_with_state,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use tokio::sync::watch;

struct FakeFrontend {
    snapshot: Mutex<FrontendSnapshot>,
    rev_tx: watch::Sender<u64>,
    commands: Mutex<Vec<FrontendCommand>>,
}

impl FakeFrontend {
    fn new(snapshot: FrontendSnapshot) -> Self {
        let (rev_tx, _) = watch::channel(0u64);
        Self {
            snapshot: Mutex::new(snapshot),
            rev_tx,
            commands: Mutex::new(Vec::new()),
        }
    }

    fn bump(&self) {
        let next = *self.rev_tx.borrow() + 1;
        let _ = self.rev_tx.send(next);
    }

    fn update(&self, f: impl FnOnce(&mut FrontendSnapshot)) {
        f(&mut self.snapshot.lock().unwrap());
        self.bump();
    }

    fn recorded_commands(&self) -> Vec<FrontendCommand> {
        self.commands.lock().unwrap().clone()
    }
}

#[async_trait]
impl RuntimeFrontend for FakeFrontend {
    fn snapshot(&self) -> FrontendSnapshot {
        self.snapshot.lock().unwrap().clone()
    }

    fn subscribe(&self) -> watch::Receiver<u64> {
        self.rev_tx.subscribe()
    }

    async fn execute(&self, command: FrontendCommand) -> Result<FrontendOutcome, FrontendError> {
        self.commands.lock().unwrap().push(command.clone());
        match command {
            FrontendCommand::Ctl { request } => {
                let mut snap = self.snapshot.lock().unwrap();
                match request {
                    CtlRequest::ToggleMute => snap.status.muted = !snap.status.muted,
                    CtlRequest::Mute => snap.status.muted = true,
                    CtlRequest::Unmute => snap.status.muted = false,
                    CtlRequest::PttToggle => snap.status.ptt_active = !snap.status.ptt_active,
                    CtlRequest::ToggleVoice => {
                        snap.status.voice_enabled = !snap.status.voice_enabled;
                        snap.status.voice_state = if snap.status.voice_enabled {
                            VoiceState::Standby
                        } else {
                            VoiceState::Off
                        };
                    }
                    CtlRequest::SwitchProvider { provider } => {
                        snap.status.provider = provider.unwrap_or_else(|| snap.status.provider.other());
                    }
                    _ => {}
                }
                let status = snap.status.clone();
                drop(snap);
                self.bump();
                Ok(FrontendOutcome::Ctl {
                    response: CtlResponse::Ok {
                        message: None,
                        status: Some(status),
                    },
                })
            }
            FrontendCommand::SwitchFocus { worker_id } => {
                let mut snap = self.snapshot.lock().unwrap();
                snap.status.focused_worker_id = Some(worker_id.clone());
                snap.attention.retain(|a| a.worker_id != worker_id);
                snap.status.attention_count = snap.attention.len();
                drop(snap);
                self.bump();
                Ok(FrontendOutcome::Ack)
            }
            FrontendCommand::AcknowledgeAttention { worker_id } => {
                let mut snap = self.snapshot.lock().unwrap();
                let before = snap.attention.len();
                snap.attention.retain(|a| a.worker_id != worker_id);
                snap.status.attention_count = snap.attention.len();
                let acknowledged = snap.attention.len() < before;
                drop(snap);
                self.bump();
                Ok(FrontendOutcome::AttentionAcknowledged { acknowledged })
            }
            _ => Ok(FrontendOutcome::Ack),
        }
    }
}

fn base_status(provider: VoiceProvider) -> DaemonStatus {
    DaemonStatus {
        pid: 100,
        socket_path: PathBuf::from("/tmp/fake.sock"),
        voice_state: VoiceState::Standby,
        voice_enabled: true,
        provider,
        muted: false,
        ptt_active: false,
        aec_enabled: true,
        focused_worker_id: None,
        worker_count: 0,
        attention_count: 0,
    }
}

fn empty_snapshot(provider: VoiceProvider) -> FrontendSnapshot {
    FrontendSnapshot {
        status: base_status(provider),
        workers: Vec::new(),
        attention: Vec::new(),
        messages: Vec::new(),
        streaming_messages: Vec::new(),
        tools: Vec::new(),
    }
}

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

#[tokio::test]
async fn tui_renders_all_panes_and_handles_m_p_q_ctrl_c() {
    let mut snap = empty_snapshot(VoiceProvider::Elevenlabs);
    snap.status.focused_worker_id = Some("w-auth".into());
    snap.status.worker_count = 1;
    snap.status.attention_count = 1;
    snap.workers.push(Worker {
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
    });
    snap.attention.push(AttentionItem {
        id: "a1".into(),
        worker_id: "w-auth".into(),
        worker_name: "auth-fix".into(),
        reason: AttentionReason::NeedsInput,
        summary: "Rotate refresh tokens?".into(),
        needs_from_user: Some("Yes or no".into()),
        created_at: "2026-12-24T00:00:01Z".into(),
        updated_at: "2026-12-24T00:00:01Z".into(),
    });
    snap.messages.push(OrchestratorMessage {
        id: "m1".into(),
        role: OrchestratorRole::Assistant,
        text: "Focus on auth-fix.".into(),
        tool_name: None,
        tool_ok: None,
        provider: Some(VoiceProvider::Elevenlabs),
        created_at: "2026-12-24T00:00:02Z".into(),
        updated_at: "2026-12-24T00:00:02Z".into(),
    });

    let frontend = FakeFrontend::new(snap);
    let backend = TestBackend::new(100, 30);
    let mut terminal = Terminal::new(backend).unwrap();

    terminal
        .draw(|frame| render_snapshot(frame, &frontend.snapshot()))
        .unwrap();
    let rendered = buffer_text(&terminal);

    assert!(rendered.contains("STANDBY"), "missing voice state:\n{rendered}");
    assert!(rendered.contains("elevenlabs"), "missing provider:\n{rendered}");
    assert!(rendered.contains("MIC:ON"), "missing mic indicator:\n{rendered}");
    assert!(rendered.contains("PTT:OFF"), "missing ptt indicator:\n{rendered}");
    assert!(rendered.contains("AEC:ON"), "missing aec indicator:\n{rendered}");
    assert!(rendered.contains("W:1"), "missing worker count:\n{rendered}");
    assert!(rendered.contains("Q:1"), "missing attention count:\n{rendered}");
    assert!(rendered.contains("Workers"), "missing Workers pane");
    assert!(rendered.contains("auth-fix"), "missing worker row");
    assert!(rendered.contains("Attention Queue"), "missing Attention Queue pane");
    assert!(
        rendered.contains("Rotate refresh") && rendered.contains("tokens?"),
        "missing attention summary:\n{rendered}"
    );
    assert!(rendered.contains("Orchestrator"), "missing Orchestrator pane");
    assert!(rendered.contains("Focus on auth-fix."), "missing orchestrator log message");

    let action = handle_key_event(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE));
    assert_eq!(action, KeyAction::Ctl(CtlRequest::ToggleMute));
    if let KeyAction::Ctl(request) = action {
        frontend.execute(FrontendCommand::Ctl { request }).await.unwrap();
    }
    terminal
        .draw(|frame| render_snapshot(frame, &frontend.snapshot()))
        .unwrap();
    assert!(buffer_text(&terminal).contains("MIC:MUTE"));

    let action = handle_key_event(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE));
    assert_eq!(
        action,
        KeyAction::Ctl(CtlRequest::SwitchProvider { provider: None })
    );
    if let KeyAction::Ctl(request) = action {
        frontend.execute(FrontendCommand::Ctl { request }).await.unwrap();
    }
    terminal
        .draw(|frame| render_snapshot(frame, &frontend.snapshot()))
        .unwrap();
    assert!(buffer_text(&terminal).contains("openai"));

    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)),
        KeyAction::Quit
    );
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        KeyAction::Quit
    );
}

#[tokio::test]
async fn tui_supports_quick_spawn_modal_ack_space_ptt_and_voice_toggle() {
    let mut snap = empty_snapshot(VoiceProvider::Elevenlabs);
    snap.status.attention_count = 1;
    snap.attention.push(AttentionItem {
        id: "att-1".into(),
        worker_id: "w-1".into(),
        worker_name: "api".into(),
        reason: AttentionReason::NeedsInput,
        summary: "Deploy now?".into(),
        needs_from_user: Some("Yes/no".into()),
        created_at: "2026-12-24T00:00:00Z".into(),
        updated_at: "2026-12-24T00:00:00Z".into(),
    });

    let frontend = FakeFrontend::new(snap);
    let mut rev_rx = frontend.subscribe();
    let mut state = TuiState::default();
    let backend = TestBackend::new(100, 30);
    let mut terminal = Terminal::new(backend).unwrap();

    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE)),
        KeyAction::Ctl(CtlRequest::ToggleVoice)
    );
    frontend
        .execute(FrontendCommand::Ctl {
            request: CtlRequest::ToggleVoice,
        })
        .await
        .unwrap();
    terminal
        .draw(|frame| render_snapshot_with_state(frame, &frontend.snapshot(), &state))
        .unwrap();
    assert!(buffer_text(&terminal).contains("OFF"));
    frontend
        .execute(FrontendCommand::Ctl {
            request: CtlRequest::ToggleVoice,
        })
        .await
        .unwrap();
    assert!(frontend.snapshot().status.voice_enabled);

    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)),
        KeyAction::PttSpace
    );
    frontend
        .execute(FrontendCommand::Ctl {
            request: CtlRequest::Mute,
        })
        .await
        .unwrap();
    frontend
        .execute(FrontendCommand::Ctl {
            request: CtlRequest::PttToggle,
        })
        .await
        .unwrap();
    terminal
        .draw(|frame| render_snapshot_with_state(frame, &frontend.snapshot(), &state))
        .unwrap();
    let txt = buffer_text(&terminal);
    assert!(txt.contains("MIC:MUTE") && txt.contains("PTT:ON"), "{txt}");

    let _ = rev_rx.borrow_and_update();
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)),
        KeyAction::AcknowledgeAttention
    );
    let wid = frontend.snapshot().attention[0].worker_id.clone();
    let outcome = frontend
        .execute(FrontendCommand::AcknowledgeAttention { worker_id: wid })
        .await
        .unwrap();
    assert_eq!(
        outcome,
        FrontendOutcome::AttentionAcknowledged { acknowledged: true }
    );
    assert!(frontend.snapshot().attention.is_empty());
    assert!(rev_rx.has_changed().unwrap());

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
        .draw(|frame| render_snapshot_with_state(frame, &frontend.snapshot(), &state))
        .unwrap();
    let modal_text = buffer_text(&terminal);
    assert!(modal_text.contains("Quick Spawn Worker"), "{modal_text}");
    assert!(modal_text.contains("api"), "{modal_text}");
    assert!(modal_text.contains("agy"), "{modal_text}");
    assert!(modal_text.contains("fix"), "{modal_text}");

    let submitted =
        handle_spawn_key_event(&mut form, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(submitted, SpawnKeyOutcome::Submit(form.clone()));

    let cancelled =
        handle_spawn_key_event(&mut form, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(cancelled, SpawnKeyOutcome::Cancel);
}

#[test]
fn tui_orchestrator_log_defaults_to_bottom_and_scrolls_with_keys() {
    let mut snap = empty_snapshot(VoiceProvider::Elevenlabs);
    for i in 1..=20 {
        snap.messages.push(OrchestratorMessage {
            id: format!("m-{i}"),
            role: OrchestratorRole::Assistant,
            text: format!("LOG_LINE_{i:02}"),
            tool_name: None,
            tool_ok: None,
            provider: Some(VoiceProvider::Elevenlabs),
            created_at: format!("2026-12-24T00:00:{i:02}Z"),
            updated_at: format!("2026-12-24T00:00:{i:02}Z"),
        });
    }
    let frontend = FakeFrontend::new(snap);
    let mut state = TuiState::default();
    let backend = TestBackend::new(100, 30);
    let mut terminal = Terminal::new(backend).unwrap();

    terminal
        .draw(|frame| render_snapshot_with_state(frame, &frontend.snapshot(), &state))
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
        .draw(|frame| render_snapshot_with_state(frame, &frontend.snapshot(), &state))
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

    for _ in 0..10 {
        state.scroll_log_down(20, 6);
    }
    terminal
        .draw(|frame| render_snapshot_with_state(frame, &frontend.snapshot(), &state))
        .unwrap();
    let bottom_again = buffer_text(&terminal);
    assert!(
        bottom_again.contains("LOG_LINE_20"),
        "expected newest line after scrolling back down:\n{bottom_again}"
    );
}

#[tokio::test]
async fn tui_workers_pane_selection_and_enter_switches_focus_and_clears_attention() {
    let mut snap = empty_snapshot(VoiceProvider::Elevenlabs);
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
        snap.workers.push(Worker {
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
        });
    }
    snap.status.worker_count = 2;
    snap.status.focused_worker_id = Some("w-1".into());
    snap.status.attention_count = 1;
    snap.attention.push(AttentionItem {
        id: "a-2".into(),
        worker_id: "w-2".into(),
        worker_name: "ui-polish".into(),
        reason: AttentionReason::Completed,
        summary: "Done polishing".into(),
        needs_from_user: None,
        created_at: "2026-12-24T00:00:03Z".into(),
        updated_at: "2026-12-24T00:00:03Z".into(),
    });

    let frontend = FakeFrontend::new(snap);
    let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
    let mut state = TuiState::default();

    let initial_snap = frontend.snapshot();
    terminal
        .draw(|frame| render_snapshot_with_state(frame, &initial_snap, &state))
        .unwrap();
    let initial = buffer_text(&terminal);
    assert!(initial.contains("[omp] api-refactor (running) [feat/api]"));
    assert!(initial.contains("[agy] ui-polish (running) [fix/theme]"));
    assert!(initial.contains("* [omp] api-refactor"));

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
    state.move_down(initial_snap.workers.len());
    assert_eq!(state.selected_worker_id(&initial_snap), Some("w-2"));

    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        KeyAction::FocusSelectedWorker
    );
    let target = state.selected_worker_id(&initial_snap).unwrap().to_string();
    frontend
        .execute(FrontendCommand::SwitchFocus {
            worker_id: target.clone(),
        })
        .await
        .unwrap();

    assert_eq!(
        frontend.recorded_commands(),
        vec![FrontendCommand::SwitchFocus { worker_id: target }]
    );
    assert_eq!(frontend.snapshot().status.focused_worker_id.as_deref(), Some("w-2"));
    assert!(frontend.snapshot().attention.is_empty());

    let after = frontend.snapshot();
    terminal
        .draw(|frame| render_snapshot_with_state(frame, &after, &state))
        .unwrap();
    let rendered_after = buffer_text(&terminal);
    assert!(rendered_after.contains("* [agy] ui-polish"));
    assert!(rendered_after.contains("Queue empty"));
}

#[test]
fn tui_renders_live_streaming_user_and_assistant_messages_until_finalized() {
    let frontend = FakeFrontend::new(empty_snapshot(VoiceProvider::Openai));
    let mut rev_rx = frontend.subscribe();
    let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();

    let _ = rev_rx.borrow_and_update();
    frontend.update(|snap| {
        snap.streaming_messages.push(StreamingMessage {
            role: OrchestratorRole::User,
            item_id: None,
            text: String::new(),
            started_at: "2026-12-24T09:00:00Z".into(),
        });
    });
    assert!(rev_rx.has_changed().unwrap());

    terminal
        .draw(|frame| render_snapshot(frame, &frontend.snapshot()))
        .unwrap();
    let frame1 = buffer_text(&terminal);
    assert!(frame1.contains("STREAMING"), "missing STREAMING badge:\n{frame1}");
    assert!(frame1.contains("[User] …"), "missing speech placeholder:\n{frame1}");
    assert!(frame1.contains("Orchestrator (1)"), "missing count:\n{frame1}");

    frontend.update(|snap| {
        snap.streaming_messages[0].item_id = Some("item-1".into());
        snap.streaming_messages[0].text = "Bonjour l'assistant".into();
        snap.streaming_messages.push(StreamingMessage {
            role: OrchestratorRole::Assistant,
            item_id: None,
            text: "Salut, je vérifie".into(),
            started_at: "2026-12-24T09:00:01Z".into(),
        });
    });

    terminal
        .draw(|frame| render_snapshot(frame, &frontend.snapshot()))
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

    let _ = rev_rx.borrow_and_update();
    frontend.update(|snap| {
        snap.messages.push(OrchestratorMessage {
            id: "u1".into(),
            role: OrchestratorRole::User,
            text: "Bonjour l'assistant".into(),
            tool_name: None,
            tool_ok: None,
            provider: Some(VoiceProvider::Openai),
            created_at: "2026-12-24T09:00:00Z".into(),
            updated_at: "2026-12-24T09:00:00Z".into(),
        });
        snap.streaming_messages
            .retain(|m| m.item_id.as_deref() != Some("item-1"));
    });
    assert!(rev_rx.has_changed().unwrap());

    terminal
        .draw(|frame| render_snapshot(frame, &frontend.snapshot()))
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

    frontend.update(|snap| {
        snap.messages.push(OrchestratorMessage {
            id: "a1".into(),
            role: OrchestratorRole::Assistant,
            text: "Salut, je vérifie tout ça.".into(),
            tool_name: None,
            tool_ok: None,
            provider: Some(VoiceProvider::Openai),
            created_at: "2026-12-24T09:00:01Z".into(),
            updated_at: "2026-12-24T09:00:01Z".into(),
        });
        snap.streaming_messages.clear();
    });

    terminal
        .draw(|frame| render_snapshot(frame, &frontend.snapshot()))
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
