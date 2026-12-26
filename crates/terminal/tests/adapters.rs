use std::collections::VecDeque;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use hypersession_core::DispatchMode;
use hypersession_terminal::{
    AgyDispatchConfig, AgyQueuedMessagesMode, AgentTarget, CliControlAction,
    DEFAULT_AGY_ALTERNATE_SUBMIT_KEY, KittyWindowInfo, OmpIpcRequest, OmpIpcResponse,
    TerminalTransport, TransportError, cancel_agy, cancel_omp, control_agy,
    control_agy_with_delay, control_omp, dispatch_agy, dispatch_agy_slash_command_with_config,
    dispatch_agy_with_config, dispatch_omp, dispatch_slash_command, list_omp_models,
};

#[derive(Default)]
struct RecordingTransport {
    ipc_calls: Mutex<Vec<(u32, OmpIpcRequest)>>,
    ipc_results: Mutex<VecDeque<Result<OmpIpcResponse, TransportError>>>,
    sent_texts: Mutex<Vec<(String, u64, String, bool)>>,
    sent_keys: Mutex<Vec<(String, u64, Vec<String>)>>,
    screen_texts: Mutex<VecDeque<String>>,
}

impl RecordingTransport {
    fn push_ipc(&self, res: Result<OmpIpcResponse, TransportError>) {
        self.ipc_results.lock().unwrap().push_back(res);
    }

    fn push_screen(&self, text: &str) {
        self.screen_texts.lock().unwrap().push_back(text.to_string());
    }
}

#[async_trait::async_trait]
impl TerminalTransport for RecordingTransport {
    async fn discover_sockets(&self) -> Result<Vec<String>, TransportError> {
        Ok(Vec::new())
    }

    async fn list_windows(&self, _socket: &str) -> Result<Vec<KittyWindowInfo>, TransportError> {
        Ok(Vec::new())
    }

    async fn focus_window(&self, _socket: &str, _window_id: u64) -> Result<(), TransportError> {
        Ok(())
    }

    async fn close_window(&self, _socket: &str, _window_id: u64) -> Result<(), TransportError> {
        Ok(())
    }

    async fn get_text(
        &self,
        _socket: &str,
        _window_id: u64,
        _lines: usize,
    ) -> Result<String, TransportError> {
        Ok(self
            .screen_texts
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_default())
    }

    async fn send_text(
        &self,
        socket: &str,
        window_id: u64,
        text: &str,
        bracketed_paste: bool,
    ) -> Result<(), TransportError> {
        self.sent_texts.lock().unwrap().push((
            socket.to_string(),
            window_id,
            text.to_string(),
            bracketed_paste,
        ));
        Ok(())
    }

    async fn send_key(
        &self,
        socket: &str,
        window_id: u64,
        keys: &[&str],
    ) -> Result<(), TransportError> {
        self.sent_keys.lock().unwrap().push((
            socket.to_string(),
            window_id,
            keys.iter().map(|k| (*k).to_string()).collect(),
        ));
        Ok(())
    }

    async fn launch_tab(
        &self,
        _socket: &str,
        _cwd: &Path,
        _title: Option<&str>,
        _cmd: &[String],
    ) -> Result<u64, TransportError> {
        Ok(1)
    }

    async fn omp_ipc_request(
        &self,
        pid: u32,
        request: &OmpIpcRequest,
    ) -> Result<OmpIpcResponse, TransportError> {
        self.ipc_calls.lock().unwrap().push((pid, request.clone()));
        self.ipc_results
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| {
                Ok(OmpIpcResponse {
                    ok: true,
                    message: Some("ok".to_string()),
                    models: None,
                    error: None,
                })
            })
    }
}

fn target(pid: u32) -> AgentTarget<'static> {
    AgentTarget {
        pid,
        kitty_socket: Some("unix:/tmp/kitty-1"),
        kitty_window_id: Some(7),
    }
}

#[tokio::test]
async fn omp_adapter_uses_ipc_and_falls_back_to_kitty_when_unavailable() {
    let t = RecordingTransport::default();
    dispatch_omp(&t, target(100), "steer now", DispatchMode::Steer)
        .await
        .unwrap();
    assert!(t.sent_texts.lock().unwrap().is_empty());
    assert_eq!(
        t.ipc_calls.lock().unwrap()[0],
        (
            100,
            OmpIpcRequest::Dispatch {
                text: "steer now".into(),
                mode: Some(DispatchMode::Steer),
            }
        )
    );

    t.push_ipc(Err(TransportError::OmpIpcUnavailable(100)));
    dispatch_omp(&t, target(100), "fallback queue", DispatchMode::Queue)
        .await
        .unwrap();
    assert_eq!(
        *t.sent_texts.lock().unwrap(),
        vec![("unix:/tmp/kitty-1".into(), 7, "fallback queue".into(), true)]
    );
    assert_eq!(
        *t.sent_keys.lock().unwrap(),
        vec![("unix:/tmp/kitty-1".into(), 7, vec!["Enter".into()])]
    );

    t.push_ipc(Err(TransportError::OmpIpcUnavailable(100)));
    cancel_omp(&t, target(100)).await.unwrap();
    assert_eq!(
        t.sent_keys.lock().unwrap().last().unwrap(),
        &("unix:/tmp/kitty-1".into(), 7, vec!["Escape".into()])
    );

    t.push_ipc(Ok(OmpIpcResponse {
        ok: true,
        message: None,
        models: Some(vec!["claude-sonnet".into(), "gemini-4".into()]),
        error: None,
    }));
    let models = list_omp_models(&t, 100).await.unwrap();
    assert_eq!(models, vec!["claude-sonnet", "gemini-4"]);
}

#[tokio::test]
async fn omp_adapter_does_not_fallback_to_kitty_on_ipc_timeout_or_post_write_error() {
    let t = RecordingTransport::default();

    t.push_ipc(Err(TransportError::Timeout));
    let err = dispatch_omp(&t, target(100), "no dup on timeout", DispatchMode::Steer)
        .await
        .unwrap_err();
    assert_eq!(err, TransportError::Timeout);
    assert!(t.sent_texts.lock().unwrap().is_empty());
    assert!(t.sent_keys.lock().unwrap().is_empty());

    t.push_ipc(Err(TransportError::Other(
        "omp IPC closed before response for pid 100".into(),
    )));
    let err = dispatch_omp(&t, target(100), "no dup on eof", DispatchMode::Steer)
        .await
        .unwrap_err();
    assert!(matches!(err, TransportError::Other(_)));
    assert!(t.sent_texts.lock().unwrap().is_empty());
    assert!(t.sent_keys.lock().unwrap().is_empty());
}

#[tokio::test]
async fn agy_adapter_steers_with_alt_m_queues_with_enter_and_escapes_only_on_interrupt() {
    let t = RecordingTransport::default();
    dispatch_agy(&t, target(200), "steer me", DispatchMode::Steer)
        .await
        .unwrap();
    assert_eq!(
        *t.sent_texts.lock().unwrap(),
        vec![("unix:/tmp/kitty-1".into(), 7, "steer me".into(), true)]
    );
    assert_eq!(
        *t.sent_keys.lock().unwrap(),
        vec![(
            "unix:/tmp/kitty-1".into(),
            7,
            vec![DEFAULT_AGY_ALTERNATE_SUBMIT_KEY.into()],
        )]
    );

    t.sent_keys.lock().unwrap().clear();
    t.sent_texts.lock().unwrap().clear();
    dispatch_agy(&t, target(200), "queue me", DispatchMode::Queue)
        .await
        .unwrap();
    assert_eq!(
        *t.sent_texts.lock().unwrap(),
        vec![("unix:/tmp/kitty-1".into(), 7, "queue me".into(), true)]
    );
    assert_eq!(
        *t.sent_keys.lock().unwrap(),
        vec![("unix:/tmp/kitty-1".into(), 7, vec!["Enter".into()])]
    );

    t.sent_keys.lock().unwrap().clear();
    dispatch_agy(&t, target(200), "stop and do this", DispatchMode::Interrupt)
        .await
        .unwrap();
    assert_eq!(
        *t.sent_keys.lock().unwrap(),
        vec![
            ("unix:/tmp/kitty-1".into(), 7, vec!["Escape".into()]),
            ("unix:/tmp/kitty-1".into(), 7, vec!["Enter".into()]),
        ]
    );

    t.sent_keys.lock().unwrap().clear();
    cancel_agy(&t, target(200)).await.unwrap();
    assert_eq!(
        *t.sent_keys.lock().unwrap(),
        vec![("unix:/tmp/kitty-1".into(), 7, vec!["Escape".into()])]
    );
}

#[tokio::test]
async fn agy_adapter_respects_send_immediately_and_custom_keybindings() {
    let t = RecordingTransport::default();
    let send_imm = AgyDispatchConfig {
        queued_messages: AgyQueuedMessagesMode::SendImmediately,
        alternate_submit_key: Some(DEFAULT_AGY_ALTERNATE_SUBMIT_KEY.to_string()),
    };

    dispatch_agy_with_config(&t, target(201), "steer imm", DispatchMode::Steer, &send_imm)
        .await
        .unwrap();
    dispatch_agy_with_config(&t, target(201), "queue imm", DispatchMode::Queue, &send_imm)
        .await
        .unwrap();
    dispatch_agy_with_config(
        &t,
        target(201),
        "int imm",
        DispatchMode::Interrupt,
        &send_imm,
    )
    .await
    .unwrap();
    assert_eq!(
        *t.sent_keys.lock().unwrap(),
        vec![
            ("unix:/tmp/kitty-1".into(), 7, vec!["Enter".into()]),
            ("unix:/tmp/kitty-1".into(), 7, vec!["alt+m".into()]),
            ("unix:/tmp/kitty-1".into(), 7, vec!["Escape".into()]),
            ("unix:/tmp/kitty-1".into(), 7, vec!["Enter".into()]),
        ]
    );

    t.sent_keys.lock().unwrap().clear();
    let custom_key = AgyDispatchConfig {
        queued_messages: AgyQueuedMessagesMode::Queue,
        alternate_submit_key: Some("ctrl+m".to_string()),
    };
    dispatch_agy_with_config(&t, target(201), "custom", DispatchMode::Steer, &custom_key)
        .await
        .unwrap();

    let disabled = AgyDispatchConfig {
        queued_messages: AgyQueuedMessagesMode::Queue,
        alternate_submit_key: None,
    };
    dispatch_agy_with_config(&t, target(201), "fallback", DispatchMode::Steer, &disabled)
        .await
        .unwrap();
    assert_eq!(
        *t.sent_keys.lock().unwrap(),
        vec![
            ("unix:/tmp/kitty-1".into(), 7, vec!["ctrl+m".into()]),
            ("unix:/tmp/kitty-1".into(), 7, vec!["Enter".into()]),
        ]
    );
}

#[test]
fn agy_dispatch_config_loads_settings_and_sibling_keybindings() {
    assert_eq!(
        AgyDispatchConfig::load_from_settings_path(None),
        AgyDispatchConfig::default()
    );

    let tmp = tempfile::tempdir().unwrap();
    let settings = tmp.path().join("settings.json");
    let keybindings = tmp.path().join("keybindings.json");

    // Missing files -> default.
    assert_eq!(
        AgyDispatchConfig::load_from_settings_path(Some(&settings)),
        AgyDispatchConfig::default()
    );

    // Explicit queue + custom keybinding.
    std::fs::write(&settings, r#"{"queuedMessages": "queue"}"#).unwrap();
    std::fs::write(
        &keybindings,
        r#"{"prompt.submit_alternate": ["ctrl+m", "alt+enter"]}"#,
    )
    .unwrap();
    assert_eq!(
        AgyDispatchConfig::load_from_settings_path(Some(&settings)),
        AgyDispatchConfig {
            queued_messages: AgyQueuedMessagesMode::Queue,
            alternate_submit_key: Some("ctrl+m".to_string()),
        }
    );

    // send-immediately + disabled keybinding ([]).
    std::fs::write(&settings, r#"{"queuedMessages": "send-immediately"}"#).unwrap();
    std::fs::write(&keybindings, r#"{"prompt.submit_alternate": []}"#).unwrap();
    assert_eq!(
        AgyDispatchConfig::load_from_settings_path(Some(&settings)),
        AgyDispatchConfig {
            queued_messages: AgyQueuedMessagesMode::SendImmediately,
            alternate_submit_key: None,
        }
    );

    // Invalid JSON -> defaults safely.
    std::fs::write(&settings, "{not json").unwrap();
    std::fs::write(&keybindings, "{also bad").unwrap();
    assert_eq!(
        AgyDispatchConfig::load_from_settings_path(Some(&settings)),
        AgyDispatchConfig::default()
    );
}

#[tokio::test]
async fn control_actions_cover_agy_and_omp_including_plan_screen_check() {
    let t = RecordingTransport::default();
    t.push_screen("ready [auto]");
    t.push_screen("ready [auto]");
    t.push_screen("ready [plan]");

    control_agy(&t, target(300), &CliControlAction::TogglePlan)
        .await
        .unwrap();
    assert_eq!(
        *t.sent_keys.lock().unwrap(),
        vec![
            ("unix:/tmp/kitty-1".into(), 7, vec!["Shift+Tab".into()]),
            ("unix:/tmp/kitty-1".into(), 7, vec!["Shift+Tab".into()]),
        ]
    );

    control_agy(
        &t,
        target(300),
        &CliControlAction::SetModel("gemini-4-neon-high".into()),
    )
    .await
    .unwrap();
    control_agy(
        &t,
        target(300),
        &CliControlAction::SetEffort("high".into()),
    )
    .await
    .unwrap();
    control_agy(&t, target(300), &CliControlAction::Compact)
        .await
        .unwrap();
    control_agy(&t, target(300), &CliControlAction::Clear)
        .await
        .unwrap();

    let commands: Vec<String> = t
        .sent_texts
        .lock()
        .unwrap()
        .iter()
        .map(|(_, _, text, paste)| {
            assert!(!paste);
            text.clone()
        })
        .collect();
    assert_eq!(
        commands,
        vec![
            "/model gemini-4-neon-high",
            "/effort high",
            "/compact",
            "/clear"
        ]
    );

    // omp controls go through IPC when available, except clear/toggle_plan which use Kitty.
    t.sent_texts.lock().unwrap().clear();
    control_omp(
        &t,
        target(301),
        &CliControlAction::SetModel("opus".into()),
    )
    .await
    .unwrap();
    control_omp(
        &t,
        target(301),
        &CliControlAction::SetEffort("medium".into()),
    )
    .await
    .unwrap();
    control_omp(&t, target(301), &CliControlAction::Compact)
        .await
        .unwrap();
    control_omp(&t, target(301), &CliControlAction::Clear)
        .await
        .unwrap();

    assert_eq!(t.ipc_calls.lock().unwrap().len(), 3);
    assert_eq!(
        t.sent_texts
            .lock()
            .unwrap()
            .iter()
            .map(|(_, _, s, _)| s.as_str())
            .collect::<Vec<_>>(),
        vec!["/clear"]
    );
}

#[tokio::test]
async fn dispatch_slash_command_uses_kitty_without_ipc_and_interrupts_only_when_requested() {
    let t = RecordingTransport::default();

    dispatch_slash_command(&t, target(400), "/grill-me idea", DispatchMode::Steer)
        .await
        .unwrap();
    dispatch_slash_command(
        &t,
        target(400),
        "/skill:grill-me line1\nline2",
        DispatchMode::Interrupt,
    )
    .await
    .unwrap();

    assert!(t.ipc_calls.lock().unwrap().is_empty());
    assert_eq!(
        *t.sent_texts.lock().unwrap(),
        vec![
            ("unix:/tmp/kitty-1".into(), 7, "/grill-me idea".into(), false),
            (
                "unix:/tmp/kitty-1".into(),
                7,
                "/skill:grill-me line1\nline2".into(),
                true
            ),
        ]
    );
    assert_eq!(
        *t.sent_keys.lock().unwrap(),
        vec![
            ("unix:/tmp/kitty-1".into(), 7, vec!["Enter".into()]),
            ("unix:/tmp/kitty-1".into(), 7, vec!["Escape".into()]),
            ("unix:/tmp/kitty-1".into(), 7, vec!["Enter".into()]),
        ]
    );

    t.sent_keys.lock().unwrap().clear();
    t.sent_texts.lock().unwrap().clear();
    let cfg = AgyDispatchConfig::default();
    dispatch_agy_slash_command_with_config(&t, target(400), "/grill-me idea", DispatchMode::Steer, &cfg)
        .await
        .unwrap();
    dispatch_agy_slash_command_with_config(&t, target(400), "/grill-me later", DispatchMode::Queue, &cfg)
        .await
        .unwrap();
    dispatch_agy_slash_command_with_config(
        &t,
        target(400),
        "/grill-me now\nline2",
        DispatchMode::Interrupt,
        &cfg,
    )
    .await
    .unwrap();
    assert_eq!(
        *t.sent_texts.lock().unwrap(),
        vec![
            ("unix:/tmp/kitty-1".into(), 7, "/grill-me idea".into(), false),
            ("unix:/tmp/kitty-1".into(), 7, "/grill-me later".into(), false),
            ("unix:/tmp/kitty-1".into(), 7, "/grill-me now\nline2".into(), true),
        ]
    );
    assert_eq!(
        *t.sent_keys.lock().unwrap(),
        vec![
            ("unix:/tmp/kitty-1".into(), 7, vec!["alt+m".into()]),
            ("unix:/tmp/kitty-1".into(), 7, vec!["Enter".into()]),
            ("unix:/tmp/kitty-1".into(), 7, vec!["Escape".into()]),
            ("unix:/tmp/kitty-1".into(), 7, vec!["Enter".into()]),
        ]
    );
}

struct ScriptedAgyEffortTransport {
    is_orchestrator: bool,
    planner_levels: Vec<&'static str>,
    executor_levels: Vec<&'static str>,
    state: Mutex<ScriptedAgyEffortState>,
}

struct ScriptedAgyEffortState {
    in_picker: bool,
    pending_open_picker: bool,
    tab_index: usize, // 0=planner model, 1=planner effort, 2=executor model, 3=executor effort
    planner_idx: usize,
    executor_idx: usize,
    last_output: String,
    sent_texts: Vec<String>,
    sent_keys: Vec<String>,
}

impl ScriptedAgyEffortTransport {
    fn orchestrator(
        planner_levels: Vec<&'static str>,
        planner_idx: usize,
        executor_levels: Vec<&'static str>,
        executor_idx: usize,
    ) -> Self {
        Self {
            is_orchestrator: true,
            planner_levels,
            executor_levels,
            state: Mutex::new(ScriptedAgyEffortState {
                in_picker: false,
                pending_open_picker: false,
                tab_index: 0,
                planner_idx,
                executor_idx,
                last_output: String::new(),
                sent_texts: Vec::new(),
                sent_keys: Vec::new(),
            }),
        }
    }

    fn standalone() -> Self {
        Self {
            is_orchestrator: false,
            planner_levels: vec!["low", "medium", "high"],
            executor_levels: vec!["low", "medium", "high"],
            state: Mutex::new(ScriptedAgyEffortState {
                in_picker: false,
                pending_open_picker: false,
                tab_index: 0,
                planner_idx: 1,
                executor_idx: 1,
                last_output: String::new(),
                sent_texts: Vec::new(),
                sent_keys: Vec::new(),
            }),
        }
    }

    fn render_picker(&self, st: &ScriptedAgyEffortState) -> String {
        if !self.is_orchestrator {
            return "Switch Model\n\n> Gemini Neon\n  Orchestrator\n\nKeyboard: ↑/↓ Navigate  enter Select  esc Go Back\n".to_string();
        }
        let p_level = self.planner_levels[st.planner_idx];
        let e_level = self.executor_levels[st.executor_idx];
        let planner_line = if st.tab_index == 1 {
            format!("   Gemini Neon           1 of 3    Effort  ◂ ●━━━━━━━◉───────○───────○ ▸ [{p_level}]")
        } else if st.tab_index == 0 {
            format!("▸ Planner   ◂ [Gemini Neon] ▸        1 of 3    Effort    ●━━━━━━━◉───────○───────○    {p_level}")
        } else {
            format!("  Planner      Gemini Neon           1 of 3    Effort    ●━━━━━━━◉───────○───────○    {p_level}")
        };
        let executor_line = if st.tab_index == 3 {
            format!("   Gemini Helium         1 of 4    Effort  ◂ ●━━━━━━━◉───────○───────○ ▸ [{e_level}]")
        } else if st.tab_index == 2 {
            format!("▸ Executor  ◂ [Gemini Helium] ▸      1 of 4    Effort    ●━━━━━━━◉───────○───────○    {e_level}")
        } else {
            format!("  Executor     Gemini Helium         1 of 4    Effort    ●━━━━━━━◉───────○───────○    {e_level}")
        };
        format!(
            "Switch Model\n\n> Orchestrator      (current)\n{planner_line}\n{executor_line}\n\nKeyboard: ↑/↓ Navigate  tab Next Field  enter Select  esc Go Back\n"
        )
    }
}

#[async_trait::async_trait]
impl TerminalTransport for ScriptedAgyEffortTransport {
    async fn discover_sockets(&self) -> Result<Vec<String>, TransportError> {
        Ok(Vec::new())
    }
    async fn list_windows(&self, _socket: &str) -> Result<Vec<KittyWindowInfo>, TransportError> {
        Ok(Vec::new())
    }
    async fn focus_window(&self, _socket: &str, _window_id: u64) -> Result<(), TransportError> {
        Ok(())
    }
    async fn close_window(&self, _socket: &str, _window_id: u64) -> Result<(), TransportError> {
        Ok(())
    }
    async fn get_text(
        &self,
        _socket: &str,
        _window_id: u64,
        _lines: usize,
    ) -> Result<String, TransportError> {
        let st = self.state.lock().unwrap();
        if st.in_picker {
            Ok(self.render_picker(&st))
        } else {
            Ok(st.last_output.clone())
        }
    }
    async fn send_text(
        &self,
        _socket: &str,
        _window_id: u64,
        text: &str,
        _bracketed_paste: bool,
    ) -> Result<(), TransportError> {
        let mut st = self.state.lock().unwrap();
        st.sent_texts.push(text.to_string());
        if text.starts_with("/effort ") {
            if self.is_orchestrator {
                st.last_output = "> /effort\n  ⎿  Effort isn't adjustable for Orchestrator (Neon).\n".to_string();
            } else {
                let level = text.trim_start_matches("/effort ").trim();
                st.last_output = format!("> /effort\n  ⎿  Effort set to {level}.\n");
            }
        } else if text == "/model" {
            st.pending_open_picker = true;
        }
        Ok(())
    }
    async fn send_key(
        &self,
        _socket: &str,
        _window_id: u64,
        keys: &[&str],
    ) -> Result<(), TransportError> {
        let mut st = self.state.lock().unwrap();
        for key in keys {
            st.sent_keys.push((*key).to_string());
            if *key == "Enter" && st.pending_open_picker {
                st.pending_open_picker = false;
                st.in_picker = true;
                st.tab_index = 0;
                continue;
            }
            if !st.in_picker {
                continue;
            }
            match *key {
                "Tab" => st.tab_index = (st.tab_index + 1) % 4,
                "Right" => match st.tab_index {
                    1 if st.planner_idx + 1 < self.planner_levels.len() => st.planner_idx += 1,
                    3 if st.executor_idx + 1 < self.executor_levels.len() => st.executor_idx += 1,
                    _ => {}
                },
                "Left" => match st.tab_index {
                    1 if st.planner_idx > 0 => st.planner_idx -= 1,
                    3 if st.executor_idx > 0 => st.executor_idx -= 1,
                    _ => {}
                },
                "Enter" | "Escape" => st.in_picker = false,
                _ => {}
            }
        }
        Ok(())
    }
    async fn launch_tab(
        &self,
        _socket: &str,
        _cwd: &Path,
        _title: Option<&str>,
        _cmd: &[String],
    ) -> Result<u64, TransportError> {
        Ok(1)
    }
    async fn omp_ipc_request(
        &self,
        pid: u32,
        _request: &OmpIpcRequest,
    ) -> Result<OmpIpcResponse, TransportError> {
        Err(TransportError::OmpIpcUnavailable(pid))
    }
}

#[tokio::test]
async fn control_agy_set_effort_standalone_uses_slash_effort_only() {
    let t = ScriptedAgyEffortTransport::standalone();
    control_agy_with_delay(
        &t,
        target(500),
        &CliControlAction::SetEffort("high".into()),
        Duration::ZERO,
    )
    .await
    .unwrap();

    let st = t.state.lock().unwrap();
    assert_eq!(st.sent_texts, vec!["/effort high"]);
    assert_eq!(st.sent_keys, vec!["Enter"]);
}

#[tokio::test]
async fn control_agy_set_effort_orchestrator_fallback_adjusts_planner() {
    let t = ScriptedAgyEffortTransport::orchestrator(
        vec!["low", "medium", "high", "xhigh"],
        1,
        vec!["low", "medium", "high", "xhigh"],
        1,
    );
    control_agy_with_delay(
        &t,
        target(501),
        &CliControlAction::SetEffort("high".into()),
        Duration::ZERO,
    )
    .await
    .unwrap();

    let st = t.state.lock().unwrap();
    assert_eq!(st.sent_texts, vec!["/effort high", "/model"]);
    assert_eq!(st.sent_keys, vec!["Enter", "Enter", "Tab", "Right", "Enter"]);
    assert_eq!(st.planner_idx, 2);
    assert_eq!(st.executor_idx, 1);
    assert!(!st.in_picker);
}

#[tokio::test]
async fn control_agy_set_effort_executor_prefix_skips_slash_effort() {
    let t = ScriptedAgyEffortTransport::orchestrator(
        vec!["low", "medium", "high", "xhigh"],
        1,
        vec!["low", "medium", "high", "xhigh"],
        1,
    );
    control_agy_with_delay(
        &t,
        target(502),
        &CliControlAction::SetEffort("executor:low".into()),
        Duration::ZERO,
    )
    .await
    .unwrap();

    let st = t.state.lock().unwrap();
    assert_eq!(st.sent_texts, vec!["/model"]);
    assert_eq!(
        st.sent_keys,
        vec!["Enter", "Tab", "Tab", "Tab", "Left", "Enter"]
    );
    assert_eq!(st.planner_idx, 1);
    assert_eq!(st.executor_idx, 0);
}

#[tokio::test]
async fn control_agy_set_effort_both_prefix_adjusts_planner_and_executor() {
    let t = ScriptedAgyEffortTransport::orchestrator(
        vec!["low", "medium", "high", "xhigh"],
        1,
        vec!["low", "medium", "high", "xhigh"],
        1,
    );
    control_agy_with_delay(
        &t,
        target(503),
        &CliControlAction::SetEffort("both:xhigh".into()),
        Duration::ZERO,
    )
    .await
    .unwrap();

    let st = t.state.lock().unwrap();
    assert_eq!(st.sent_texts, vec!["/model"]);
    assert_eq!(st.planner_idx, 3);
    assert_eq!(st.executor_idx, 3);
    assert_eq!(st.sent_keys.last().map(String::as_str), Some("Enter"));
}

#[tokio::test]
async fn control_agy_set_effort_clamped_level_presses_escape_and_errors() {
    let t = ScriptedAgyEffortTransport::orchestrator(
        vec!["low", "medium", "high", "xhigh"],
        2,
        vec!["low", "medium", "high", "xhigh"],
        1,
    );
    let err = control_agy_with_delay(
        &t,
        target(504),
        &CliControlAction::SetEffort("max".into()),
        Duration::ZERO,
    )
    .await
    .unwrap_err();

    assert!(
        err.to_string().contains("clamped at 'xhigh'"),
        "unexpected error: {err}"
    );
    let st = t.state.lock().unwrap();
    assert_eq!(st.sent_keys.last().map(String::as_str), Some("Escape"));
    assert!(!st.in_picker);
}

#[tokio::test]
async fn control_agy_set_effort_role_prefix_on_standalone_presses_escape_and_errors() {
    let t = ScriptedAgyEffortTransport::standalone();
    let err = control_agy_with_delay(
        &t,
        target(505),
        &CliControlAction::SetEffort("planner:high".into()),
        Duration::ZERO,
    )
    .await
    .unwrap_err();

    assert!(
        err.to_string().contains("not currently using Orchestrator"),
        "unexpected error: {err}"
    );
    let st = t.state.lock().unwrap();
    assert_eq!(st.sent_texts, vec!["/model"]);
    assert_eq!(st.sent_keys.last().map(String::as_str), Some("Escape"));
    assert!(!st.in_picker);
}

#[test]
fn agy_statusline_and_effort_helpers_parse_accurately() {
    use hypersession_terminal::{
        format_updated_effort, infer_effort_from_model_name, parse_agy_statusline_model_and_effort,
    };

    let orch_screen = "\
some output\n\
────────────────────────────────────────────────────────\n\
[accept-edits]  ─23%─────|─────1M─   Orchestrator (Neon/Helium) (medium/medium)\n\
✦ Fix Q&A > 📁 …/hypersession-1 ⎇ agent/dobby\n";
    assert_eq!(
        parse_agy_statusline_model_and_effort(orch_screen),
        Some((
            "Orchestrator (Neon/Helium)".to_string(),
            Some("planner=medium, executor=medium".to_string()),
        ))
    );

    let single_orch_screen =
        "[accept-edits]  ─10%─────|─────1M─   Orchestrator (Neon/Helium) (high)\n";
    assert_eq!(
        parse_agy_statusline_model_and_effort(single_orch_screen),
        Some((
            "Orchestrator (Neon/Helium)".to_string(),
            Some("planner=high".to_string()),
        ))
    );

    let standalone_screen =
        "[plan]  ─5%─────|─────1M─   Gemini Neon (high)\n";
    assert_eq!(
        parse_agy_statusline_model_and_effort(standalone_screen),
        Some(("Gemini Neon".to_string(), Some("high".to_string())))
    );

    let prose = "The user mentioned Gemini Neon (high) in a regular sentence.\n";
    assert_eq!(parse_agy_statusline_model_and_effort(prose), None);

    assert_eq!(
        infer_effort_from_model_name("gemini-4-neon-high"),
        Some("high".to_string())
    );
    assert_eq!(
        infer_effort_from_model_name("Claude Opus 5.5 (Medium)"),
        Some("medium".to_string())
    );
    assert_eq!(infer_effort_from_model_name("gemini-pro-orchestrator-neon"), None);
    assert_eq!(infer_effort_from_model_name("Orchestrator (Neon)"), None);

    assert_eq!(
        format_updated_effort(Some("planner=medium, executor=medium"), "planner:high"),
        "planner=high, executor=medium"
    );
    assert_eq!(
        format_updated_effort(Some("planner=medium, executor=medium"), "executor:low"),
        "planner=medium, executor=low"
    );
    assert_eq!(
        format_updated_effort(Some("planner=medium, executor=medium"), "both:xhigh"),
        "planner=xhigh, executor=xhigh"
    );
    assert_eq!(
        format_updated_effort(Some("planner=medium, executor=medium"), "high"),
        "planner=high, executor=medium"
    );
    assert_eq!(format_updated_effort(Some("low"), "high"), "high");
}

struct PickerWithStatusBarTransport {
    state: Mutex<PickerWithStatusBarState>,
}

struct PickerWithStatusBarState {
    in_picker: bool,
    pending_open_picker: bool,
    tab_index: usize,
    planner_idx: usize,
    executor_idx: usize,
    sent_texts: Vec<String>,
    sent_keys: Vec<String>,
}

impl PickerWithStatusBarTransport {
    fn new() -> Self {
        Self {
            state: Mutex::new(PickerWithStatusBarState {
                in_picker: false,
                pending_open_picker: false,
                tab_index: 0,
                planner_idx: 1,
                executor_idx: 1,
                sent_texts: Vec::new(),
                sent_keys: Vec::new(),
            }),
        }
    }

    fn render(&self, st: &PickerWithStatusBarState) -> String {
        let levels = ["low", "medium", "high", "xhigh"];
        let p = levels[st.planner_idx];
        let e = levels[st.executor_idx];
        let status_bar = format!(
            "[accept-edits]  ─23%─────|─────1M─   Orchestrator (Neon/Helium) ({p}/{e})\n"
        );
        if !st.in_picker {
            return format!(">\n{status_bar}");
        }
        let planner_line = if st.tab_index == 1 {
            format!("   Gemini Neon           1 of 3    Effort  ◂ ●━━◉──○──○ ▸ [{p}]")
        } else {
            format!("  Planner      Gemini Neon           1 of 3    Effort    ●━━◉──○──○    {p}")
        };
        let executor_line = if st.tab_index == 3 {
            format!("   Gemini Helium         1 of 4    Effort  ◂ ●━━◉──○──○ ▸ [{e}]")
        } else {
            format!("  Executor     Gemini Helium         1 of 4    Effort    ●━━◉──○──○    {e}")
        };
        format!(
            "Switch Model\n\n> Orchestrator      (current)\n{planner_line}\n{executor_line}\n\nKeyboard: ↑/↓ Navigate  tab Next Field  enter Select  esc Go Back\n{status_bar}"
        )
    }
}

#[async_trait::async_trait]
impl TerminalTransport for PickerWithStatusBarTransport {
    async fn discover_sockets(&self) -> Result<Vec<String>, TransportError> { Ok(Vec::new()) }
    async fn list_windows(&self, _socket: &str) -> Result<Vec<KittyWindowInfo>, TransportError> { Ok(Vec::new()) }
    async fn focus_window(&self, _socket: &str, _window_id: u64) -> Result<(), TransportError> { Ok(()) }
    async fn close_window(&self, _socket: &str, _window_id: u64) -> Result<(), TransportError> { Ok(()) }
    async fn get_text(&self, _socket: &str, _window_id: u64, _lines: usize) -> Result<String, TransportError> {
        let st = self.state.lock().unwrap();
        Ok(self.render(&st))
    }
    async fn send_text(&self, _socket: &str, _window_id: u64, text: &str, _bp: bool) -> Result<(), TransportError> {
        let mut st = self.state.lock().unwrap();
        st.sent_texts.push(text.to_string());
        if text == "/model" {
            st.pending_open_picker = true;
        }
        Ok(())
    }
    async fn send_key(&self, _socket: &str, _window_id: u64, keys: &[&str]) -> Result<(), TransportError> {
        let mut st = self.state.lock().unwrap();
        for key in keys {
            st.sent_keys.push((*key).to_string());
            if *key == "Enter" && st.pending_open_picker {
                st.pending_open_picker = false;
                st.in_picker = true;
                st.tab_index = 0;
                continue;
            }
            if !st.in_picker { continue; }
            match *key {
                "Tab" => st.tab_index = (st.tab_index + 1) % 4,
                "Right" => match st.tab_index {
                    1 if st.planner_idx < 3 => st.planner_idx += 1,
                    3 if st.executor_idx < 3 => st.executor_idx += 1,
                    _ => {}
                },
                "Left" => match st.tab_index {
                    1 if st.planner_idx > 0 => st.planner_idx -= 1,
                    3 if st.executor_idx > 0 => st.executor_idx -= 1,
                    _ => {}
                },
                "Enter" | "Escape" => st.in_picker = false,
                _ => {}
            }
        }
        Ok(())
    }
    async fn launch_tab(&self, _s: &str, _c: &Path, _t: Option<&str>, _cmd: &[String]) -> Result<u64, TransportError> { Ok(1) }
    async fn omp_ipc_request(&self, pid: u32, _r: &OmpIpcRequest) -> Result<OmpIpcResponse, TransportError> {
        Err(TransportError::OmpIpcUnavailable(pid))
    }
}

#[tokio::test]
async fn control_agy_set_effort_ignores_orchestrator_in_status_bar_and_skips_slash_effort() {
    let t = PickerWithStatusBarTransport::new();
    control_agy_with_delay(
        &t,
        target(600),
        &CliControlAction::SetEffort("high".into()),
        Duration::ZERO,
    )
    .await
    .unwrap();
    {
        let st = t.state.lock().unwrap();
        assert_eq!(st.sent_texts, vec!["/model"]);
        assert_eq!(st.planner_idx, 2);
        assert_eq!(st.executor_idx, 1);
    }

    control_agy_with_delay(
        &t,
        target(600),
        &CliControlAction::SetEffort("executor:low".into()),
        Duration::ZERO,
    )
    .await
    .unwrap();
    {
        let st = t.state.lock().unwrap();
        assert_eq!(st.planner_idx, 2);
        assert_eq!(st.executor_idx, 0);
    }
}
