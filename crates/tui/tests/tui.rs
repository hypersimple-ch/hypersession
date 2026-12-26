use std::path::PathBuf;
use std::sync::Mutex;

use async_trait::async_trait;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use hypersession_core::{
    AppConfig, AttentionItem, AttentionReason, CtlRequest, CtlResponse, DaemonStatus,
    FrontendCommand, FrontendError, FrontendOutcome, FrontendSnapshot, OrchestratorMessage,
    OrchestratorRole, RuntimeFrontend, StreamingMessage, SummarizerState, TurnSource,
    VoiceProvider, VoiceState, Agent, AgentCli, AgentStatus,
};
use hypersession_tui::{
    KeyAction, SettingsField, SettingsKeyOutcome, SettingsState, SpawnForm, SpawnKeyOutcome,
    TuiState, dispatch_main_key_event, handle_key_event, handle_settings_key_event,
    handle_spawn_key_event, handle_terminal_event, render_snapshot, render_snapshot_with_state,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use tokio::sync::watch;

struct FakeFrontend {
    snapshot: Mutex<FrontendSnapshot>,
    settings: Mutex<AppConfig>,
    rev_tx: watch::Sender<u64>,
    commands: Mutex<Vec<FrontendCommand>>,
}

impl FakeFrontend {
    fn new(snapshot: FrontendSnapshot) -> Self {
        let (rev_tx, _) = watch::channel(0u64);
        Self {
            snapshot: Mutex::new(snapshot),
            settings: Mutex::new(AppConfig::defaults(
                PathBuf::from("/tmp/fake-tui.db"),
                PathBuf::from("/tmp/fake-tui.sock"),
            )),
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
                            snap.status.ptt_active = false;
                            VoiceState::Off
                        };
                    }
                    CtlRequest::TogglePause => {
                        if snap.status.voice_enabled {
                            snap.status.voice_enabled = false;
                            snap.status.muted = true;
                            snap.status.ptt_active = false;
                            snap.status.voice_state = VoiceState::Off;
                        } else {
                            snap.status.voice_enabled = true;
                            snap.status.muted = false;
                            snap.status.voice_state = VoiceState::Standby;
                        }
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
                        stopped_agents: None,
                        restored_agents: None,
                        failed_restores: None,
                    },
                })
            }
            FrontendCommand::SwitchFocus { agent_id } => {
                let mut snap = self.snapshot.lock().unwrap();
                snap.status.focused_agent_id = Some(agent_id);
                drop(snap);
                self.bump();
                Ok(FrontendOutcome::Ack)
            }
            FrontendCommand::LoadSettings => Ok(FrontendOutcome::SettingsLoaded {
                config: self.settings.lock().unwrap().clone(),
            }),
            FrontendCommand::SaveSettings { config } => {
                *self.settings.lock().unwrap() = config;
                self.bump();
                Ok(FrontendOutcome::Ack)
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
        summarizer_state: SummarizerState::Up,
        focused_agent_id: None,
        agent_count: 0,
        attention_count: 0,
        context_usage: None,
    }
}

fn empty_snapshot(provider: VoiceProvider) -> FrontendSnapshot {
    FrontendSnapshot {
        status: base_status(provider),
        agents: Vec::new(),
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
    snap.status.focused_agent_id = Some("w-auth".into());
    snap.status.agent_count = 1;
    snap.status.attention_count = 1;
    snap.agents.push(Agent {
        id: "w-auth".into(),
        cli: AgentCli::Omp,
        name: "auth-fix".into(),
        adopted: true,
        pid: 4100,
        proc_start_time: Some(12345),
        kitty_socket: None,
        kitty_window_id: None,
        session_id: None,
        session_name: None,
        transcript_path: None,
        repo_path: PathBuf::from("/tmp/repo"),
        worktree_path: None,
        branch_name: Some("feat/auth".into()),
        model: None,
        effort: None,
        status: AgentStatus::Running,
        previous_status: None,
        attention_since: None,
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
        agent_id: "w-auth".into(),
        agent_name: "auth-fix".into(),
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
    let backend = TestBackend::new(120, 30);
    let mut terminal = Terminal::new(backend).unwrap();

    terminal
        .draw(|frame| render_snapshot(frame, &frontend.snapshot()))
        .unwrap();
    let rendered = buffer_text(&terminal);

    assert!(rendered.contains("STANDBY"), "missing voice state:\n{rendered}");
    assert!(rendered.contains("elevenlabs"), "missing provider:\n{rendered}");
    assert!(rendered.contains("MIC:ON"), "missing mic indicator:\n{rendered}");
    assert!(rendered.contains("AEC:ON"), "missing aec indicator:\n{rendered}");
    assert!(rendered.contains("Space:pause"), "missing pause hint:\n{rendered}");
    assert!(!rendered.contains("m:mic"), "unexpected m:mic hint:\n{rendered}");
    assert!(rendered.contains("A:1"), "missing agent count:\n{rendered}");
    assert!(rendered.contains("Q:1"), "missing attention count:\n{rendered}");
    assert!(rendered.contains("Agents (1)"), "missing Agents pane:\n{rendered}");
    assert!(rendered.contains("auth-fix"), "missing agent row:\n{rendered}");
    assert!(
        !rendered.contains("Attention Queue"),
        "unexpected separate Attention Queue pane:\n{rendered}"
    );
    assert!(
        rendered.contains("Updating JWT middleware"),
        "missing wrapped agent summary:\n{rendered}"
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
    assert!(buffer_text(&terminal).contains("MIC:OFF"));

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
async fn tui_supports_quick_spawn_modal_space_ptt_and_voice_toggle() {
    let mut snap = empty_snapshot(VoiceProvider::Elevenlabs);
    snap.status.attention_count = 1;
    snap.attention.push(AttentionItem {
        id: "att-1".into(),
        agent_id: "w-1".into(),
        agent_name: "api".into(),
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
    assert!(buffer_text(&terminal).contains("PAUSED"));
    frontend
        .execute(FrontendCommand::Ctl {
            request: CtlRequest::ToggleVoice,
        })
        .await
        .unwrap();
    assert!(frontend.snapshot().status.voice_enabled);

    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)),
        KeyAction::Ctl(CtlRequest::TogglePause)
    );
    frontend
        .execute(FrontendCommand::Ctl {
            request: CtlRequest::TogglePause,
        })
        .await
        .unwrap();
    assert!(!frontend.snapshot().status.voice_enabled);
    assert!(frontend.snapshot().status.muted);
    terminal
        .draw(|frame| render_snapshot_with_state(frame, &frontend.snapshot(), &state))
        .unwrap();
    let paused_txt = buffer_text(&terminal);
    assert!(
        paused_txt.contains("PAUSED")
            && paused_txt.contains("MIC:OFF")
            && paused_txt.contains("Space:resume")
            && !paused_txt.contains("m:mic"),
        "{paused_txt}"
    );

    frontend
        .execute(FrontendCommand::Ctl {
            request: CtlRequest::TogglePause,
        })
        .await
        .unwrap();
    assert!(frontend.snapshot().status.voice_enabled);
    assert!(!frontend.snapshot().status.muted);
    terminal
        .draw(|frame| render_snapshot_with_state(frame, &frontend.snapshot(), &state))
        .unwrap();
    let resumed_txt = buffer_text(&terminal);
    assert!(
        resumed_txt.contains("MIC:ON")
            && resumed_txt.contains("Space:pause")
            && !resumed_txt.contains("m:mic"),
        "{resumed_txt}"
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
    assert!(txt.contains("MIC:PTT"), "{txt}");
    assert!(!txt.contains("a:ack"), "footer should not contain a:ack:\n{txt}");

    let _ = rev_rx.borrow_and_update();
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)),
        KeyAction::None
    );
    assert_eq!(frontend.snapshot().attention.len(), 1);
    assert!(!rev_rx.has_changed().unwrap());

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
    assert_eq!(form.cli, AgentCli::Agy);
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
    assert!(modal_text.contains("Quick Spawn Agent"), "{modal_text}");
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
    for i in 1..=35 {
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
        bottom.contains("LOG_LINE_35"),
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
        state.scroll_log_up(35, 10);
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
        !top.contains("LOG_LINE_35"),
        "expected newest line out of view when scrolled to top:\n{top}"
    );

    for _ in 0..10 {
        state.scroll_log_down(35, 10);
    }
    terminal
        .draw(|frame| render_snapshot_with_state(frame, &frontend.snapshot(), &state))
        .unwrap();
    let bottom_again = buffer_text(&terminal);
    assert!(
        bottom_again.contains("LOG_LINE_35"),
        "expected newest line after scrolling back down:\n{bottom_again}"
    );
}

#[tokio::test]
async fn tui_agents_pane_selection_and_enter_switches_focus_preserving_attention() {
    let mut snap = empty_snapshot(VoiceProvider::Elevenlabs);
    for (id, cli, name, pid, wid, branch, summary, ts) in [
        (
            "w-1",
            AgentCli::Omp,
            "api-refactor",
            1001,
            11,
            "feat/api",
            "Split router handlers",
            "2026-12-24T00:00:01Z",
        ),
        (
            "w-2",
            AgentCli::Agy,
            "ui-polish",
            1002,
            22,
            "fix/theme",
            "Fix contrast tokens",
            "2026-12-24T00:00:02Z",
        ),
    ] {
        snap.agents.push(Agent {
            id: id.into(),
            cli,
            name: name.into(),
            adopted: true,
            pid,
            proc_start_time: Some(123),
            kitty_socket: Some("unix:/tmp/kitty-test".into()),
            kitty_window_id: Some(wid),
            session_id: None,
            session_name: None,
            transcript_path: None,
            repo_path: PathBuf::from("/tmp/repo"),
            worktree_path: None,
            branch_name: Some(branch.into()),
            model: None,
            effort: None,
            status: AgentStatus::Running,
            previous_status: None,
            attention_since: None,
            last_summary: Some(summary.into()),
            needs_from_user: None,
            pending_question: None,
            last_turn_source: None,
            last_cursor: None,
            created_at: ts.into(),
            updated_at: ts.into(),
        });
    }
    snap.status.agent_count = 2;
    snap.status.focused_agent_id = Some("w-1".into());
    snap.status.attention_count = 1;
    snap.attention.push(AttentionItem {
        id: "a-2".into(),
        agent_id: "w-2".into(),
        agent_name: "ui-polish".into(),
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
    assert!(initial.contains("🚀"), "missing running emoji:\n{initial}");
    assert!(initial.contains("★ api-refactor"), "{initial}");
    assert!(initial.contains("[feat/api]"), "{initial}");
    assert!(initial.contains("ui-polish"), "{initial}");
    assert!(initial.contains("[fix/theme]"), "{initial}");
    assert!(!initial.contains("[omp]"), "should not show [omp] prefix:\n{initial}");
    assert!(!initial.contains("[agy]"), "should not show [agy] prefix:\n{initial}");

    let agents_header_row = find_row_of(&terminal, "Agents (2)").expect("Agents header");
    let (api_x, api_y) = find_text_cell_origin_below(&terminal, "api-refactor", agents_header_row)
        .expect("api-refactor cell");
    let (ui_x, ui_y) = find_text_cell_origin_below(&terminal, "ui-polish", agents_header_row)
        .expect("ui-polish cell");
    assert_eq!(api_y, ui_y, "expected 2 cards on the same row:\n{initial}");
    assert!(api_x < ui_x, "expected api-refactor left of ui-polish:\n{initial}");

    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
        KeyAction::SelectNextAgent
    );
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)),
        KeyAction::SelectPrevAgent
    );
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE)),
        KeyAction::SelectPrevAgent
    );
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE)),
        KeyAction::SelectNextAgent
    );
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
        KeyAction::SelectPrevAgent
    );
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)),
        KeyAction::SelectNextAgent
    );
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE)),
        KeyAction::SelectPrevAgent
    );
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE)),
        KeyAction::SelectNextAgent
    );
    state.move_down(initial_snap.agents.len());
    assert_eq!(state.selected_agent_id(&initial_snap), Some("w-2"));

    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        KeyAction::FocusSelectedAgent
    );
    let target = state.selected_agent_id(&initial_snap).unwrap().to_string();
    frontend
        .execute(FrontendCommand::SwitchFocus {
            agent_id: target.clone(),
        })
        .await
        .unwrap();

    assert_eq!(
        frontend.recorded_commands(),
        vec![FrontendCommand::SwitchFocus { agent_id: target }]
    );
    assert_eq!(frontend.snapshot().status.focused_agent_id.as_deref(), Some("w-2"));
    assert_eq!(frontend.snapshot().attention.len(), 1);

    let after = frontend.snapshot();
    terminal
        .draw(|frame| render_snapshot_with_state(frame, &after, &state))
        .unwrap();
    let rendered_after = buffer_text(&terminal);
    assert!(rendered_after.contains("★ ui-polish"), "{rendered_after}");
    assert!(
        !rendered_after.contains("Attention Queue"),
        "unexpected separate Attention Queue pane:\n{rendered_after}"
    );
    assert!(
        rendered_after.contains("Q:1"),
        "attention counter should remain Q:1 after switching focus:\n{rendered_after}"
    );
}

#[test]
fn tui_renders_live_streaming_user_and_assistant_messages_until_finalized() {
    let frontend = FakeFrontend::new(empty_snapshot(VoiceProvider::Openai));
    let mut rev_rx = frontend.subscribe();
    let mut terminal = Terminal::new(TestBackend::new(130, 24)).unwrap();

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

#[test]
fn tui_footer_shows_settings_hint_and_s_key_opens_settings() {
    let frontend = FakeFrontend::new(empty_snapshot(VoiceProvider::Openai));
    let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
    terminal
        .draw(|frame| render_snapshot(frame, &frontend.snapshot()))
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
    let mut cfg = AppConfig::defaults(
        PathBuf::from("/tmp/tui_settings_render.db"),
        PathBuf::from("/tmp/tui_settings_render.sock"),
    );
    cfg.voice_provider = VoiceProvider::Elevenlabs;
    cfg.elevenlabs_api_key = Some("sk-el-secret-123".into());
    cfg.openai_api_key = Some("sk-oa-secret-456".into());
    cfg.gemini_api_key = Some("sk-gem-secret-789".into());
    cfg.summarizer_api_key = Some("sk-sum-secret-000".into());

    let frontend = FakeFrontend::new(empty_snapshot(VoiceProvider::Openai));
    let mut state = TuiState {
        settings: Some(SettingsState::new(cfg)),
        ..TuiState::default()
    };

    let mut terminal = Terminal::new(TestBackend::new(110, 46)).unwrap();
    terminal
        .draw(|frame| render_snapshot_with_state(frame, &frontend.snapshot(), &state))
        .unwrap();
    let rendered = buffer_text(&terminal);

    for section in [
        "Agent Defaults",
        "Shortcuts",
        "Projects",
        "Voice",
        "Summarizer",
        "API Keys",
    ] {
        assert!(
            rendered.contains(section),
            "missing section '{section}':\n{rendered}"
        );
    }

    // Active provider (ElevenLabs) fields and all 4 API keys are visible.
    for key in [
        "default_agent_cli",
        "default_agent_model",
        "tui_focus_shortcut",
        "project_roots",
        "voice_provider",
        "voice_idle_sleep_ms",
        "elevenlabs_realtime_model",
        "elevenlabs_realtime_voice",
        "elevenlabs_language",
        "elevenlabs_turn_eagerness",
        "elevenlabs_api_base_url",
        "summarizer_api_url",
        "summarizer_model",
        "elevenlabs_api_key",
        "openai_api_key",
        "gemini_api_key",
        "summarizer_api_key",
    ] {
        assert!(rendered.contains(key), "missing field '{key}':\n{rendered}");
    }
    // Inactive provider fields (and OpenAI-only voice_speed) are hidden.
    for hidden in [
        "voice_speed",
        "openai_realtime_model",
        "openai_realtime_voice",
        "gemini_live_model",
        "gemini_live_voice",
        "gemini_thinking_level",
        "gemini_vad_silence_duration_ms",
    ] {
        assert!(
            !rendered.contains(hidden),
            "inactive provider field '{hidden}' should be hidden:\n{rendered}"
        );
    }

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

    // Switching to OpenAI reveals OpenAI fields (including voice_speed) and hides ElevenLabs fields.
    state.settings.as_mut().unwrap().config.voice_provider = VoiceProvider::Openai;
    terminal
        .draw(|frame| render_snapshot_with_state(frame, &frontend.snapshot(), &state))
        .unwrap();
    let oa_rendered = buffer_text(&terminal);
    assert!(oa_rendered.contains("voice_speed"));
    assert!(oa_rendered.contains("openai_realtime_model"));
    assert!(oa_rendered.contains("openai_realtime_voice"));
    assert!(!oa_rendered.contains("elevenlabs_realtime_model"));
    assert!(!oa_rendered.contains("elevenlabs_turn_eagerness"));
    assert!(!oa_rendered.contains("gemini_live_model"));

    // Switching to Gemini reveals Gemini fields and hides OpenAI/ElevenLabs fields (including voice_speed).
    state.settings.as_mut().unwrap().config.voice_provider = VoiceProvider::Gemini;
    terminal
        .draw(|frame| render_snapshot_with_state(frame, &frontend.snapshot(), &state))
        .unwrap();
    let gem_rendered = buffer_text(&terminal);
    assert!(gem_rendered.contains("gemini_live_model"));
    assert!(gem_rendered.contains("gemini_vad_silence_duration_ms"));
    assert!(gem_rendered.contains("gemini_api_base_url"));
    assert!(!gem_rendered.contains("voice_speed"));
    assert!(!gem_rendered.contains("openai_realtime_model"));
    assert!(!gem_rendered.contains("elevenlabs_realtime_model"));
    assert!(!gem_rendered.contains("elevenlabs_turn_eagerness"));
    // All 4 API keys stay visible across provider switches.
    for key in [
        "elevenlabs_api_key",
        "openai_api_key",
        "gemini_api_key",
        "summarizer_api_key",
    ] {
        assert!(gem_rendered.contains(key), "missing key '{key}' under Gemini");
    }
}

#[tokio::test]
async fn settings_navigation_enum_toggling_editing_save_and_cancel_via_frontend() {
    let mut initial = AppConfig::defaults(
        PathBuf::from("/tmp/tui_settings_flow.db"),
        PathBuf::from("/tmp/tui_settings_flow.sock"),
    );
    initial.openai_api_key = Some("sk-initial-openai".into());
    initial.gemini_api_key = Some("sk-initial-gemini".into());
    let frontend = FakeFrontend::new(empty_snapshot(VoiceProvider::Openai));
    frontend
        .execute(FrontendCommand::SaveSettings {
            config: initial.clone(),
        })
        .await
        .unwrap();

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
    let jump_to = |s: &mut SettingsState, target: SettingsField| {
        let mut steps = 0usize;
        while s.selected_field() != target {
            steps += 1;
            assert!(
                steps <= SettingsField::ALL.len(),
                "target field {target:?} not visible under voice_provider {:?}",
                s.config.voice_provider
            );
            handle_settings_key_event(s, key(KeyCode::Down));
        }
    };

    // 1. Discarding with Esc does not mutate frontend settings
    let mut discard_state = SettingsState::new(initial.clone());
    handle_settings_key_event(&mut discard_state, key(KeyCode::Char(' ')));
    assert_eq!(
        handle_settings_key_event(&mut discard_state, key(KeyCode::Esc)),
        SettingsKeyOutcome::Cancel
    );
    let FrontendOutcome::SettingsLoaded { config: loaded } = frontend
        .execute(FrontendCommand::LoadSettings)
        .await
        .unwrap()
    else {
        panic!("expected SettingsLoaded");
    };
    assert_eq!(loaded.default_agent_cli, AgentCli::Omp);

    // 2. Toggle enum fields, edit numeric & secrets, validate invalid speed, save via Enter
    let mut state = SettingsState::new(loaded);
    assert_eq!(state.selected_field(), SettingsField::DefaultAgentCli);
    handle_settings_key_event(&mut state, key(KeyCode::Char(' ')));
    assert_eq!(state.config.default_agent_cli, AgentCli::Agy);

    jump_to(&mut state, SettingsField::DefaultAgentModel);
    handle_settings_key_event(&mut state, key(KeyCode::Char('e')));
    handle_settings_key_event(&mut state, ctrl('u'));
    type_str(&mut state, "claude-opus");
    handle_settings_key_event(&mut state, key(KeyCode::Enter));
    assert_eq!(
        state.config.default_agent_model.as_deref(),
        Some("claude-opus")
    );

    jump_to(&mut state, SettingsField::ProjectRoots);
    handle_settings_key_event(&mut state, key(KeyCode::Char('e')));
    handle_settings_key_event(&mut state, ctrl('u'));
    type_str(&mut state, "/tmp/proj-a, /tmp/proj-b");
    handle_settings_key_event(&mut state, key(KeyCode::Enter));

    jump_to(&mut state, SettingsField::VoiceProvider);
    assert_eq!(state.config.voice_provider, VoiceProvider::Elevenlabs);
    handle_settings_key_event(&mut state, key(KeyCode::Char(' ')));
    assert_eq!(state.config.voice_provider, VoiceProvider::Openai);

    jump_to(&mut state, SettingsField::VoiceSpeed);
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

    // Switch from OpenAI to Gemini after configuring OpenAI-only voice_speed.
    state.selected_index = 0;
    jump_to(&mut state, SettingsField::VoiceProvider);
    handle_settings_key_event(&mut state, key(KeyCode::Char(' ')));
    assert_eq!(state.config.voice_provider, VoiceProvider::Gemini);

    jump_to(&mut state, SettingsField::OpenaiApiKey);
    handle_settings_key_event(&mut state, key(KeyCode::Char('e')));
    handle_settings_key_event(&mut state, ctrl('u'));
    handle_settings_key_event(&mut state, key(KeyCode::Enter));
    assert_eq!(state.config.openai_api_key, None);

    jump_to(&mut state, SettingsField::GeminiApiKey);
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
    handle_settings_key_event(&mut state, key(KeyCode::Char('e')));
    handle_settings_key_event(&mut state, ctrl('u'));
    type_str(&mut state, "sk-new-gemini");
    handle_settings_key_event(&mut state, key(KeyCode::Enter));

    let (saved_cfg, notice) = match handle_settings_key_event(&mut state, key(KeyCode::Enter)) {
        SettingsKeyOutcome::Save(c, n) => (c, n),
        other => panic!("expected Save, got {other:?}"),
    };
    assert!(notice.contains("Settings saved"), "unexpected notice: {notice}");
    frontend
        .execute(FrontendCommand::SaveSettings { config: saved_cfg })
        .await
        .unwrap();

    let FrontendOutcome::SettingsLoaded { config: reloaded } = frontend
        .execute(FrontendCommand::LoadSettings)
        .await
        .unwrap()
    else {
        panic!("expected SettingsLoaded");
    };
    assert_eq!(reloaded.default_agent_cli, AgentCli::Agy);
    assert_eq!(reloaded.default_agent_model.as_deref(), Some("claude-opus"));
    assert_eq!(
        reloaded.project_roots,
        vec![PathBuf::from("/tmp/proj-a"), PathBuf::from("/tmp/proj-b")]
    );
    assert_eq!(reloaded.voice_provider, VoiceProvider::Gemini);
    assert!((reloaded.voice_speed - 1.25).abs() < f32::EPSILON);
    assert_eq!(reloaded.openai_api_key, None);
    assert_eq!(reloaded.gemini_api_key.as_deref(), Some("sk-new-gemini"));

    // 3. Ctrl+S saves directly even while editing
    let mut state2 = SettingsState::new(reloaded);
    jump_to(&mut state2, SettingsField::GeminiLiveVoice);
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
    assert_eq!(saved2.gemini_live_voice, "Aoede");
}

#[test]
fn settings_custom_vocabulary_editor_supports_add_edit_delete_and_validation() {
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
    let jump_to = |s: &mut SettingsState, target: SettingsField| {
        let mut steps = 0usize;
        while s.selected_field() != target {
            steps += 1;
            assert!(
                steps <= SettingsField::ALL.len(),
                "target field {target:?} not visible under voice_provider {:?}",
                s.config.voice_provider
            );
            handle_settings_key_event(s, key(KeyCode::Down));
        }
    };

    let mut cfg = AppConfig::defaults(PathBuf::from("/tmp/t.db"), PathBuf::from("/tmp/t.sock"));
    cfg.voice_provider = VoiceProvider::Gemini;
    cfg.gemini_custom_vocabulary = vec!["Kubernetes".into(), "FastAPI".into()];
    let mut state = SettingsState::new(cfg);

    // Open the custom vocabulary sub-editor
    jump_to(&mut state, SettingsField::GeminiCustomVocabulary);
    handle_settings_key_event(&mut state, key(KeyCode::Char('e')));
    assert!(state.is_vocab_editor_open());

    // Render modal to confirm it displays existing terms
    let mut terminal = Terminal::new(TestBackend::new(100, 28)).unwrap();
    terminal
        .draw(|frame| {
            let area = frame.area();
            hypersession_tui::render_settings_screen(frame, area, &state);
        })
        .unwrap();
    let rendered = buffer_text(&terminal);
    assert!(rendered.contains("Custom Vocabulary (2)"));
    assert!(rendered.contains("Kubernetes"));
    assert!(rendered.contains("FastAPI"));

    // Add a new term
    handle_settings_key_event(&mut state, key(KeyCode::Char('a')));
    assert!(state.is_vocab_typing());
    type_str(&mut state, "Hypersession");
    handle_settings_key_event(&mut state, key(KeyCode::Enter));
    assert!(!state.is_vocab_typing());
    assert_eq!(
        state.vocab_editor.as_ref().unwrap().items,
        vec!["Kubernetes", "FastAPI", "Hypersession"]
    );

    // Reject duplicate term
    handle_settings_key_event(&mut state, key(KeyCode::Char('a')));
    type_str(&mut state, "Kubernetes");
    handle_settings_key_event(&mut state, key(KeyCode::Enter));
    assert!(state.is_vocab_typing());
    assert!(
        state
            .vocab_editor
            .as_ref()
            .unwrap()
            .error
            .as_deref()
            .unwrap()
            .contains("already exists")
    );
    handle_settings_key_event(&mut state, key(KeyCode::Esc));

    // Reject comma in term
    handle_settings_key_event(&mut state, key(KeyCode::Char('a')));
    type_str(&mut state, "a,b");
    handle_settings_key_event(&mut state, key(KeyCode::Enter));
    assert!(state.is_vocab_typing());
    assert!(
        state
            .vocab_editor
            .as_ref()
            .unwrap()
            .error
            .as_deref()
            .unwrap()
            .contains("comma")
    );
    handle_settings_key_event(&mut state, key(KeyCode::Esc));

    // Edit the selected term ("Hypersession" -> "HyperSession")
    handle_settings_key_event(&mut state, key(KeyCode::Char('e')));
    handle_settings_key_event(&mut state, ctrl('u'));
    type_str(&mut state, "HyperSession");
    handle_settings_key_event(&mut state, key(KeyCode::Enter));
    assert_eq!(
        state.vocab_editor.as_ref().unwrap().items,
        vec!["Kubernetes", "FastAPI", "HyperSession"]
    );

    // Navigate up to "FastAPI" and delete it
    handle_settings_key_event(&mut state, key(KeyCode::Char('k')));
    handle_settings_key_event(&mut state, key(KeyCode::Char('d')));
    assert_eq!(
        state.vocab_editor.as_ref().unwrap().items,
        vec!["Kubernetes", "HyperSession"]
    );

    // Apply back to settings config with Enter
    handle_settings_key_event(&mut state, key(KeyCode::Enter));
    assert!(!state.is_vocab_editor_open());
    assert_eq!(
        state.config.gemini_custom_vocabulary,
        vec!["Kubernetes", "HyperSession"]
    );

    // Save notice mentions reconnect/restart
    let notice = state.save_notice();
    assert!(
        notice.contains("reconnect") || notice.contains("restart"),
        "unexpected notice: {notice}"
    );
}

#[test]
fn settings_model_field_cycles_orchestrator_presets_with_arrows() {
    let key = |code: KeyCode| KeyEvent::new(code, KeyModifiers::NONE);
    let mut cfg = AppConfig::defaults(
        PathBuf::from("/tmp/hs.db"),
        PathBuf::from("/tmp/hs.sock"),
    );
    cfg.default_agent_cli = AgentCli::Agy;
    cfg.default_agent_model = None;
    let mut state = SettingsState::new(cfg);

    while state.selected_field() != SettingsField::DefaultAgentModel {
        handle_settings_key_event(&mut state, key(KeyCode::Down));
    }

    handle_settings_key_event(&mut state, key(KeyCode::Right));
    assert_eq!(
        state.config.default_agent_model.as_deref(),
        Some("gemini-pro-orchestrator-neon")
    );

    handle_settings_key_event(&mut state, key(KeyCode::Right));
    assert_eq!(
        state.config.default_agent_model.as_deref(),
        Some("gemini-pro-orchestrator")
    );

    handle_settings_key_event(&mut state, key(KeyCode::Left));
    assert_eq!(
        state.config.default_agent_model.as_deref(),
        Some("gemini-pro-orchestrator-neon")
    );

    handle_settings_key_event(&mut state, key(KeyCode::Left));
    assert_eq!(state.config.default_agent_model, None);

    // Custom value cycles into presets with Right
    state.config.default_agent_model = Some("custom-model".into());
    handle_settings_key_event(&mut state, key(KeyCode::Right));
    assert_eq!(
        state.config.default_agent_model.as_deref(),
        Some("gemini-pro-orchestrator-neon")
    );
}

#[test]
fn tui_renders_context_window_meter_and_percentage() {
    use hypersession_core::ContextUsage;
    use hypersession_tui::format_tokens;

    assert_eq!(format_tokens(0), "0");
    assert_eq!(format_tokens(850), "850");
    assert_eq!(format_tokens(1_250), "1.2k");
    assert_eq!(format_tokens(12_000), "12k");
    assert_eq!(format_tokens(128_000), "128k");
    assert_eq!(format_tokens(1_500_000), "1.5M");

    // Empty / unavailable usage.
    let mut snap = empty_snapshot(VoiceProvider::Gemini);
    let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
    terminal
        .draw(|frame| render_snapshot(frame, &snap))
        .unwrap();
    let empty_text = buffer_text(&terminal);
    assert!(
        empty_text.contains("CTX") && empty_text.contains("—%"),
        "expected empty CTX meter:\n{empty_text}"
    );

    // Usage with limit and percentage.
    snap.status.context_usage = Some(ContextUsage {
        used_tokens: 6_000,
        limit_tokens: Some(12_000),
        prompt_tokens: 5_200,
        response_tokens: 800,
        total_tokens: 6_000,
    });
    terminal
        .draw(|frame| render_snapshot(frame, &snap))
        .unwrap();
    let with_limit = buffer_text(&terminal);
    assert!(
        with_limit.contains("6.0k / 12k") && with_limit.contains("(50%)"),
        "expected CTX usage and percentage:\n{with_limit}"
    );
    assert!(
        with_limit.contains("in:5.2k out:800"),
        "expected token breakdown:\n{with_limit}"
    );

    // Usage without limit.
    snap.status.context_usage = Some(ContextUsage {
        used_tokens: 3_400,
        limit_tokens: None,
        prompt_tokens: 3_000,
        response_tokens: 400,
        total_tokens: 3_400,
    });
    terminal
        .draw(|frame| render_snapshot(frame, &snap))
        .unwrap();
    let without_limit = buffer_text(&terminal);
    assert!(
        without_limit.contains("3.4k tokens") && without_limit.contains("(—%)"),
        "expected CTX without limit:\n{without_limit}"
    );
}

#[test]
fn settings_save_notice_reports_summarizer_changes_apply_immediately() {
    let base = AppConfig::defaults(PathBuf::from("/tmp/hs.db"), PathBuf::from("/tmp/hs.sock"));

    let mut sum_only = SettingsState::new(base.clone());
    sum_only.config.summarizer_model = "gemini-2.5-flash".into();
    let sum_notice = sum_only.save_notice();
    assert!(
        sum_notice.contains("summarizer") && sum_notice.contains("immediately"),
        "unexpected summarizer-only notice: {sum_notice}"
    );
    assert!(
        !sum_notice.contains("restart") && !sum_notice.contains("reconnect"),
        "summarizer changes must not say restart/reconnect: {sum_notice}"
    );

    let mut voice_only = SettingsState::new(base.clone());
    voice_only.config.gemini_live_voice = "Puck".into();
    let voice_notice = voice_only.save_notice();
    assert!(
        voice_notice.contains("reconnect"),
        "unexpected voice-only notice: {voice_notice}"
    );
    assert!(
        !voice_notice.contains("restart") && !voice_notice.contains("summarizer"),
        "voice-only notice should not claim summarizer requires reconnect: {voice_notice}"
    );

    let mut both = SettingsState::new(base.clone());
    both.config.summarizer_api_url = "https://api.openai.com/v1/chat/completions".into();
    both.config.openai_realtime_voice = "alloy".into();
    let both_notice = both.save_notice();
    assert!(
        both_notice.contains("summarizer")
            && both_notice.contains("immediately")
            && both_notice.contains("reconnect"),
        "unexpected combined notice: {both_notice}"
    );

    let mut gemini_key_only = SettingsState::new(base.clone());
    gemini_key_only.config.gemini_api_key = Some("gm-new".into());
    let gemini_notice = gemini_key_only.save_notice();
    let gemini_lower = gemini_notice.to_ascii_lowercase();
    assert!(
        gemini_lower.contains("summarizer")
            && gemini_lower.contains("immediately")
            && gemini_lower.contains("realtime voice")
            && gemini_lower.contains("reconnect"),
        "unexpected gemini_api_key notice: {gemini_notice}"
    );

    let mut openai_key_only = SettingsState::new(base);
    openai_key_only.config.openai_api_key = Some("oa-new".into());
    let openai_notice = openai_key_only.save_notice();
    let openai_lower = openai_notice.to_ascii_lowercase();
    assert!(
        openai_lower.contains("summarizer")
            && openai_lower.contains("immediately")
            && openai_lower.contains("realtime voice")
            && openai_lower.contains("reconnect"),
        "unexpected openai_api_key notice: {openai_notice}"
    );
}

#[test]
fn settings_renders_and_cycles_prompt_clarification_mode_with_immediate_notice() {
    use hypersession_core::PromptClarificationMode;

    let base = AppConfig::defaults(PathBuf::from("/tmp/hs.db"), PathBuf::from("/tmp/hs.sock"));
    let mut state = SettingsState::new(base.clone());
    assert!(SettingsField::PromptClarificationMode.is_enum());
    assert_eq!(
        SettingsField::PromptClarificationMode.key(),
        "prompt_clarification_mode"
    );
    assert_eq!(
        state.field_raw_value(SettingsField::PromptClarificationMode),
        "live"
    );

    state.toggle_enum(SettingsField::PromptClarificationMode);
    assert_eq!(
        state.config.prompt_clarification_mode,
        PromptClarificationMode::Supervisor
    );
    let notice = state.save_notice();
    assert!(
        notice.contains("immediately") && !notice.contains("reconnect"),
        "expected immediate live save notice, got: {notice}"
    );

    state.toggle_enum(SettingsField::PromptClarificationMode);
    assert_eq!(
        state.config.prompt_clarification_mode,
        PromptClarificationMode::Live
    );

    assert!(
        state
            .apply_field_value(SettingsField::PromptClarificationMode, "supervisor")
            .is_ok()
    );
    assert_eq!(
        state.config.prompt_clarification_mode,
        PromptClarificationMode::Supervisor
    );
    assert!(
        state
            .apply_field_value(SettingsField::PromptClarificationMode, "invalid")
            .is_err()
    );

    let frontend = FakeFrontend::new(empty_snapshot(VoiceProvider::Gemini));
    let tui_state = TuiState {
        settings: Some(state),
        ..TuiState::default()
    };
    let mut terminal = Terminal::new(TestBackend::new(110, 46)).unwrap();
    terminal
        .draw(|frame| render_snapshot_with_state(frame, &frontend.snapshot(), &tui_state))
        .unwrap();
    let text = buffer_text(&terminal);
    assert!(text.contains("prompt_clarification_mode"), "{text}");
    assert!(text.contains("supervisor"), "{text}");
}

#[test]
fn tui_renders_summarizer_state_badges() {
    use hypersession_core::ContextUsage;

    let mut snap = empty_snapshot(VoiceProvider::Gemini);
    snap.status.context_usage = Some(ContextUsage {
        used_tokens: 6_000,
        limit_tokens: Some(12_000),
        prompt_tokens: 5_200,
        response_tokens: 800,
        total_tokens: 6_000,
    });

    let cases = [
        (SummarizerState::Up, "SUM:UP"),
        (SummarizerState::Working, "SUM:WORKING"),
        (SummarizerState::Down, "SUM:DOWN"),
        (SummarizerState::Error, "SUM:ERROR"),
    ];

    for (width, check_breakdown) in [(100, true), (80, false)] {
        let mut terminal = Terminal::new(TestBackend::new(width, 24)).unwrap();
        for (state, expected) in cases {
            snap.status.summarizer_state = state;
            terminal
                .draw(|frame| render_snapshot(frame, &snap))
                .unwrap();
            let text = buffer_text(&terminal);
            assert!(
                text.contains(expected),
                "width={width} missing badge {expected}:\n{text}"
            );
            assert!(
                text.contains("CTX") && text.contains("6.0k / 12k"),
                "width={width} missing CTX meter alongside {expected}:\n{text}"
            );
            if check_breakdown {
                assert!(
                    text.contains("in:5.2k out:800"),
                    "width={width} missing token breakdown alongside {expected}:\n{text}"
                );
            }
        }
    }
}

#[test]
fn tui_agents_pane_shows_session_name_hides_cli_and_dims_branch() {
    use ratatui::style::Color;

    let mut snap = empty_snapshot(VoiceProvider::Elevenlabs);
    snap.status.focused_agent_id = Some("w-1".into());
    snap.status.agent_count = 2;

    snap.agents.push(Agent {
        id: "w-1".into(),
        cli: AgentCli::Agy,
        name: "Milou".into(),
        adopted: false,
        pid: 1001,
        proc_start_time: Some(123),
        kitty_socket: None,
        kitty_window_id: None,
        session_id: Some("conv-1".into()),
        session_name: Some("Improve TUI".into()),
        transcript_path: None,
        repo_path: PathBuf::from("/tmp/repo"),
        worktree_path: None,
        branch_name: Some("feat/auth".into()),
        model: None,
        effort: None,
        status: AgentStatus::Running,
        previous_status: None,
        attention_since: None,
        last_summary: Some("Updating layout".into()),
        needs_from_user: None,
        pending_question: None,
        last_turn_source: None,
        last_cursor: None,
        created_at: "2026-12-24T00:00:00Z".into(),
        updated_at: "2026-12-24T00:00:00Z".into(),
    });
    // Adopted agent whose name already equals its session_name should not duplicate it.
    snap.agents.push(Agent {
        id: "w-2".into(),
        cli: AgentCli::Omp,
        name: "Billing audit".into(),
        adopted: true,
        pid: 1002,
        proc_start_time: Some(456),
        kitty_socket: None,
        kitty_window_id: None,
        session_id: Some("sess-2".into()),
        session_name: Some("Billing audit".into()),
        transcript_path: None,
        repo_path: PathBuf::from("/tmp/billing"),
        worktree_path: None,
        branch_name: None,
        model: None,
        effort: None,
        status: AgentStatus::Idle,
        previous_status: None,
        attention_since: None,
        last_summary: None,
        needs_from_user: None,
        pending_question: None,
        last_turn_source: None,
        last_cursor: None,
        created_at: "2026-12-24T00:00:01Z".into(),
        updated_at: "2026-12-24T00:00:01Z".into(),
    });

    let mut terminal = Terminal::new(TestBackend::new(140, 24)).unwrap();
    terminal
        .draw(|frame| render_snapshot(frame, &snap))
        .unwrap();
    let text = buffer_text(&terminal);

    assert!(!text.contains("[agy]"), "unexpected [agy] prefix:\n{text}");
    assert!(!text.contains("[omp]"), "unexpected [omp] prefix:\n{text}");
    assert!(text.contains("🚀"), "missing running emoji:\n{text}");
    assert!(text.contains("★ Milou"), "missing expected focused Milou header:\n{text}");
    assert!(text.contains("Improve TUI"), "missing session_name inside card body:\n{text}");
    assert!(text.contains("Updating layout"), "missing summary inside card body:\n{text}");
    assert!(text.contains("[feat/auth]"), "missing branch label:\n{text}");
    assert!(text.contains("💤"), "missing idle emoji:\n{text}");
    assert!(text.contains("Billing audit"), "missing expected Billing audit card:\n{text}");
    assert_eq!(
        text.matches("Billing audit").count(),
        1,
        "session_name should not duplicate name:\n{text}"
    );

    let buf = terminal.backend().buffer();
    let needle = "[feat/auth]";
    let (x, y) = find_text_cell_origin(&terminal, needle).expect("branch [feat/auth] cell");
    let found_dark_gray = (0..needle.chars().count() as u16)
        .all(|dx| buf[(x + dx, y)].fg == Color::DarkGray);
    assert!(found_dark_gray, "branch [feat/auth] should be styled Color::DarkGray");
}

#[test]
fn settings_tui_focus_shortcut_cycles_presets_normalizes_and_rejects_invalid() {
    let cfg = AppConfig::defaults(
        PathBuf::from("/tmp/sc.db"),
        PathBuf::from("/tmp/sc.sock"),
    );
    let mut state = SettingsState::new(cfg);
    assert_eq!(state.config.tui_focus_shortcut, "super+section");

    while state.selected_field() != SettingsField::TuiFocusShortcut {
        state.move_down();
    }

    // Cycle presets with Right/Left.
    let _ = handle_settings_key_event(&mut state, KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    assert_eq!(state.config.tui_focus_shortcut, "super+home");
    let _ = handle_settings_key_event(&mut state, KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    assert_eq!(state.config.tui_focus_shortcut, "super+section");

    // Inline edit normalizes "super+§" to "super+section".
    state.editing = Some("SUPER + §".to_string());
    let _ = handle_settings_key_event(&mut state, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(state.config.tui_focus_shortcut, "super+section");
    assert_eq!(state.error, None);

    // Invalid shortcut keeps editing open and shows an inline error.
    state.editing = Some("bogus+key".to_string());
    let _ = handle_settings_key_event(&mut state, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(state.editing.is_some());
    assert!(state.error.as_deref().unwrap_or("").contains("unknown shortcut modifier"));
    let _ = handle_settings_key_event(&mut state, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(state.editing.is_none());

    // Valid custom shortcut saves cleanly.
    state.editing = Some("alt+h".to_string());
    let _ = handle_settings_key_event(&mut state, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(state.config.tui_focus_shortcut, "alt+h");
    match handle_settings_key_event(&mut state, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)) {
        SettingsKeyOutcome::Save(saved, notice) => {
            assert_eq!(saved.tui_focus_shortcut, "alt+h");
            assert!(notice.contains("Settings saved"));
        }
        other => panic!("expected Save, got {other:?}"),
    }
}

#[test]
fn tui_renders_interrupted_badge_and_prior_status_when_space_permits() {
    use ratatui::style::{Color, Modifier};

    let mut snap = empty_snapshot(VoiceProvider::Elevenlabs);
    snap.status.agent_count = 1;
    snap.status.attention_count = 1;
    snap.agents.push(Agent {
        id: "w-int".into(),
        cli: AgentCli::Omp,
        name: "Gizmo".into(),
        adopted: false,
        pid: 2020,
        proc_start_time: Some(100),
        kitty_socket: None,
        kitty_window_id: None,
        session_id: Some("sess-int".into()),
        session_name: None,
        transcript_path: None,
        repo_path: PathBuf::from("/tmp/repo"),
        worktree_path: None,
        branch_name: Some("fix/crash".into()),
        model: None,
        effort: None,
        status: AgentStatus::Interrupted,
        previous_status: Some(AgentStatus::Running),
        attention_since: None,
        last_summary: Some("Mid refactor".into()),
        needs_from_user: Some("Restore or archive".into()),
        pending_question: None,
        last_turn_source: None,
        last_cursor: None,
        created_at: "2026-12-24T00:00:00Z".into(),
        updated_at: "2026-12-24T00:00:00Z".into(),
    });
    snap.attention.push(AttentionItem {
        id: "a-int".into(),
        agent_id: "w-int".into(),
        agent_name: "Gizmo".into(),
        reason: AttentionReason::Interrupted,
        summary: "Stopped unexpectedly".into(),
        needs_from_user: Some("Restore or archive".into()),
        created_at: "2026-12-24T00:00:01Z".into(),
        updated_at: "2026-12-24T00:00:01Z".into(),
    });

    // Wide terminal shows both INTERRUPTED badge (bold magenta) and prior status.
    let mut wide = Terminal::new(TestBackend::new(140, 24)).unwrap();
    wide.draw(|frame| render_snapshot(frame, &snap)).unwrap();
    let wide_text = buffer_text(&wide);
    assert!(wide_text.contains("🛑"), "missing interrupted emoji:\n{wide_text}");
    assert!(
        wide_text.contains("INTERRUPTED"),
        "missing INTERRUPTED badge:\n{wide_text}"
    );
    assert!(
        wide_text.contains("was running"),
        "missing prior status 'was running':\n{wide_text}"
    );
    assert!(
        wide_text.contains("↳ Restore or archive"),
        "missing needs_from_user line:\n{wide_text}"
    );
    assert!(
        !wide_text.contains("Attention Queue"),
        "unexpected separate Attention Queue pane:\n{wide_text}"
    );

    let buf = wide.backend().buffer();
    let (x, y) = find_text_cell_origin(&wide, "INTERRUPTED").expect("INTERRUPTED badge cell");
    let badge_styled = (0.."INTERRUPTED".len() as u16).all(|dx| {
        let cell = &buf[(x + dx, y)];
        cell.fg == Color::Magenta && cell.modifier.contains(Modifier::BOLD)
    });
    assert!(
        badge_styled,
        "INTERRUPTED badge should be bold Color::Magenta"
    );

    // Narrow terminal keeps INTERRUPTED badge and omits prior status when tight.
    let mut narrow = Terminal::new(TestBackend::new(36, 24)).unwrap();
    narrow.draw(|frame| render_snapshot(frame, &snap)).unwrap();
    let narrow_text = buffer_text(&narrow);
    assert!(
        narrow_text.contains("INTERRUPTED"),
        "narrow terminal should still show INTERRUPTED:\n{narrow_text}"
    );
    assert!(
        !narrow_text.contains("was running"),
        "narrow terminal should omit prior status when space does not permit:\n{narrow_text}"
    );
}

#[tokio::test]
async fn tui_recovery_keybindings_and_footer_hints() {
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE)),
        KeyAction::RestoreSelectedAgent
    );
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Char('R'), KeyModifiers::SHIFT)),
        KeyAction::RestoreAllInterrupted
    );
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Char('R'), KeyModifiers::NONE)),
        KeyAction::RestoreAllInterrupted
    );
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)),
        KeyAction::ArchiveSelectedAgent
    );

    let snap = empty_snapshot(VoiceProvider::Elevenlabs);
    let frontend = FakeFrontend::new(snap.clone());
    let mut terminal = Terminal::new(TestBackend::new(140, 24)).unwrap();
    terminal
        .draw(|frame| render_snapshot(frame, &snap))
        .unwrap();
    let text = buffer_text(&terminal);
    assert!(text.contains("r:restore"), "footer missing r:restore:\n{text}");
    assert!(
        text.contains("R:restore all"),
        "footer missing R:restore all:\n{text}"
    );
    assert!(text.contains("x:archive"), "footer missing x:archive:\n{text}");

    // Verify recovery commands execute cleanly through RuntimeFrontend.
    frontend
        .execute(FrontendCommand::RestoreAgent {
            agent_id: "w-1".into(),
            resume_turn: None,
            prompt: None,
            focus: true,
        })
        .await
        .unwrap();
    frontend
        .execute(FrontendCommand::RestoreAllAgents {
            resume_turn: None,
            prompt: None,
        })
        .await
        .unwrap();
    frontend
        .execute(FrontendCommand::ArchiveAgent {
            agent_id: "w-1".into(),
            force: false,
        })
        .await
        .unwrap();
    assert_eq!(
        frontend.recorded_commands(),
        vec![
            FrontendCommand::RestoreAgent {
                agent_id: "w-1".into(),
                resume_turn: None,
                prompt: None,
                focus: true,
            },
            FrontendCommand::RestoreAllAgents {
                resume_turn: None,
                prompt: None,
            },
            FrontendCommand::ArchiveAgent {
                agent_id: "w-1".into(),
                force: false,
            },
        ]
    );
}

#[tokio::test]
async fn focus_lost_event_dispatches_tui_focus_lost_command() {
    let frontend = FakeFrontend::new(empty_snapshot(VoiceProvider::Openai));

    // FocusGained should NOT clear the remembered target.
    handle_terminal_event(&Event::FocusGained, &frontend)
        .await
        .unwrap();
    assert!(frontend.recorded_commands().is_empty());

    // FocusLost must dispatch FrontendCommand::TuiFocusLost through RuntimeFrontend.
    handle_terminal_event(&Event::FocusLost, &frontend)
        .await
        .unwrap();
    assert_eq!(
        frontend.recorded_commands(),
        vec![FrontendCommand::TuiFocusLost]
    );
}

fn make_agent(
    id: &str,
    name: &str,
    status: AgentStatus,
    attention_since: Option<&str>,
    created_at: &str,
    last_summary: Option<&str>,
    needs_from_user: Option<&str>,
) -> Agent {
    Agent {
        id: id.into(),
        cli: AgentCli::Omp,
        name: name.into(),
        adopted: true,
        pid: 1000,
        proc_start_time: Some(100),
        kitty_socket: None,
        kitty_window_id: None,
        session_id: None,
        session_name: None,
        transcript_path: None,
        repo_path: PathBuf::from("/tmp/repo"),
        worktree_path: None,
        branch_name: Some("main".into()),
        model: None,
        effort: None,
        status,
        previous_status: None,
        attention_since: attention_since.map(str::to_string),
        last_summary: last_summary.map(str::to_string),
        needs_from_user: needs_from_user.map(str::to_string),
        pending_question: None,
        last_turn_source: None,
        last_cursor: None,
        created_at: created_at.into(),
        updated_at: created_at.into(),
    }
}

fn find_text_cell_origin(terminal: &Terminal<TestBackend>, needle: &str) -> Option<(u16, u16)> {
    find_text_cell_origin_below(terminal, needle, 0)
}

fn find_text_cell_origin_below(
    terminal: &Terminal<TestBackend>,
    needle: &str,
    min_y: u16,
) -> Option<(u16, u16)> {
    let chars: Vec<char> = needle.chars().collect();
    if chars.is_empty() {
        return None;
    }
    let buf = terminal.backend().buffer();
    let max_x = buf.area.width.saturating_sub(chars.len() as u16);
    for y in min_y..buf.area.height {
        for x in 0..=max_x {
            let mut matched = true;
            for (i, ch) in chars.iter().enumerate() {
                if buf[(x + i as u16, y)].symbol().chars().next() != Some(*ch)
                    || buf[(x + i as u16, y)].symbol().chars().count() != 1
                {
                    matched = false;
                    break;
                }
            }
            if matched {
                return Some((x, y));
            }
        }
    }
    None
}

fn find_row_of(terminal: &Terminal<TestBackend>, needle: &str) -> Option<u16> {
    let buf = terminal.backend().buffer();
    for y in 0..buf.area.height {
        let row: String = (0..buf.area.width)
            .map(|x| buf[(x, y)].symbol())
            .collect();
        if row.contains(needle) {
            return Some(y);
        }
    }
    None
}

#[test]
fn tui_unified_agents_pane_is_full_width_priority_ordered_and_color_unified() {
    use ratatui::style::{Color, Modifier};

    let mut snap = empty_snapshot(VoiceProvider::Openai);
    // Intentionally insert in scrambled / reverse order to verify sorting.
    snap.agents = vec![
        make_agent("a-idle", "IdleOne", AgentStatus::Idle, Some("2026-12-24T00:05:00Z"), "2026-12-24T00:00:06Z", None, None),
        make_agent("a-run", "RunOne", AgentStatus::Running, None, "2026-12-24T00:00:05Z", None, None),
        make_agent("a-comp", "DoneOne", AgentStatus::Completed, Some("2026-12-24T00:04:00Z"), "2026-12-24T00:00:04Z", None, None),
        make_agent("a-int", "IntOne", AgentStatus::Interrupted, Some("2026-12-24T00:03:00Z"), "2026-12-24T00:00:03Z", None, None),
        make_agent("a-fail", "FailOne", AgentStatus::Failed, Some("2026-12-24T00:02:00Z"), "2026-12-24T00:00:02Z", None, None),
        make_agent("a-need-late", "NeedLate", AgentStatus::NeedsInput, Some("2026-12-24T00:01:30Z"), "2026-12-24T00:00:01Z", None, None),
        make_agent("a-need-early", "NeedEarly", AgentStatus::NeedsInput, Some("2026-12-24T00:01:00Z"), "2026-12-24T00:00:09Z", None, None),
    ];
    snap.status.agent_count = 7;
    // All non-Running, non-Archived agents are queued (6 of 7).
    snap.status.attention_count = 6;

    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
    terminal.draw(|frame| render_snapshot(frame, &snap)).unwrap();
    let rendered = buffer_text(&terminal);

    // 60% / 40% side-by-side split: Agents on left (0..72), Orchestrator on right (72..120).
    assert!(!rendered.contains("Attention Queue"), "unexpected Attention Queue pane:\n{rendered}");
    assert!(rendered.contains("A:7"), "missing A:7 counter:\n{rendered}");
    assert!(rendered.contains("Q:6"), "missing Q:6 counter:\n{rendered}");
    assert!(rendered.contains("Agents (7)"), "missing Agents (7) title:\n{rendered}");
    assert!(
        rendered.contains("🚀") && rendered.contains("1 running"),
        "missing running count:\n{rendered}"
    );

    let header_row = find_row_of(&terminal, "Agents (7)").expect("Agents title row");
    let orch_header_row = find_row_of(&terminal, "Orchestrator (0)").expect("Orchestrator title row");
    assert_eq!(header_row, orch_header_row, "Agents and Orchestrator should share the top row");
    let buf = terminal.backend().buffer();
    assert_eq!(buf[(0, header_row)].symbol(), "╭", "Agents pane should start at x=0");
    assert_eq!(buf[(71, header_row)].symbol(), "╮", "Agents pane should end at x=71 (60%)");
    assert_eq!(buf[(72, header_row)].symbol(), "╭", "Orchestrator pane should start at x=72 (40%)");
    assert_eq!(buf[(119, header_row)].symbol(), "╮", "Orchestrator pane should end at x=119");

    // Verify all 6 status emojis are present.
    for emoji in ["🔔", "❌", "🛑", "✅", "🚀", "💤"] {
        assert!(rendered.contains(emoji), "missing status emoji {emoji}:\n{rendered}");
    }

    // Verify exact 2-column priority grid ordering.
    let (ne_x, ne_y) = find_text_cell_origin(&terminal, "NeedEarly").expect("NeedEarly");
    let (nl_x, nl_y) = find_text_cell_origin(&terminal, "NeedLate").expect("NeedLate");
    let (fo_x, fo_y) = find_text_cell_origin(&terminal, "FailOne").expect("FailOne");
    let (io_x, io_y) = find_text_cell_origin(&terminal, "IntOne").expect("IntOne");
    let (do_x, do_y) = find_text_cell_origin(&terminal, "DoneOne").expect("DoneOne");
    let (ro_x, ro_y) = find_text_cell_origin(&terminal, "RunOne").expect("RunOne");
    let (_id_x, id_y) = find_text_cell_origin(&terminal, "IdleOne").expect("IdleOne");

    assert_eq!(ne_y, nl_y, "NeedEarly and NeedLate should share row 0");
    assert!(ne_x < nl_x, "NeedEarly should be left of NeedLate");
    assert_eq!(fo_y, io_y, "FailOne and IntOne should share row 1");
    assert!(fo_x < io_x, "FailOne should be left of IntOne");
    assert_eq!(do_y, ro_y, "DoneOne and RunOne should share row 2");
    assert!(do_x < ro_x, "DoneOne should be left of RunOne");
    assert!(ne_y < fo_y && fo_y < do_y && do_y < id_y, "rows should increase vertically");

    // Verify selected card uses thick bold Cyan border; unselected cards use urgency-colored rounded borders.
    let sel_corner = &buf[(2, ne_y)];
    assert_eq!(sel_corner.symbol(), "┏", "selected card should have thick border");
    assert_eq!(sel_corner.fg, Color::Cyan);
    assert!(sel_corner.modifier.contains(Modifier::BOLD));

    let right_col_x = 36;
    assert_eq!(buf[(right_col_x, nl_y)].symbol(), "╭");
    assert_eq!(buf[(right_col_x, nl_y)].fg, Color::Yellow);

    assert_eq!(buf[(2, fo_y)].symbol(), "╭");
    assert_eq!(buf[(2, fo_y)].fg, Color::Red);

    assert_eq!(buf[(right_col_x, io_y)].symbol(), "╭");
    assert_eq!(buf[(right_col_x, io_y)].fg, Color::Magenta);
    let (int_x, int_y) = find_text_cell_origin(&terminal, "INTERRUPTED").expect("INTERRUPTED badge");
    assert_eq!(buf[(int_x, int_y)].fg, Color::Magenta);
    assert!(buf[(int_x, int_y)].modifier.contains(Modifier::BOLD));

    assert_eq!(buf[(2, do_y)].symbol(), "╭");
    assert_eq!(buf[(2, do_y)].fg, Color::Cyan);

    assert_eq!(buf[(right_col_x, ro_y)].symbol(), "╭");
    assert_eq!(buf[(right_col_x, ro_y)].fg, Color::Green);

    assert_eq!(buf[(2, id_y)].symbol(), "╭");
    assert_eq!(buf[(2, id_y)].fg, Color::DarkGray);
}

#[test]
fn tui_narrow_terminal_falls_back_to_vertical_layout() {
    let mut snap = empty_snapshot(VoiceProvider::Openai);
    snap.agents = vec![
        make_agent("a-1", "Alpha", AgentStatus::Running, None, "2026-12-24T00:00:01Z", None, None),
        make_agent("a-2", "Beta", AgentStatus::Idle, None, "2026-12-24T00:00:02Z", None, None),
    ];
    snap.status.agent_count = 2;

    let mut terminal = Terminal::new(TestBackend::new(80, 30)).unwrap();
    terminal.draw(|frame| render_snapshot(frame, &snap)).unwrap();
    let rendered = buffer_text(&terminal);

    let agents_row = find_row_of(&terminal, "Agents (2)").expect("Agents title row");
    let orch_row = find_row_of(&terminal, "Orchestrator (0)").expect("Orchestrator title row");
    assert!(
        agents_row < orch_row,
        "narrow terminal should stack Agents above Orchestrator:\n{rendered}"
    );
    let buf = terminal.backend().buffer();
    assert_eq!(buf[(0, agents_row)].symbol(), "╭");
    assert_eq!(buf[(79, agents_row)].symbol(), "╮");
    assert_eq!(buf[(0, orch_row)].symbol(), "╭");
    assert_eq!(buf[(79, orch_row)].symbol(), "╮");
}

#[test]
fn tui_agents_card_grid_scrolls_to_keep_selected_card_visible() {
    let mut snap = empty_snapshot(VoiceProvider::Openai);
    for i in 0..10 {
        snap.agents.push(make_agent(
            &format!("a-{i:02}"),
            &format!("Agent{i:02}"),
            AgentStatus::Running,
            None,
            &format!("2026-12-24T00:00:{i:02}Z"),
            Some("Working on tasks"),
            None,
        ));
    }
    snap.status.agent_count = 10;

    let mut state = TuiState::default();
    for _ in 0..9 {
        state.move_down(snap.agents.len());
    }
    assert_eq!(state.selected_agent_id(&snap), Some("a-09"));

    let mut terminal = Terminal::new(TestBackend::new(120, 20)).unwrap();
    terminal
        .draw(|frame| render_snapshot_with_state(frame, &snap, &state))
        .unwrap();
    let rendered = buffer_text(&terminal);
    assert!(
        rendered.contains("Agent09"),
        "expected selected last card Agent09 to be visible:\n{rendered}"
    );
    assert!(rendered.contains("┏"), "expected thick selection border:\n{rendered}");
    assert!(rendered.contains("▸"), "expected selection arrow:\n{rendered}");
    assert!(
        !rendered.contains("Agent00"),
        "expected first card Agent00 to be scrolled out:\n{rendered}"
    );
}

#[test]
fn tui_selection_follows_priority_order_and_clamps_on_reorder() {
    let mut snap = empty_snapshot(VoiceProvider::Openai);
    snap.agents = vec![
        make_agent("w-run", "Runner", AgentStatus::Running, None, "2026-12-24T00:00:01Z", None, None),
        make_agent("w-idle", "Idler", AgentStatus::Idle, Some("2026-12-24T00:02:00Z"), "2026-12-24T00:00:02Z", None, None),
        make_agent("w-need", "Blocker", AgentStatus::NeedsInput, Some("2026-12-24T00:01:00Z"), "2026-12-24T00:00:03Z", None, None),
    ];

    let mut state = TuiState::default();
    assert_eq!(state.selected_agent_id(&snap), Some("w-need"));
    assert_eq!(state.selected_agent(&snap).map(|a| a.name.as_str()), Some("Blocker"));

    state.move_down(snap.agents.len());
    assert_eq!(state.selected_agent_id(&snap), Some("w-run"));

    state.move_down(snap.agents.len());
    assert_eq!(state.selected_agent_id(&snap), Some("w-idle"));

    // Simulate status change & removal so the list shrinks and reorders.
    snap.agents.retain(|a| a.id != "w-idle");
    snap.agents.iter_mut().find(|a| a.id == "w-need").unwrap().status = AgentStatus::Completed;
    state.clamp(snap.agents.len());
    assert_eq!(state.selected_agent_id(&snap), Some("w-run"));

    state.move_up(snap.agents.len());
    assert_eq!(state.selected_agent_id(&snap), Some("w-need"));
}

#[test]
fn tui_wraps_long_summary_and_needs_from_user_in_full_width_pane() {
    let mut snap = empty_snapshot(VoiceProvider::Openai);
    let long_summary = "Refactored authentication token refresh pipeline across daemon handlers and verified integration tests without regressions across workspace crates";
    let needs = "Please confirm whether legacy refresh tokens should be revoked immediately on deploy";
    snap.agents.push(make_agent(
        "w-wrap",
        "AuthWrap",
        AgentStatus::NeedsInput,
        Some("2026-12-24T00:01:00Z"),
        "2026-12-24T00:00:01Z",
        Some(long_summary),
        Some(needs),
    ));
    snap.status.agent_count = 1;
    snap.status.attention_count = 1;

    let mut terminal = Terminal::new(TestBackend::new(72, 24)).unwrap();
    terminal.draw(|frame| render_snapshot(frame, &snap)).unwrap();
    let rendered = buffer_text(&terminal);

    // Every word of both the summary and needs_from_user should appear without horizontal clipping.
    for word in long_summary.split_whitespace() {
        assert!(rendered.contains(word), "missing wrapped summary word '{word}':\n{rendered}");
    }
    assert!(rendered.contains("↳ Please confirm"), "missing ↳ needs_from_user prefix:\n{rendered}");
    for word in needs.split_whitespace() {
        assert!(rendered.contains(word), "missing wrapped needs word '{word}':\n{rendered}");
    }

    // Confirm summary wraps onto multiple rows (first word row < last word row).
    let first_summary_row = find_row_of(&terminal, "Refactored").expect("first summary word");
    let last_summary_row = find_row_of(&terminal, "workspace crates").expect("last summary word");
    assert!(
        first_summary_row < last_summary_row,
        "expected long summary to wrap across multiple rows:\n{rendered}"
    );
}

#[tokio::test]
async fn tui_priority_reordered_actions_enter_r_shift_r_and_x_target_selected_agent() {
    let mut snap = empty_snapshot(VoiceProvider::Openai);
    // Insertion order: [Idle, Interrupted, NeedsInput].
    // Priority order:  [NeedsInput (w-need), Interrupted (w-int), Idle (w-idle)].
    snap.agents = vec![
        make_agent("w-idle", "Idler", AgentStatus::Idle, Some("2026-12-24T00:03:00Z"), "2026-12-24T00:00:01Z", None, None),
        make_agent("w-int", "Stopped", AgentStatus::Interrupted, Some("2026-12-24T00:02:00Z"), "2026-12-24T00:00:02Z", None, None),
        make_agent("w-need", "Blocker", AgentStatus::NeedsInput, Some("2026-12-24T00:01:00Z"), "2026-12-24T00:00:03Z", None, None),
    ];
    let frontend = FakeFrontend::new(snap.clone());
    let mut state = TuiState::default();

    // Index 0 in priority order is w-need (last in raw insertion order).
    assert!(!dispatch_main_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &snap, &mut state, &frontend, 16).await);
    // `r` on a non-Interrupted selected Agent sets a notice and emits no command.
    assert!(!dispatch_main_key_event(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE), &snap, &mut state, &frontend, 16).await);
    assert_eq!(state.status_notice.as_deref(), Some("Blocker is not interrupted"));

    // Move down to index 1 in priority order: w-int (Interrupted).
    assert!(!dispatch_main_key_event(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), &snap, &mut state, &frontend, 16).await);
    assert!(!dispatch_main_key_event(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE), &snap, &mut state, &frontend, 16).await);
    assert!(!dispatch_main_key_event(KeyEvent::new(KeyCode::Char('R'), KeyModifiers::SHIFT), &snap, &mut state, &frontend, 16).await);

    // Move down to index 2 in priority order: w-idle (first in raw insertion order).
    assert!(!dispatch_main_key_event(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), &snap, &mut state, &frontend, 16).await);
    assert!(!dispatch_main_key_event(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE), &snap, &mut state, &frontend, 16).await);

    assert_eq!(
        frontend.recorded_commands(),
        vec![
            FrontendCommand::SwitchFocus {
                agent_id: "w-need".into(),
            },
            FrontendCommand::RestoreAgent {
                agent_id: "w-int".into(),
                resume_turn: None,
                prompt: None,
                focus: true,
            },
            FrontendCommand::RestoreAllAgents {
                resume_turn: None,
                prompt: None,
            },
            FrontendCommand::ArchiveAgent {
                agent_id: "w-idle".into(),
                force: false,
            },
        ]
    );
}

#[test]
fn settings_inline_cycling_covers_enums_speed_and_all_option_fields() {
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let jump_to = |s: &mut SettingsState, target: SettingsField| {
        let mut steps = 0usize;
        while s.selected_field() != target {
            steps += 1;
            assert!(
                steps <= SettingsField::ALL.len(),
                "target field {target:?} not visible under voice_provider {:?}",
                s.config.voice_provider
            );
            handle_settings_key_event(s, key(KeyCode::Down));
        }
    };

    let cfg = AppConfig::defaults(PathBuf::from("/tmp/opt.db"), PathBuf::from("/tmp/opt.sock"));
    let mut state = SettingsState::new(cfg);

    // VoiceProvider cycles forward and backward with Left/Right and h/l.
    jump_to(&mut state, SettingsField::VoiceProvider);
    assert_eq!(state.config.voice_provider, VoiceProvider::Elevenlabs);
    handle_settings_key_event(&mut state, key(KeyCode::Right));
    assert_eq!(state.config.voice_provider, VoiceProvider::Openai);
    handle_settings_key_event(&mut state, key(KeyCode::Char('l')));
    assert_eq!(state.config.voice_provider, VoiceProvider::Gemini);
    handle_settings_key_event(&mut state, key(KeyCode::Left));
    assert_eq!(state.config.voice_provider, VoiceProvider::Openai);
    handle_settings_key_event(&mut state, key(KeyCode::Char('h')));
    assert_eq!(state.config.voice_provider, VoiceProvider::Elevenlabs);
    handle_settings_key_event(&mut state, key(KeyCode::Left));
    assert_eq!(state.config.voice_provider, VoiceProvider::Gemini);

    // VoiceSpeed (OpenAI-only) steps by 0.05 with arrows, h/l, and +/-, and clamps at [0.25, 1.5].
    state.config.voice_provider = VoiceProvider::Openai;
    state.selected_index = 0;
    jump_to(&mut state, SettingsField::VoiceSpeed);
    assert!((state.config.voice_speed - 1.15).abs() < 0.001);
    handle_settings_key_event(&mut state, key(KeyCode::Right));
    assert!((state.config.voice_speed - 1.20).abs() < 0.001);
    handle_settings_key_event(&mut state, key(KeyCode::Char('+')));
    assert!((state.config.voice_speed - 1.25).abs() < 0.001);
    handle_settings_key_event(&mut state, key(KeyCode::Left));
    assert!((state.config.voice_speed - 1.20).abs() < 0.001);
    handle_settings_key_event(&mut state, key(KeyCode::Char('-')));
    assert!((state.config.voice_speed - 1.15).abs() < 0.001);
    state.config.voice_speed = 1.48;
    handle_settings_key_event(&mut state, key(KeyCode::Right));
    assert!((state.config.voice_speed - 1.50).abs() < 0.001);
    state.config.voice_speed = 0.27;
    handle_settings_key_event(&mut state, key(KeyCode::Left));
    assert!((state.config.voice_speed - 0.25).abs() < 0.001);

    // Shared and ElevenLabs option-based fields cycle forward to a different value and back.
    state.config.voice_provider = VoiceProvider::Elevenlabs;
    state.selected_index = 0;
    let shared_and_el = [
        SettingsField::VoiceIdleSleepMs,
        SettingsField::ElevenlabsRealtimeModel,
        SettingsField::ElevenlabsRealtimeVoice,
        SettingsField::ElevenlabsLanguage,
        SettingsField::ElevenlabsTurnEagerness,
        SettingsField::ElevenlabsApiBaseUrl,
        SettingsField::SummarizerApiUrl,
        SettingsField::SummarizerModel,
    ];
    for field in shared_and_el {
        assert!(field.has_options(), "expected options on {field:?}");
        jump_to(&mut state, field);
        let initial = state.field_raw_value(field);
        handle_settings_key_event(&mut state, key(KeyCode::Right));
        let next = state.field_raw_value(field);
        assert_ne!(next, initial, "Right did not change {field:?}");
        handle_settings_key_event(&mut state, key(KeyCode::Left));
        assert_eq!(state.field_raw_value(field), initial, "Left did not restore {field:?}");
    }

    // OpenAI option-based fields.
    state.config.voice_provider = VoiceProvider::Openai;
    state.selected_index = 0;
    for field in [
        SettingsField::OpenaiRealtimeModel,
        SettingsField::OpenaiRealtimeVoice,
    ] {
        assert!(field.has_options(), "expected options on {field:?}");
        jump_to(&mut state, field);
        let initial = state.field_raw_value(field);
        handle_settings_key_event(&mut state, key(KeyCode::Right));
        let next = state.field_raw_value(field);
        assert_ne!(next, initial, "Right did not change {field:?}");
        handle_settings_key_event(&mut state, key(KeyCode::Left));
        assert_eq!(state.field_raw_value(field), initial, "Left did not restore {field:?}");
    }

    // Gemini option-based fields (including GeminiVadSilenceDurationMs).
    state.config.voice_provider = VoiceProvider::Gemini;
    state.selected_index = 0;
    for field in [
        SettingsField::GeminiLiveModel,
        SettingsField::GeminiLiveVoice,
        SettingsField::GeminiLanguage,
        SettingsField::GeminiThinkingLevel,
        SettingsField::GeminiVadSilenceDurationMs,
    ] {
        assert!(field.has_options(), "expected options on {field:?}");
        jump_to(&mut state, field);
        let initial = state.field_raw_value(field);
        handle_settings_key_event(&mut state, key(KeyCode::Right));
        let next = state.field_raw_value(field);
        assert_ne!(next, initial, "Right did not change {field:?}");
        handle_settings_key_event(&mut state, key(KeyCode::Left));
        assert_eq!(state.field_raw_value(field), initial, "Left did not restore {field:?}");
    }
    // GeminiApiBaseUrl has a single default preset and stays open for custom override.
    assert!(SettingsField::GeminiApiBaseUrl.has_options());
}

#[test]
fn settings_option_picker_modal_selects_cancels_customizes_and_saves() {
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
    let jump_to = |s: &mut SettingsState, target: SettingsField| {
        let mut steps = 0usize;
        while s.selected_field() != target {
            steps += 1;
            assert!(
                steps <= SettingsField::ALL.len(),
                "target field {target:?} not visible under voice_provider {:?}",
                s.config.voice_provider
            );
            handle_settings_key_event(s, key(KeyCode::Down));
        }
    };

    let mut cfg = AppConfig::defaults(PathBuf::from("/tmp/pick.db"), PathBuf::from("/tmp/pick.sock"));
    cfg.voice_provider = VoiceProvider::Gemini;
    let mut state = SettingsState::new(cfg);
    jump_to(&mut state, SettingsField::GeminiLiveModel);
    assert_eq!(state.config.gemini_live_model, "gemini-live-1");

    // Space opens the option picker with the current option pre-selected.
    handle_settings_key_event(&mut state, key(KeyCode::Char(' ')));
    assert!(state.is_option_picker_open());
    assert!(state.is_editing());
    let picker = state.option_picker.as_ref().unwrap();
    assert_eq!(picker.field, SettingsField::GeminiLiveModel);
    assert_eq!(picker.selected, 0);

    // Render settings screen + picker modal + footer hints.
    let frontend = FakeFrontend::new(empty_snapshot(VoiceProvider::Gemini));
    let tui_state = TuiState {
        settings: Some(state.clone()),
        ..TuiState::default()
    };
    let mut terminal = Terminal::new(TestBackend::new(110, 32)).unwrap();
    terminal
        .draw(|frame| render_snapshot_with_state(frame, &frontend.snapshot(), &tui_state))
        .unwrap();
    let rendered = buffer_text(&terminal);
    assert!(rendered.contains("Select gemini_live_model"), "{rendered}");
    assert!(rendered.contains("gemini-live-1 (default)"), "{rendered}");
    assert!(rendered.contains("Custom value..."), "{rendered}");
    assert!(rendered.contains("Enter:select"), "{rendered}");
    assert!(rendered.contains("e:custom"), "{rendered}");

    // Navigate down and Esc cancels without changing value.
    handle_settings_key_event(&mut state, key(KeyCode::Char('j')));
    handle_settings_key_event(&mut state, key(KeyCode::Esc));
    assert!(!state.is_option_picker_open());
    assert_eq!(state.config.gemini_live_model, "gemini-live-1");

    // Reopen, move down to second option, press Enter to apply.
    handle_settings_key_event(&mut state, key(KeyCode::Char(' ')));
    handle_settings_key_event(&mut state, key(KeyCode::Char('j')));
    handle_settings_key_event(&mut state, key(KeyCode::Enter));
    assert!(!state.is_option_picker_open());
    assert_eq!(
        state.config.gemini_live_model,
        "gemini-2.5-flash-native-audio-preview-12-2025"
    );

    // Reopen and navigate to "Custom value..." to enter free-text editing.
    handle_settings_key_event(&mut state, key(KeyCode::Char(' ')));
    for _ in 0..4 {
        handle_settings_key_event(&mut state, key(KeyCode::Down));
    }
    handle_settings_key_event(&mut state, key(KeyCode::Enter));
    assert!(!state.is_option_picker_open());
    assert!(state.editing.is_some());
    handle_settings_key_event(&mut state, key(KeyCode::Esc));

    // Reopen and press 'e' to jump straight into custom inline editing.
    handle_settings_key_event(&mut state, key(KeyCode::Char(' ')));
    handle_settings_key_event(&mut state, key(KeyCode::Char('e')));
    assert!(!state.is_option_picker_open());
    assert!(state.editing.is_some());
    handle_settings_key_event(&mut state, key(KeyCode::Esc));

    // Reopen, move down to third option, press Ctrl+S to apply and save directly.
    handle_settings_key_event(&mut state, key(KeyCode::Char(' ')));
    handle_settings_key_event(&mut state, key(KeyCode::Down));
    match handle_settings_key_event(&mut state, ctrl('s')) {
        SettingsKeyOutcome::Save(saved, notice) => {
            assert_eq!(
                saved.gemini_live_model,
                "gemini-2.5-flash-preview-native-audio-dialog"
            );
            assert!(notice.contains("reconnect"), "unexpected notice: {notice}");
        }
        other => panic!("expected Save, got {other:?}"),
    }
}

#[test]
fn settings_gemini_vad_silence_duration_option_picker_and_save() {
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let ctrl = |ch| KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL);
    let jump_to = |s: &mut SettingsState, target: SettingsField| {
        let mut steps = 0usize;
        while s.selected_field() != target {
            steps += 1;
            assert!(
                steps <= SettingsField::ALL.len(),
                "target field {target:?} not visible under voice_provider {:?}",
                s.config.voice_provider
            );
            handle_settings_key_event(s, key(KeyCode::Down));
        }
    };
    let mut cfg = AppConfig::defaults(PathBuf::from("/tmp/vad.db"), PathBuf::from("/tmp/vad.sock"));
    cfg.voice_provider = VoiceProvider::Gemini;
    let mut state = SettingsState::new(cfg);
    jump_to(&mut state, SettingsField::GeminiVadSilenceDurationMs);
    assert_eq!(state.config.gemini_vad_silence_duration_ms, 1_000);

    // Space opens picker at "1000" (index 2: 500, 700, 1000, 1200, 1500, 1800, 2500).
    handle_settings_key_event(&mut state, key(KeyCode::Char(' ')));
    assert!(state.is_option_picker_open());
    let picker = state.option_picker.as_ref().unwrap();
    assert_eq!(picker.field, SettingsField::GeminiVadSilenceDurationMs);
    assert_eq!(picker.selected, 2);

    // Move up to "700" and save directly with Ctrl+S.
    handle_settings_key_event(&mut state, key(KeyCode::Up));
    match handle_settings_key_event(&mut state, ctrl('s')) {
        SettingsKeyOutcome::Save(saved, notice) => {
            assert_eq!(saved.gemini_vad_silence_duration_ms, 700);
            assert!(notice.contains("reconnect"), "unexpected notice: {notice}");
        }
        other => panic!("expected Save, got {other:?}"),
    }
}

#[test]
fn settings_tab_and_backtab_jump_across_all_sections_and_footer_updates() {
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let cfg = AppConfig::defaults(PathBuf::from("/tmp/sec.db"), PathBuf::from("/tmp/sec.sock"));
    let mut state = SettingsState::new(cfg);

    assert_eq!(state.selected_field(), SettingsField::DefaultAgentCli);

    let expected_forward = [
        SettingsField::TuiFocusShortcut,
        SettingsField::ProjectRoots,
        SettingsField::VoiceProvider,
        SettingsField::SummarizerApiUrl,
        SettingsField::ElevenlabsApiKey,
        SettingsField::DefaultAgentCli,
    ];
    for expected in expected_forward {
        handle_settings_key_event(&mut state, key(KeyCode::Tab));
        assert_eq!(state.selected_field(), expected);
    }

    handle_settings_key_event(&mut state, KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
    assert_eq!(state.selected_field(), SettingsField::ElevenlabsApiKey);
    handle_settings_key_event(&mut state, KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
    assert_eq!(state.selected_field(), SettingsField::SummarizerApiUrl);

    // Main settings footer reflects option cycling and section jumping.
    let frontend = FakeFrontend::new(empty_snapshot(VoiceProvider::Elevenlabs));
    let tui_state = TuiState {
        settings: Some(state),
        ..TuiState::default()
    };
    let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
    terminal
        .draw(|frame| render_snapshot_with_state(frame, &frontend.snapshot(), &tui_state))
        .unwrap();
    let rendered = buffer_text(&terminal);
    assert!(rendered.contains("←/→:cycle"), "{rendered}");
    assert!(rendered.contains("Space:choose/edit"), "{rendered}");
    assert!(rendered.contains("r:refresh"), "{rendered}");
    assert!(rendered.contains("Tab:section"), "{rendered}");
}

#[test]
fn settings_hidden_provider_values_preserved_and_contextual_options_keep_existing_values() {
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let jump_to = |s: &mut SettingsState, target: SettingsField| {
        let mut steps = 0usize;
        while s.selected_field() != target {
            steps += 1;
            assert!(
                steps <= SettingsField::ALL.len(),
                "target field {target:?} not visible under voice_provider {:?}",
                s.config.voice_provider
            );
            handle_settings_key_event(s, key(KeyCode::Down));
        }
    };

    let mut cfg = AppConfig::defaults(PathBuf::from("/tmp/ctx.db"), PathBuf::from("/tmp/ctx.sock"));
    cfg.voice_provider = VoiceProvider::Elevenlabs;
    cfg.elevenlabs_realtime_voice = "custom-el-voice".into();
    cfg.openai_realtime_voice = "sage".into();
    cfg.gemini_live_voice = "Charon".into();
    cfg.default_agent_cli = AgentCli::Omp;
    cfg.default_agent_model = Some("my/custom-model".into());
    cfg.summarizer_api_url =
        "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions".into();
    cfg.summarizer_model = "custom-summarizer".into();

    let mut state = SettingsState::new(cfg);

    // Switching voice_provider never wipes hidden providers' stored values.
    jump_to(&mut state, SettingsField::VoiceProvider);
    handle_settings_key_event(&mut state, key(KeyCode::Right));
    assert_eq!(state.config.voice_provider, VoiceProvider::Openai);
    handle_settings_key_event(&mut state, key(KeyCode::Right));
    assert_eq!(state.config.voice_provider, VoiceProvider::Gemini);
    assert_eq!(state.config.elevenlabs_realtime_voice, "custom-el-voice");
    assert_eq!(state.config.openai_realtime_voice, "sage");
    assert_eq!(state.config.gemini_live_voice, "Charon");

    // Switching default_agent_cli filters options without clearing default_agent_model.
    state.selected_index = 0;
    assert_eq!(state.selected_field(), SettingsField::DefaultAgentCli);
    handle_settings_key_event(&mut state, key(KeyCode::Right));
    assert_eq!(state.config.default_agent_cli, AgentCli::Agy);
    assert_eq!(
        state.config.default_agent_model.as_deref(),
        Some("my/custom-model")
    );
    let agy_opts = state.options_for(SettingsField::DefaultAgentModel).unwrap();
    assert!(agy_opts.iter().any(|c| c.value == "gemini-pro-orchestrator-neon"));
    assert!(!agy_opts.iter().any(|c| c.value == "anthropic/claude-sonnet-5-5"));

    // Switching back to Omp exposes only omp models.
    handle_settings_key_event(&mut state, key(KeyCode::Left));
    assert_eq!(state.config.default_agent_cli, AgentCli::Omp);
    let omp_opts = state.options_for(SettingsField::DefaultAgentModel).unwrap();
    assert!(omp_opts.iter().any(|c| c.value == "anthropic/claude-sonnet-5-5"));
    assert!(!omp_opts.iter().any(|c| c.value == "gemini-pro-orchestrator-neon"));

    // Switching summarizer_api_url filters summarizer_model without clearing existing value.
    jump_to(&mut state, SettingsField::SummarizerApiUrl);
    handle_settings_key_event(&mut state, key(KeyCode::Right));
    assert!(state.config.summarizer_api_url.contains("api.openai.com"));
    assert_eq!(state.config.summarizer_model, "custom-summarizer");
    let oa_opts = state.options_for(SettingsField::SummarizerModel).unwrap();
    assert!(oa_opts.iter().any(|c| c.value == "gpt-4.1-mini"));
    assert!(!oa_opts.iter().any(|c| c.value == "gemini-3.5-flash-lite"));

    // Ollama URL returns combined fallback list.
    handle_settings_key_event(&mut state, key(KeyCode::Right));
    assert!(state.config.summarizer_api_url.contains("localhost:11434"));
    let ollama_opts = state.options_for(SettingsField::SummarizerModel).unwrap();
    assert!(ollama_opts.iter().any(|c| c.value == "gemini-3.5-flash-lite"));
    assert!(ollama_opts.iter().any(|c| c.value == "gpt-4.1-mini"));
}

#[test]
fn settings_gemini_thinking_level_is_strict_and_omits_custom_entry() {
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let mut cfg =
        AppConfig::defaults(PathBuf::from("/tmp/strict.db"), PathBuf::from("/tmp/strict.sock"));
    cfg.voice_provider = VoiceProvider::Gemini;
    cfg.gemini_thinking_level = Some("low".into());
    let mut state = SettingsState::new(cfg);

    while state.selected_field() != SettingsField::GeminiThinkingLevel {
        handle_settings_key_event(&mut state, key(KeyCode::Down));
    }
    assert!(SettingsField::GeminiThinkingLevel.is_strict_option());

    // Pressing 'e' cycles instead of opening freeform text edit.
    handle_settings_key_event(&mut state, key(KeyCode::Char('e')));
    assert!(state.editing.is_none());
    assert_eq!(state.config.gemini_thinking_level.as_deref(), Some("medium"));

    // Pressing Space opens picker without custom row.
    handle_settings_key_event(&mut state, key(KeyCode::Char(' ')));
    assert!(state.is_option_picker_open());
    assert!(state.is_option_picker_strict());

    let frontend = FakeFrontend::new(empty_snapshot(VoiceProvider::Gemini));
    let tui_state = TuiState {
        settings: Some(state.clone()),
        ..TuiState::default()
    };
    let mut terminal = Terminal::new(TestBackend::new(110, 32)).unwrap();
    terminal
        .draw(|frame| render_snapshot_with_state(frame, &frontend.snapshot(), &tui_state))
        .unwrap();
    let rendered = buffer_text(&terminal);
    assert!(!rendered.contains("Custom value..."), "{rendered}");
    assert!(!rendered.contains("e:custom"), "{rendered}");

    // 'e' inside strict picker is ignored; Down clamps at last valid option ("high").
    handle_settings_key_event(&mut state, key(KeyCode::Char('e')));
    assert!(state.editing.is_none());
    assert!(state.is_option_picker_open());
    for _ in 0..10 {
        handle_settings_key_event(&mut state, key(KeyCode::Down));
    }
    assert_eq!(state.option_picker.as_ref().unwrap().selected, 4);
    handle_settings_key_event(&mut state, key(KeyCode::Enter));
    assert_eq!(state.config.gemini_thinking_level.as_deref(), Some("high"));
}

#[test]
fn settings_position_counters_shift_jumping_and_picker_paging() {
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let shift = |code| KeyEvent::new(code, KeyModifiers::SHIFT);

    let mut cfg =
        AppConfig::defaults(PathBuf::from("/tmp/ergo.db"), PathBuf::from("/tmp/ergo.sock"));
    cfg.default_agent_cli = AgentCli::Omp;
    cfg.default_agent_model = Some("custom-model-xyz".into());
    let mut state = SettingsState::new(cfg);

    // Build a 15-item discovered omp model catalog.
    let catalog = hypersession_tui::SettingsOptionCatalog {
        omp_models: (0..15)
            .map(|i| hypersession_tui::OptionChoice::owned(format!("m-{i}"), format!("Model {i}")))
            .collect(),
        ..Default::default()
    };
    state.catalog = catalog;

    while state.selected_field() != SettingsField::DefaultAgentModel {
        handle_settings_key_event(&mut state, key(KeyCode::Down));
    }

    // Custom value displays "(custom)".
    let frontend = FakeFrontend::new(empty_snapshot(VoiceProvider::Elevenlabs));
    let mut terminal = Terminal::new(TestBackend::new(110, 32)).unwrap();
    let tui_state = TuiState {
        settings: Some(state.clone()),
        ..TuiState::default()
    };
    terminal
        .draw(|frame| render_snapshot_with_state(frame, &frontend.snapshot(), &tui_state))
        .unwrap();
    assert!(buffer_text(&terminal).contains("(custom)"));

    // Select m-0, verify (1/15), Shift+Right jumps +10 to m-10 (11/15), Shift+Right wraps to m-5 (6/15).
    state.config.default_agent_model = Some("m-0".into());
    let tui_state = TuiState {
        settings: Some(state.clone()),
        ..TuiState::default()
    };
    terminal
        .draw(|frame| render_snapshot_with_state(frame, &frontend.snapshot(), &tui_state))
        .unwrap();
    assert!(buffer_text(&terminal).contains("(1/15)"));

    handle_settings_key_event(&mut state, shift(KeyCode::Right));
    assert_eq!(state.config.default_agent_model.as_deref(), Some("m-10"));
    handle_settings_key_event(&mut state, shift(KeyCode::Right));
    assert_eq!(state.config.default_agent_model.as_deref(), Some("m-5"));
    handle_settings_key_event(&mut state, shift(KeyCode::Left));
    assert_eq!(state.config.default_agent_model.as_deref(), Some("m-10"));

    // Picker PageDown/PageUp jumps by 10 clamped to valid bounds.
    handle_settings_key_event(&mut state, key(KeyCode::Char(' ')));
    assert_eq!(state.option_picker.as_ref().unwrap().selected, 10);
    handle_settings_key_event(&mut state, key(KeyCode::PageUp));
    assert_eq!(state.option_picker.as_ref().unwrap().selected, 0);
    handle_settings_key_event(&mut state, key(KeyCode::PageDown));
    assert_eq!(state.option_picker.as_ref().unwrap().selected, 10);
    handle_settings_key_event(&mut state, key(KeyCode::PageDown));
    assert_eq!(state.option_picker.as_ref().unwrap().selected, 15); // custom row

    // VoiceSpeed (OpenAI-only) Shift+Right / Shift+Left jumps ±0.25.
    handle_settings_key_event(&mut state, key(KeyCode::Esc));
    state.config.voice_provider = VoiceProvider::Openai;
    state.selected_index = 0;
    while state.selected_field() != SettingsField::VoiceSpeed {
        handle_settings_key_event(&mut state, key(KeyCode::Down));
    }
    state.config.voice_speed = 1.0;
    handle_settings_key_event(&mut state, shift(KeyCode::Right));
    assert!((state.config.voice_speed - 1.25).abs() < 0.001);
    handle_settings_key_event(&mut state, shift(KeyCode::Left));
    assert!((state.config.voice_speed - 1.0).abs() < 0.001);
}

#[tokio::test]
async fn settings_non_blocking_discovery_indicator_refresh_and_stale_handling() {
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let mut cfg =
        AppConfig::defaults(PathBuf::from("/tmp/disc.db"), PathBuf::from("/tmp/disc.sock"));
    cfg.default_agent_cli = AgentCli::Agy;
    cfg.default_agent_model = Some("unsaved-edit".into());

    let frontend: std::sync::Arc<dyn RuntimeFrontend> =
        std::sync::Arc::new(FakeFrontend::new(empty_snapshot(VoiceProvider::Elevenlabs)));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

    let mut tui_state = TuiState {
        settings: Some(SettingsState::new(cfg)),
        ..TuiState::default()
    };

    // Start background discovery -> discovering indicator "↻" renders immediately.
    let gen1 = hypersession_tui::start_settings_discovery(&mut tui_state, frontend.clone(), &tx)
        .expect("generation 1");
    assert!(tui_state.settings.as_ref().unwrap().discovering);

    let mut terminal = Terminal::new(TestBackend::new(110, 32)).unwrap();
    terminal
        .draw(|frame| render_snapshot_with_state(frame, &frontend.snapshot(), &tui_state))
        .unwrap();
    assert!(buffer_text(&terminal).contains("Settings ↻"));

    // Receive gen1 event.
    let _ev1 = rx.recv().await.unwrap();

    // Press 'r' to trigger manual refresh (gen2) before applying gen1.
    hypersession_tui::handle_settings_screen_key(
        &mut tui_state,
        key(KeyCode::Char('r')),
        &frontend,
        &tx,
    )
    .await;
    let gen2 = tui_state.settings.as_ref().unwrap().discovery_generation;
    assert!(gen2 > gen1);

    // Stale gen1 catalog must be ignored.
    let stale_cat = hypersession_tui::SettingsOptionCatalog {
        agy_models: vec![hypersession_tui::OptionChoice::owned("stale-model", "Stale")],
        ..Default::default()
    };
    assert!(!hypersession_tui::apply_settings_discovery_event(
        &mut tui_state,
        hypersession_tui::SettingsDiscoveryEvent {
            generation: gen1,
            result: Ok(stale_cat),
        },
    ));
    assert!(tui_state.settings.as_ref().unwrap().discovering);

    // Fresh gen2 catalog applies in place without clobbering unsaved edits, and clamps open picker.
    tui_state
        .settings
        .as_mut()
        .unwrap()
        .option_picker = Some(hypersession_tui::OptionPickerState {
        field: SettingsField::DefaultAgentModel,
        selected: 99,
    });
    let fresh_cat = hypersession_tui::SettingsOptionCatalog {
        agy_models: vec![
            hypersession_tui::OptionChoice::static_choice("", "(auto / CLI default)"),
            hypersession_tui::OptionChoice::owned("fresh-model", "Fresh"),
        ],
        ..Default::default()
    };
    assert!(hypersession_tui::apply_settings_discovery_event(
        &mut tui_state,
        hypersession_tui::SettingsDiscoveryEvent {
            generation: gen2,
            result: Ok(fresh_cat),
        },
    ));
    let s = tui_state.settings.as_ref().unwrap();
    assert!(!s.discovering);
    assert_eq!(s.config.default_agent_model.as_deref(), Some("unsaved-edit"));
    assert_eq!(s.option_picker.as_ref().unwrap().selected, 2); // clamped to custom row

    // Post-close discovery event is safely ignored.
    tui_state.settings = None;
    assert!(!hypersession_tui::apply_settings_discovery_event(
        &mut tui_state,
        hypersession_tui::SettingsDiscoveryEvent {
            generation: gen2,
            result: Ok(hypersession_tui::SettingsOptionCatalog::default()),
        },
    ));
}

#[tokio::test]
async fn settings_cross_session_discovery_generation_does_not_collide() {
    let cfg =
        AppConfig::defaults(PathBuf::from("/tmp/disc2.db"), PathBuf::from("/tmp/disc2.sock"));
    let frontend: std::sync::Arc<dyn RuntimeFrontend> =
        std::sync::Arc::new(FakeFrontend::new(empty_snapshot(VoiceProvider::Elevenlabs)));
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

    // Session 1: open Settings and start discovery.
    let mut tui_state = TuiState {
        settings: Some(SettingsState::new(cfg.clone())),
        ..TuiState::default()
    };
    let gen_session1 =
        hypersession_tui::start_settings_discovery(&mut tui_state, frontend.clone(), &tx)
            .expect("session 1 generation");

    // Close Settings and reopen a fresh SettingsState (Session 2).
    tui_state.settings = None;
    tui_state.settings = Some(SettingsState::new(cfg));
    let gen_session2 =
        hypersession_tui::start_settings_discovery(&mut tui_state, frontend, &tx)
            .expect("session 2 generation");
    assert!(gen_session2 > gen_session1);

    // Late response from session 1 must NOT overwrite session 2's catalog or clear discovering.
    let late_cat = hypersession_tui::SettingsOptionCatalog {
        agy_models: vec![hypersession_tui::OptionChoice::owned("late-model", "Late")],
        ..Default::default()
    };
    assert!(!hypersession_tui::apply_settings_discovery_event(
        &mut tui_state,
        hypersession_tui::SettingsDiscoveryEvent {
            generation: gen_session1,
            result: Ok(late_cat),
        },
    ));
    let reopened = tui_state.settings.as_ref().unwrap();
    assert!(reopened.discovering);
    assert_ne!(
        reopened.catalog.agy_models.first().map(|c| c.value.as_ref()),
        Some("late-model")
    );
}

#[test]
fn settings_gemini_thinking_level_rejects_invalid_values() {
    let cfg =
        AppConfig::defaults(PathBuf::from("/tmp/think.db"), PathBuf::from("/tmp/think.sock"));
    let mut state = SettingsState::new(cfg);

    assert!(
        state
            .apply_field_value(SettingsField::GeminiThinkingLevel, "turbo")
            .is_err()
    );
    assert!(
        state
            .apply_field_value(SettingsField::GeminiThinkingLevel, "high")
            .is_ok()
    );
    assert_eq!(state.config.gemini_thinking_level.as_deref(), Some("high"));
    assert!(
        state
            .apply_field_value(SettingsField::GeminiThinkingLevel, "")
            .is_ok()
    );
    assert_eq!(state.config.gemini_thinking_level, None);
}

#[test]
fn settings_elevenlabs_turn_eagerness_and_regional_endpoints() {
    use hypersession_tui::settings::ELEVENLABS_API_BASE_URL_OPTIONS;

    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let cfg = AppConfig::defaults(PathBuf::from("/tmp/el.db"), PathBuf::from("/tmp/el.sock"));
    let mut state = SettingsState::new(cfg);

    // Regional endpoints include all 5 official ElevenLabs servers (including US and Singapore).
    let urls: Vec<&str> = ELEVENLABS_API_BASE_URL_OPTIONS
        .iter()
        .map(|c| c.value.as_ref())
        .collect();
    assert_eq!(
        urls,
        vec![
            "https://api.elevenlabs.io",
            "https://api.us.elevenlabs.io",
            "https://api.eu.residency.elevenlabs.io",
            "https://api.in.residency.elevenlabs.io",
            "https://api.sg.residency.elevenlabs.io",
        ]
    );

    // ElevenlabsTurnEagerness is strict, cycles low -> medium -> high, and rejects invalid values.
    while state.selected_field() != SettingsField::ElevenlabsTurnEagerness {
        handle_settings_key_event(&mut state, key(KeyCode::Down));
    }
    assert!(SettingsField::ElevenlabsTurnEagerness.is_strict_option());
    assert_eq!(state.config.elevenlabs_turn_eagerness, "low");

    handle_settings_key_event(&mut state, key(KeyCode::Char('e')));
    assert!(state.editing.is_none());
    assert_eq!(state.config.elevenlabs_turn_eagerness, "medium");

    handle_settings_key_event(&mut state, key(KeyCode::Char(' ')));
    assert!(state.is_option_picker_open());
    assert!(state.is_option_picker_strict());
    for _ in 0..5 {
        handle_settings_key_event(&mut state, key(KeyCode::Down));
    }
    assert_eq!(state.option_picker.as_ref().unwrap().selected, 2);
    handle_settings_key_event(&mut state, key(KeyCode::Enter));
    assert_eq!(state.config.elevenlabs_turn_eagerness, "high");

    assert!(
        state
            .apply_field_value(SettingsField::ElevenlabsTurnEagerness, "auto")
            .is_err()
    );
    assert!(
        state
            .apply_field_value(SettingsField::ElevenlabsTurnEagerness, " LOW ")
            .is_ok()
    );
    assert_eq!(state.config.elevenlabs_turn_eagerness, "low");
}
