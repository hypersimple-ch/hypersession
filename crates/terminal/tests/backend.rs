use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use hypersession_core::{DispatchMode, PendingQuestion, QuestionOption, Agent, AgentCli, AgentStatus};
use hypersession_terminal::{
    AnswerDeliveryMethod, CliControlAction, DEFAULT_RESTORE_PROMPT, DiscoveryPaths,
    KittyForegroundProcess, KittyWindowInfo, KittyAgentBackend, OmpIpcRequest, OmpIpcResponse,
    RestoreAgentRequest, SpawnAgentRequest, TerminalTransport, TransportError, AgentBackend,
    AgentContext,
};

#[derive(Debug, Clone, PartialEq, Eq)]
enum Call {
    FocusWindow { socket: String, window_id: u64 },
    CloseWindow { socket: String, window_id: u64 },
    GetText { socket: String, window_id: u64, lines: usize },
    SendText { socket: String, window_id: u64, text: String, bracketed_paste: bool },
    SendKey { socket: String, window_id: u64, keys: Vec<String> },
    LaunchTab { socket: String, cwd: PathBuf, title: Option<String>, cmd: Vec<String> },
    OmpIpc { pid: u32, request: OmpIpcRequest },
}

#[derive(Default)]
struct RecordingTransport {
    sockets: Mutex<Vec<String>>,
    windows: Mutex<Vec<KittyWindowInfo>>,
    screen_text: Mutex<String>,
    calls: Mutex<Vec<Call>>,
    omp_models: Mutex<Vec<String>>,
    omp_ipc_available: Mutex<bool>,
}

impl RecordingTransport {
    fn with_omp_ipc() -> Arc<Self> {
        Arc::new(Self {
            omp_ipc_available: Mutex::new(true),
            ..Default::default()
        })
    }

    fn take_calls(&self) -> Vec<Call> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
}

#[async_trait::async_trait]
impl TerminalTransport for RecordingTransport {
    async fn discover_sockets(&self) -> Result<Vec<String>, TransportError> {
        Ok(self.sockets.lock().unwrap().clone())
    }

    async fn list_windows(&self, socket: &str) -> Result<Vec<KittyWindowInfo>, TransportError> {
        Ok(self
            .windows
            .lock()
            .unwrap()
            .iter()
            .filter(|w| w.socket == socket)
            .cloned()
            .collect())
    }

    async fn focus_window(&self, socket: &str, window_id: u64) -> Result<(), TransportError> {
        self.calls.lock().unwrap().push(Call::FocusWindow {
            socket: socket.to_string(),
            window_id,
        });
        Ok(())
    }

    async fn close_window(&self, socket: &str, window_id: u64) -> Result<(), TransportError> {
        self.calls.lock().unwrap().push(Call::CloseWindow {
            socket: socket.to_string(),
            window_id,
        });
        Ok(())
    }

    async fn get_text(
        &self,
        socket: &str,
        window_id: u64,
        lines: usize,
    ) -> Result<String, TransportError> {
        self.calls.lock().unwrap().push(Call::GetText {
            socket: socket.to_string(),
            window_id,
            lines,
        });
        Ok(self.screen_text.lock().unwrap().clone())
    }

    async fn send_text(
        &self,
        socket: &str,
        window_id: u64,
        text: &str,
        bracketed_paste: bool,
    ) -> Result<(), TransportError> {
        self.calls.lock().unwrap().push(Call::SendText {
            socket: socket.to_string(),
            window_id,
            text: text.to_string(),
            bracketed_paste,
        });
        Ok(())
    }

    async fn send_key(
        &self,
        socket: &str,
        window_id: u64,
        keys: &[&str],
    ) -> Result<(), TransportError> {
        self.calls.lock().unwrap().push(Call::SendKey {
            socket: socket.to_string(),
            window_id,
            keys: keys.iter().map(|k| (*k).to_string()).collect(),
        });
        Ok(())
    }

    async fn launch_tab(
        &self,
        socket: &str,
        cwd: &Path,
        title: Option<&str>,
        cmd: &[String],
    ) -> Result<u64, TransportError> {
        self.calls.lock().unwrap().push(Call::LaunchTab {
            socket: socket.to_string(),
            cwd: cwd.to_path_buf(),
            title: title.map(str::to_string),
            cmd: cmd.to_vec(),
        });
        Ok(42)
    }

    async fn omp_ipc_request(
        &self,
        pid: u32,
        request: &OmpIpcRequest,
    ) -> Result<OmpIpcResponse, TransportError> {
        self.calls.lock().unwrap().push(Call::OmpIpc {
            pid,
            request: request.clone(),
        });
        if !*self.omp_ipc_available.lock().unwrap() {
            return Err(TransportError::OmpIpcUnavailable(pid));
        }
        let models = matches!(request, OmpIpcRequest::ListModels)
            .then(|| self.omp_models.lock().unwrap().clone());
        Ok(OmpIpcResponse {
            ok: true,
            message: Some("ok".to_string()),
            models,
            error: None,
        })
    }
}

fn sample_agent(id: &str, cli: AgentCli, pid: u32, socket: Option<&str>, wid: Option<u64>) -> Agent {
    Agent {
        id: id.to_string(),
        cli,
        name: id.to_string(),
        adopted: false,
        pid,
        proc_start_time: None,
        kitty_socket: socket.map(str::to_string),
        kitty_window_id: wid,
        session_id: None,
        session_name: None,
        transcript_path: None,
        repo_path: PathBuf::from("/tmp/repo"),
        worktree_path: None,
        branch_name: None,
        model: None,
        status: AgentStatus::Idle,
        previous_status: None,
        attention_since: None,
        last_summary: None,
        needs_from_user: None,
        pending_question: None,
        last_turn_source: None,
        last_cursor: None,
        created_at: "2026-01-01T00:00:00Z".to_string(),
        updated_at: "2026-01-01T00:00:00Z".to_string(),
    }
}

fn sample_window(socket: &str, window_id: u64, pid: u32, focused: bool) -> KittyWindowInfo {
    KittyWindowInfo {
        socket: socket.to_string(),
        os_window_id: 1,
        tab_id: 1,
        window_id,
        pid,
        cwd: Some("/tmp/repo".to_string()),
        title: Some("test".to_string()),
        cmdline: vec!["bash".to_string()],
        foreground_processes: vec![],
        is_focused: focused,
        os_window_focused: focused,
        tab_focused: focused,
        window_focused: focused,
    }
}

#[tokio::test]
async fn dispatch_cancel_and_control_route_by_cli() {
    let transport = RecordingTransport::with_omp_ipc();
    let backend = KittyAgentBackend::new(transport.clone(), DiscoveryPaths::default_paths());

    let omp = sample_agent("omp-1", AgentCli::Omp, 100, Some("unix:/tmp/k"), Some(1));
    let agy = sample_agent("agy-1", AgentCli::Agy, 200, Some("unix:/tmp/k"), Some(2));

    backend.dispatch(&omp, "hello omp", DispatchMode::Steer).await.unwrap();
    backend.dispatch(&agy, "hello agy", DispatchMode::Interrupt).await.unwrap();
    backend.cancel(&omp).await.unwrap();
    backend.cancel(&agy).await.unwrap();
    backend
        .control(&omp, &CliControlAction::SetModel("anthropic/claude-opus-5-5".into()))
        .await
        .unwrap();
    backend
        .control(&agy, &CliControlAction::SetEffort("high".into()))
        .await
        .unwrap();

    let calls = transport.take_calls();
    assert!(matches!(
        &calls[0],
        Call::OmpIpc { pid: 100, request: OmpIpcRequest::Dispatch { text, mode: Some(DispatchMode::Steer) } } if text == "hello omp"
    ));
    assert_eq!(
        calls[1],
        Call::SendKey {
            socket: "unix:/tmp/k".into(),
            window_id: 2,
            keys: vec!["Escape".into()],
        }
    );
    assert_eq!(
        calls[2],
        Call::SendText {
            socket: "unix:/tmp/k".into(),
            window_id: 2,
            text: "hello agy".into(),
            bracketed_paste: true,
        }
    );
    assert_eq!(
        calls[3],
        Call::SendKey {
            socket: "unix:/tmp/k".into(),
            window_id: 2,
            keys: vec!["Enter".into()],
        }
    );
    assert!(matches!(
        &calls[4],
        Call::OmpIpc { pid: 100, request: OmpIpcRequest::Cancel }
    ));
    assert_eq!(
        calls[5],
        Call::SendKey {
            socket: "unix:/tmp/k".into(),
            window_id: 2,
            keys: vec!["Escape".into()],
        }
    );
    assert!(matches!(
        &calls[6],
        Call::OmpIpc { pid: 100, request: OmpIpcRequest::SetModel { model } } if model == "anthropic/claude-opus-5-5"
    ));
    assert_eq!(
        calls[7],
        Call::SendText {
            socket: "unix:/tmp/k".into(),
            window_id: 2,
            text: "/effort high".into(),
            bracketed_paste: false,
        }
    );
}

#[tokio::test]
async fn spawn_agent_builds_cli_command_and_extracts_foreground_pid() {
    let transport = Arc::new(RecordingTransport::default());
    *transport.sockets.lock().unwrap() = vec!["unix:/tmp/kitty-1".to_string()];
    let mut win = sample_window("unix:/tmp/kitty-1", 42, 500, false);
    win.foreground_processes.push(KittyForegroundProcess {
        pid: 777,
        cmdline: vec!["/usr/bin/agy".to_string()],
        cwd: Some("/tmp/repo".to_string()),
    });
    *transport.windows.lock().unwrap() = vec![win];

    let backend = KittyAgentBackend::new(transport.clone(), DiscoveryPaths::default_paths())
        .with_hypersession_bin("/usr/local/bin/hypersession");
    let handle = backend
        .spawn_agent(&SpawnAgentRequest {
            cli: AgentCli::Agy,
            cwd: PathBuf::from("/tmp/repo"),
            name: Some("agent-a".to_string()),
            model: Some("gemini-4-neon-high".to_string()),
            prompt: Some("fix tests".to_string()),
        })
        .await
        .unwrap();

    assert_eq!(handle.pid, 777);
    assert_eq!(handle.kitty_socket.as_deref(), Some("unix:/tmp/kitty-1"));
    assert_eq!(handle.kitty_window_id, Some(42));

    let calls = transport.take_calls();
    assert_eq!(
        calls[0],
        Call::LaunchTab {
            socket: "unix:/tmp/kitty-1".to_string(),
            cwd: PathBuf::from("/tmp/repo"),
            title: Some("agent-a".to_string()),
            cmd: vec![
                "/usr/local/bin/hypersession".to_string(),
                "run-agent".to_string(),
                "--cli".to_string(),
                "agy".to_string(),
                "--".to_string(),
                "agy".to_string(),
                "--model".to_string(),
                "gemini-4-neon-high".to_string(),
                "--prompt-interactive".to_string(),
                "fix tests".to_string(),
            ],
        }
    );
}

#[tokio::test]
async fn list_models_queries_only_live_omp_agents() {
    let transport = RecordingTransport::with_omp_ipc();
    *transport.omp_models.lock().unwrap() = vec!["custom/model-a".to_string()];
    let backend = KittyAgentBackend::new(transport.clone(), DiscoveryPaths::default_paths());

    let agents = vec![
        sample_agent("omp-live", AgentCli::Omp, 111, Some("unix:/tmp/k"), Some(1)),
        sample_agent("omp-no-pid", AgentCli::Omp, 0, Some("unix:/tmp/k"), Some(2)),
        sample_agent("agy-live", AgentCli::Agy, 222, Some("unix:/tmp/k"), Some(3)),
    ];

    let models = backend.list_models(&agents).await.unwrap();
    assert_eq!(models, vec!["custom/model-a".to_string()]);
    assert_eq!(
        transport.take_calls(),
        vec![Call::OmpIpc {
            pid: 111,
            request: OmpIpcRequest::ListModels,
        }]
    );
}

#[tokio::test]
async fn present_agent_and_focus_check_handle_non_kitty_agents() {
    let transport = Arc::new(RecordingTransport::default());
    *transport.windows.lock().unwrap() = vec![sample_window("unix:/tmp/k", 7, 100, true)];
    let backend = KittyAgentBackend::new(transport.clone(), DiscoveryPaths::default_paths());

    let kitty_agent = sample_agent("k-1", AgentCli::Agy, 100, Some("unix:/tmp/k"), Some(7));
    let non_kitty_agent = sample_agent("nk-1", AgentCli::Omp, 200, None, None);

    backend.present_agent(&non_kitty_agent).await.unwrap();
    assert!(transport.take_calls().is_empty());

    assert_eq!(backend.is_agent_focused(&non_kitty_agent).await, None);
    assert_eq!(backend.is_agent_focused(&kitty_agent).await, Some(true));

    backend.present_agent(&kitty_agent).await.unwrap();
    assert_eq!(
        transport.take_calls(),
        vec![Call::FocusWindow {
            socket: "unix:/tmp/k".to_string(),
            window_id: 7,
        }]
    );
}

#[tokio::test]
async fn read_context_falls_back_to_screen_text() {
    let transport = Arc::new(RecordingTransport::default());
    *transport.screen_text.lock().unwrap() = "hello screen".to_string();
    let backend = KittyAgentBackend::new(transport.clone(), DiscoveryPaths::default_paths());

    let agent = sample_agent("agy-1", AgentCli::Agy, 100, Some("unix:/tmp/k"), Some(3));
    let ctx = backend.read_context(&agent, 5).await.unwrap();
    assert_eq!(
        ctx,
        AgentContext::ScreenText {
            text: "hello screen".to_string(),
        }
    );
    assert_eq!(
        transport.take_calls(),
        vec![Call::GetText {
            socket: "unix:/tmp/k".to_string(),
            window_id: 3,
            lines: 30,
        }]
    );
}

#[tokio::test]
async fn answer_question_delivers_via_kitty_adapter() {
    let transport = Arc::new(RecordingTransport::default());
    *transport.screen_text.lock().unwrap() = "Working...".to_string();
    let backend = KittyAgentBackend::new(transport.clone(), DiscoveryPaths::default_paths());

    let agent = sample_agent("agy-q", AgentCli::Agy, 100, Some("unix:/tmp/k"), Some(9));
    let q = PendingQuestion {
        request_id: "r1".into(),
        question: "Pick one".into(),
        options: vec![
            QuestionOption {
                id: "1".into(),
                label: "Alpha".into(),
                description: None,
                selected: true,
            },
            QuestionOption {
                id: "2".into(),
                label: "Beta".into(),
                description: None,
                selected: false,
            },
        ],
        multi_select: false,
        questions: Vec::new(),
        current_index: 0,
        answered: Vec::new(),
        raw_html: None,
        created_at: "2026-01-01T00:00:00Z".into(),
    };

    let result = backend.answer_question(&agent, &q, "Beta").await.unwrap();
    assert_eq!(result.delivery_method, AnswerDeliveryMethod::OptionKeypress);
}

#[tokio::test]
async fn discover_for_reconcile_reports_closed_kitty_windows() {
    let tmp = tempfile::tempdir().unwrap();
    let proc_root = tmp.path().join("proc");
    let pid_dir = proc_root.join("1234");
    std::fs::create_dir_all(&pid_dir).unwrap();
    std::fs::write(pid_dir.join("stat"), "1234 (agy) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 99999\n").unwrap();

    let paths = DiscoveryPaths {
        hypersession_agents_dir: tmp.path().join("hs_agents"),
        session_bridge_dir: tmp.path().join("omp_bridge"),
        proc_root,
        agy_summaries_db_path: None,
    };

    let transport = Arc::new(RecordingTransport::default());
    *transport.sockets.lock().unwrap() = vec!["unix:/tmp/k".to_string()];
    // Socket reachable, but window 55 is NOT in list_windows.
    *transport.windows.lock().unwrap() = vec![];

    let backend = KittyAgentBackend::new(transport, paths);
    let mut existing = sample_agent("w-closed", AgentCli::Agy, 1234, Some("unix:/tmp/k"), Some(55));
    existing.proc_start_time = Some(99999);

    let report = backend.discover_for_reconcile(&[existing]).await.unwrap();
    assert!(report.discovered.is_empty());
    assert_eq!(report.dead_agent_ids, vec!["w-closed".to_string()]);
    assert!(report.cleanly_exited_agent_ids.is_empty());
}

#[tokio::test]
async fn discover_for_reconcile_consumes_clean_exit_markers_and_applies_agy_fallback() {
    let tmp = tempfile::tempdir().unwrap();
    let hs_agents = tmp.path().join("hs_agents");
    let clean_exits = tmp.path().join("clean-exits");
    let proc_root = tmp.path().join("proc");
    std::fs::create_dir_all(&proc_root).unwrap();

    let paths = DiscoveryPaths {
        hypersession_agents_dir: hs_agents,
        session_bridge_dir: tmp.path().join("omp_bridge"),
        proc_root,
        agy_summaries_db_path: None,
    };

    // Marker for dead agy (pid 101, start 500) and dead omp (pid 102, start 600).
    let m1 = hypersession_terminal::write_clean_exit_marker(
        &clean_exits,
        AgentCli::Agy,
        101,
        Some(500),
    )
    .unwrap();
    let m2 = hypersession_terminal::write_clean_exit_marker(
        &clean_exits,
        AgentCli::Omp,
        102,
        Some(600),
    )
    .unwrap();

    let transport = Arc::new(RecordingTransport::default());
    *transport.sockets.lock().unwrap() = vec!["unix:/tmp/k".to_string()];
    // Window 10 and 11 are still open at the shell on reachable socket unix:/tmp/k.
    *transport.windows.lock().unwrap() = vec![
        sample_window("unix:/tmp/k", 10, 9001, false),
        sample_window("unix:/tmp/k", 11, 9002, false),
    ];

    let backend = KittyAgentBackend::new(transport, paths);

    let mut agy_marked = sample_agent("agy-marked", AgentCli::Agy, 101, Some("unix:/tmp/k"), Some(99));
    agy_marked.proc_start_time = Some(500);
    agy_marked.status = AgentStatus::Running;

    let mut omp_marked = sample_agent("omp-marked", AgentCli::Omp, 102, Some("unix:/tmp/k"), Some(98));
    omp_marked.proc_start_time = Some(600);
    omp_marked.status = AgentStatus::Running;

    let mut agy_fallback_idle =
        sample_agent("agy-idle-open", AgentCli::Agy, 201, Some("unix:/tmp/k"), Some(10));
    agy_fallback_idle.adopted = true;
    agy_fallback_idle.status = AgentStatus::Idle;

    let mut agy_spawned_idle_open =
        sample_agent("agy-spawned-idle-open", AgentCli::Agy, 205, Some("unix:/tmp/k"), Some(10));
    agy_spawned_idle_open.adopted = false;
    agy_spawned_idle_open.status = AgentStatus::Idle;

    let mut agy_fallback_running =
        sample_agent("agy-running-open", AgentCli::Agy, 202, Some("unix:/tmp/k"), Some(11));
    agy_fallback_running.adopted = true;
    agy_fallback_running.status = AgentStatus::Running;

    let mut agy_idle_closed =
        sample_agent("agy-idle-closed", AgentCli::Agy, 203, Some("unix:/tmp/k"), Some(12));
    agy_idle_closed.adopted = true;
    agy_idle_closed.status = AgentStatus::Idle;

    let mut omp_unmarked_open =
        sample_agent("omp-idle-open", AgentCli::Omp, 204, Some("unix:/tmp/k"), Some(10));
    omp_unmarked_open.status = AgentStatus::Idle;

    let report = backend
        .discover_for_reconcile(&[
            agy_marked,
            omp_marked,
            agy_fallback_idle,
            agy_spawned_idle_open,
            agy_fallback_running,
            agy_idle_closed,
            omp_unmarked_open,
        ])
        .await
        .unwrap();

    // Markers consumed and deleted.
    assert!(!m1.exists());
    assert!(!m2.exists());

    assert_eq!(
        report.cleanly_exited_agent_ids,
        vec![
            "agy-marked".to_string(),
            "omp-marked".to_string(),
            "agy-idle-open".to_string(),
        ]
    );
    assert_eq!(
        report.dead_agent_ids,
        vec![
            "agy-spawned-idle-open".to_string(),
            "agy-running-open".to_string(),
            "agy-idle-closed".to_string(),
            "omp-idle-open".to_string(),
        ]
    );
}

#[tokio::test]
async fn close_agent_closes_kitty_window_when_present_and_noops_otherwise() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = DiscoveryPaths {
        hypersession_agents_dir: tmp.path().join("hs_agents"),
        session_bridge_dir: tmp.path().join("omp_bridge"),
        proc_root: tmp.path().join("proc"),
        agy_summaries_db_path: None,
    };
    let transport = Arc::new(RecordingTransport::default());
    let backend = KittyAgentBackend::new(transport.clone(), paths);

    let with_kitty = sample_agent("w-kitty", AgentCli::Agy, 1111, Some("unix:/tmp/k"), Some(77));
    backend.close_agent(&with_kitty).await.unwrap();
    assert_eq!(
        transport.take_calls(),
        vec![Call::CloseWindow {
            socket: "unix:/tmp/k".to_string(),
            window_id: 77,
        }]
    );

    let without_kitty = sample_agent("w-headless", AgentCli::Omp, 2222, None, None);
    backend.close_agent(&without_kitty).await.unwrap();
    assert!(transport.take_calls().is_empty());
}

#[tokio::test]
async fn spawn_agent_auto_trusts_agy_workspace_only() {
    let tmp = tempfile::tempdir().unwrap();
    let agy_settings = tmp.path().join("settings.json");
    let agy_cwd = tmp.path().join("wt-agy");
    let omp_cwd = tmp.path().join("wt-omp");
    std::fs::create_dir_all(&agy_cwd).unwrap();
    std::fs::create_dir_all(&omp_cwd).unwrap();

    let transport = Arc::new(RecordingTransport::default());
    *transport.sockets.lock().unwrap() = vec!["unix:/tmp/k".to_string()];

    let backend = KittyAgentBackend::new(transport, DiscoveryPaths::default_paths())
        .with_agy_settings_path(Some(agy_settings.clone()));

    // Spawning omp must not create/modify AGY settings.json
    backend
        .spawn_agent(&SpawnAgentRequest {
            cli: AgentCli::Omp,
            cwd: omp_cwd,
            name: Some("omp-agent".into()),
            model: None,
            prompt: None,
        })
        .await
        .unwrap();
    assert!(!agy_settings.exists());

    // Spawning agy adds cwd to trustedWorkspaces
    backend
        .spawn_agent(&SpawnAgentRequest {
            cli: AgentCli::Agy,
            cwd: agy_cwd.clone(),
            name: Some("agy-agent".into()),
            model: Some("gemini-pro-orchestrator-neon".into()),
            prompt: None,
        })
        .await
        .unwrap();

    let parsed: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&agy_settings).unwrap()).unwrap();
    let canonical_agy = std::fs::canonicalize(&agy_cwd).unwrap();
    assert_eq!(
        parsed["trustedWorkspaces"],
        serde_json::json!([canonical_agy.to_string_lossy()])
    );
}

#[tokio::test]
async fn backend_dispatch_and_slash_commands_respect_agy_settings_without_affecting_omp() {
    let tmp = tempfile::tempdir().unwrap();
    let agy_settings = tmp.path().join("settings.json");

    let transport = RecordingTransport::with_omp_ipc();
    let backend = KittyAgentBackend::new(transport.clone(), DiscoveryPaths::default_paths())
        .with_agy_settings_path(Some(agy_settings.clone()));

    let agy = sample_agent("agy-1", AgentCli::Agy, 200, Some("unix:/tmp/k"), Some(2));
    let omp = sample_agent("omp-1", AgentCli::Omp, 100, Some("unix:/tmp/k"), Some(1));

    // Default / queue settings: agy Steer -> alt+m, Queue -> Enter, Interrupt -> Escape + Enter.
    std::fs::write(&agy_settings, r#"{"queuedMessages": "queue"}"#).unwrap();
    backend.dispatch(&agy, "mid-turn", DispatchMode::Steer).await.unwrap();
    backend.dispatch(&agy, "wait-turn", DispatchMode::Queue).await.unwrap();
    backend.dispatch(&agy, "stop-turn", DispatchMode::Interrupt).await.unwrap();
    backend
        .dispatch_slash_command(&agy, "/grill-me now", DispatchMode::Steer)
        .await
        .unwrap();
    backend
        .dispatch_slash_command(&agy, "/grill-me later", DispatchMode::Queue)
        .await
        .unwrap();
    // omp slash command must keep pressing Enter even under agy's queue config.
    backend
        .dispatch_slash_command(&omp, "/skill:grill-me", DispatchMode::Steer)
        .await
        .unwrap();

    let keys: Vec<(u64, Vec<String>)> = transport
        .take_calls()
        .into_iter()
        .filter_map(|c| match c {
            Call::SendKey { window_id, keys, .. } => Some((window_id, keys)),
            _ => None,
        })
        .collect();
    assert_eq!(
        keys,
        vec![
            (2, vec!["alt+m".into()]),
            (2, vec!["Enter".into()]),
            (2, vec!["Escape".into()]),
            (2, vec!["Enter".into()]),
            (2, vec!["alt+m".into()]),
            (2, vec!["Enter".into()]),
            (1, vec!["Enter".into()]),
        ]
    );

    // send-immediately flips agy's submit keys.
    std::fs::write(&agy_settings, r#"{"queuedMessages": "send-immediately"}"#).unwrap();
    backend.dispatch(&agy, "mid-turn", DispatchMode::Steer).await.unwrap();
    backend.dispatch(&agy, "wait-turn", DispatchMode::Queue).await.unwrap();
    backend
        .dispatch_slash_command(&agy, "/grill-me later", DispatchMode::Queue)
        .await
        .unwrap();

    let keys: Vec<(u64, Vec<String>)> = transport
        .take_calls()
        .into_iter()
        .filter_map(|c| match c {
            Call::SendKey { window_id, keys, .. } => Some((window_id, keys)),
            _ => None,
        })
        .collect();
    assert_eq!(
        keys,
        vec![
            (2, vec!["Enter".into()]),
            (2, vec!["alt+m".into()]),
            (2, vec!["alt+m".into()]),
        ]
    );
}

#[tokio::test]
async fn focus_tui_uses_direct_target_or_discovers_by_pid_and_errors_when_missing() {
    use hypersession_terminal::TuiWindowTarget;

    let tmp = tempfile::tempdir().unwrap();
    let transport = Arc::new(RecordingTransport::default());
    *transport.sockets.lock().unwrap() = vec!["unix:/tmp/kitty-999".to_string()];
    *transport.windows.lock().unwrap() = vec![KittyWindowInfo {
        socket: "unix:/tmp/kitty-999".to_string(),
        os_window_id: 1,
        tab_id: 18,
        window_id: 38,
        pid: 4242,
        cwd: None,
        title: Some("hypersession".to_string()),
        cmdline: vec!["hypersession".to_string()],
        foreground_processes: vec![KittyForegroundProcess {
            pid: 5555,
            cmdline: vec!["hypersession".to_string()],
            cwd: None,
        }],
        is_focused: false,
        os_window_focused: true,
        tab_focused: false,
        window_focused: false,
    }];

    let backend = KittyAgentBackend::new(
        transport.clone(),
        DiscoveryPaths {
            hypersession_agents_dir: tmp.path().join("agents"),
            session_bridge_dir: tmp.path().join("bridge"),
            proc_root: tmp.path().join("proc"),
            agy_summaries_db_path: None,
        },
    )
    .with_hyprland_raise(false);

    // 1. Direct target with socket + window_id.
    backend
        .focus_tui(
            &TuiWindowTarget {
                kitty_socket: Some("unix:/tmp/kitty-999".to_string()),
                kitty_window_id: Some(38),
                kitty_pid: Some(999),
            },
            0,
        )
        .await
        .unwrap();
    assert_eq!(
        transport.take_calls(),
        vec![Call::FocusWindow {
            socket: "unix:/tmp/kitty-999".to_string(),
            window_id: 38,
        }]
    );

    // 2. Fallback discovery by foreground PID.
    backend
        .focus_tui(&TuiWindowTarget::default(), 5555)
        .await
        .unwrap();
    assert_eq!(
        transport.take_calls(),
        vec![Call::FocusWindow {
            socket: "unix:/tmp/kitty-999".to_string(),
            window_id: 38,
        }]
    );

    // 3. Error when no matching window exists.
    let err = backend
        .focus_tui(&TuiWindowTarget::default(), 99999)
        .await
        .unwrap_err();
    assert!(matches!(err, TransportError::SocketUnavailable(_)));
}

#[tokio::test]
async fn restore_agent_builds_exact_cli_commands() {
    let tmp = tempfile::tempdir().unwrap();
    let transport = Arc::new(RecordingTransport::default());
    *transport.sockets.lock().unwrap() = vec!["unix:/tmp/kitty-1".to_string()];

    let backend = KittyAgentBackend::new(
        transport.clone(),
        DiscoveryPaths {
            hypersession_agents_dir: tmp.path().join("agents"),
            session_bridge_dir: tmp.path().join("bridge"),
            proc_root: tmp.path().join("proc"),
            agy_summaries_db_path: None,
        },
    )
    .with_hypersession_bin("/fake/hypersession")
    .with_agy_settings_path(None);

    let cwd = tmp.path().join("repo");
    std::fs::create_dir_all(&cwd).unwrap();

    // 1. omp + session_id + resume_turn=true -> omp --restore <id> (no --model)
    let h = backend
        .restore_agent(&RestoreAgentRequest {
            cli: AgentCli::Omp,
            cwd: cwd.clone(),
            name: Some("Milou".into()),
            model: Some("anthropic/claude-sonnet-5-5".into()),
            session_id: Some("omp-sess-1".into()),
            resume_turn: true,
            prompt: Some("ignored".into()),
        })
        .await
        .unwrap();
    assert_eq!(h.session_id.as_deref(), Some("omp-sess-1"));
    assert_eq!(
        transport.take_calls(),
        vec![Call::LaunchTab {
            socket: "unix:/tmp/kitty-1".into(),
            cwd: cwd.clone(),
            title: Some("Milou".into()),
            cmd: vec!["omp".into(), "--restore".into(), "omp-sess-1".into()],
        }]
    );

    // 2. omp + session_id + resume_turn=false -> omp --resume <id> (no --model)
    backend
        .restore_agent(&RestoreAgentRequest {
            cli: AgentCli::Omp,
            cwd: cwd.clone(),
            name: Some("Milou".into()),
            model: Some("anthropic/claude-sonnet-5-5".into()),
            session_id: Some("omp-sess-2".into()),
            resume_turn: false,
            prompt: None,
        })
        .await
        .unwrap();
    assert_eq!(
        transport.take_calls(),
        vec![Call::LaunchTab {
            socket: "unix:/tmp/kitty-1".into(),
            cwd: cwd.clone(),
            title: Some("Milou".into()),
            cmd: vec!["omp".into(), "--resume".into(), "omp-sess-2".into()],
        }]
    );

    // 3. agy + session_id + resume_turn=true (default prompt)
    backend
        .restore_agent(&RestoreAgentRequest {
            cli: AgentCli::Agy,
            cwd: cwd.clone(),
            name: Some("Paf".into()),
            model: Some("gemini-4-neon-high".into()),
            session_id: Some("conv-1".into()),
            resume_turn: true,
            prompt: None,
        })
        .await
        .unwrap();
    assert_eq!(
        transport.take_calls(),
        vec![Call::LaunchTab {
            socket: "unix:/tmp/kitty-1".into(),
            cwd: cwd.clone(),
            title: Some("Paf".into()),
            cmd: vec![
                "/fake/hypersession".into(),
                "run-agent".into(),
                "--cli".into(),
                "agy".into(),
                "--".into(),
                "agy".into(),
                "--conversation".into(),
                "conv-1".into(),
                "--prompt-interactive".into(),
                DEFAULT_RESTORE_PROMPT.into(),
            ],
        }]
    );

    // 4. agy + session_id + resume_turn=true (explicit prompt)
    backend
        .restore_agent(&RestoreAgentRequest {
            cli: AgentCli::Agy,
            cwd: cwd.clone(),
            name: Some("Paf".into()),
            model: Some("gemini-4-neon-high".into()),
            session_id: Some("conv-1".into()),
            resume_turn: true,
            prompt: Some("Finish the migration.".into()),
        })
        .await
        .unwrap();
    assert_eq!(
        transport.take_calls(),
        vec![Call::LaunchTab {
            socket: "unix:/tmp/kitty-1".into(),
            cwd: cwd.clone(),
            title: Some("Paf".into()),
            cmd: vec![
                "/fake/hypersession".into(),
                "run-agent".into(),
                "--cli".into(),
                "agy".into(),
                "--".into(),
                "agy".into(),
                "--conversation".into(),
                "conv-1".into(),
                "--prompt-interactive".into(),
                "Finish the migration.".into(),
            ],
        }]
    );

    // 5. agy + session_id + resume_turn=false
    backend
        .restore_agent(&RestoreAgentRequest {
            cli: AgentCli::Agy,
            cwd: cwd.clone(),
            name: Some("Paf".into()),
            model: Some("gemini-4-neon-high".into()),
            session_id: Some("conv-2".into()),
            resume_turn: false,
            prompt: None,
        })
        .await
        .unwrap();
    assert_eq!(
        transport.take_calls(),
        vec![Call::LaunchTab {
            socket: "unix:/tmp/kitty-1".into(),
            cwd: cwd.clone(),
            title: Some("Paf".into()),
            cmd: vec![
                "/fake/hypersession".into(),
                "run-agent".into(),
                "--cli".into(),
                "agy".into(),
                "--".into(),
                "agy".into(),
                "--conversation".into(),
                "conv-2".into(),
            ],
        }]
    );

    // 6. omp without session_id -> fresh launch with --model
    backend
        .restore_agent(&RestoreAgentRequest {
            cli: AgentCli::Omp,
            cwd: cwd.clone(),
            name: Some("Jack".into()),
            model: Some("anthropic/claude-sonnet-5-5".into()),
            session_id: None,
            resume_turn: false,
            prompt: None,
        })
        .await
        .unwrap();
    assert_eq!(
        transport.take_calls(),
        vec![Call::LaunchTab {
            socket: "unix:/tmp/kitty-1".into(),
            cwd: cwd.clone(),
            title: Some("Jack".into()),
            cmd: vec![
                "omp".into(),
                "--model".into(),
                "anthropic/claude-sonnet-5-5".into(),
            ],
        }]
    );

    // 7. agy without session_id -> run-agent wrapped fresh launch with --model
    backend
        .restore_agent(&RestoreAgentRequest {
            cli: AgentCli::Agy,
            cwd: cwd.clone(),
            name: Some("Groot".into()),
            model: Some("gemini-4-neon-high".into()),
            session_id: None,
            resume_turn: false,
            prompt: None,
        })
        .await
        .unwrap();
    assert_eq!(
        transport.take_calls(),
        vec![Call::LaunchTab {
            socket: "unix:/tmp/kitty-1".into(),
            cwd,
            title: Some("Groot".into()),
            cmd: vec![
                "/fake/hypersession".into(),
                "run-agent".into(),
                "--cli".into(),
                "agy".into(),
                "--".into(),
                "agy".into(),
                "--model".into(),
                "gemini-4-neon-high".into(),
            ],
        }]
    );
}
