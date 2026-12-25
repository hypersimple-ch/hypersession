use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use hypersession_core::{
    AppConfig, AttentionItem, AttentionReason, CtlRequest, FrontendCommand, FrontendOutcome,
    OrchestratorRole, RuntimeFrontend, Store, Agent, AgentCli, AgentStatus,
};
use hypersession_daemon::DaemonRuntime;
use hypersession_orchestrator::OrchestratorController;
use hypersession_terminal::DiscoveryPaths;
use hypersession_tools::{GROUP_ATTENTION, GROUP_AGENTS_READ, builtin_tool_registry};

mod support;
#[path = "support/fake_backend.rs"]
mod fake_backend;

fn test_runtime() -> (Arc<DaemonRuntime>, Arc<Store>) {
    let config = AppConfig::from_map(&std::collections::HashMap::new()).unwrap();
    let store = Arc::new(Store::open_in_memory().unwrap());
    let transport = Arc::new(support::NoopTransport);
    let paths = DiscoveryPaths {
        hypersession_agents_dir: PathBuf::from("/tmp/hypersession-nonexistent-22-ctrl"),
        session_bridge_dir: PathBuf::from("/tmp/hypersession-nonexistent-22-ctrl-omp"),
        proc_root: PathBuf::from("/proc"),
        agy_summaries_db_path: None,
    };
    let runtime = Arc::new(DaemonRuntime::with_transport(
        &config,
        store.clone(),
        transport,
        paths,
    ));
    (runtime, store)
}

fn sample_agent(id: &str, name: &str) -> Agent {
    Agent {
        id: id.to_string(),
        cli: AgentCli::Omp,
        name: name.to_string(),
        adopted: false,
        pid: 4242,
        proc_start_time: Some(99),
        kitty_socket: None,
        kitty_window_id: None,
        session_id: None,
        session_name: None,
        transcript_path: None,
        repo_path: PathBuf::from("/tmp/repo"),
        worktree_path: None,
        branch_name: Some("main".to_string()),
        model: None,
        status: AgentStatus::Running,
        previous_status: None,
        last_summary: Some("Working".to_string()),
        needs_from_user: None,
        pending_question: None,
        last_turn_source: None,
        last_cursor: None,
        created_at: "2026-01-01T00:00:00Z".to_string(),
        updated_at: "2026-01-01T00:00:00Z".to_string(),
    }
}

#[tokio::test]
async fn controller_unifies_runtime_tools_and_streaming_messages() {
    let (runtime, store) = test_runtime();
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let controller = OrchestratorController::new(runtime.clone(), registry.clone());

    let w = sample_agent("w1", "Auth");
    store.upsert_agent(&w).unwrap();
    store
        .upsert_attention(&AttentionItem {
            id: "a1".to_string(),
            agent_id: "w1".to_string(),
            agent_name: "Auth".to_string(),
            reason: AttentionReason::NeedsInput,
            summary: "Need approval".to_string(),
            needs_from_user: Some("OK?".to_string()),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        })
        .unwrap();
    runtime.append_streaming_delta(OrchestratorRole::Assistant, Some("s1"), "On it");

    let snap = controller.snapshot();
    assert_eq!(snap.agents.len(), 1);
    assert_eq!(snap.attention.len(), 1);
    assert_eq!(snap.tools.len(), 14);
    assert!(snap.tools.iter().all(|t| t.enabled));
    assert_eq!(snap.streaming_messages.len(), 1);
    assert_eq!(snap.streaming_messages[0].text, "On it");
}

#[tokio::test]
async fn controller_executes_tool_toggles_and_notifies_subscribers() {
    let (runtime, _store) = test_runtime();
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let controller = OrchestratorController::new(runtime, registry.clone());
    let mut rx = controller.subscribe();

    controller
        .execute(FrontendCommand::SetToolEnabled {
            name: "list_agents".to_string(),
            enabled: false,
        })
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(1), rx.changed())
        .await
        .expect("subscriber should be notified on tool toggle")
        .unwrap();

    let snap = controller.snapshot();
    let list_agents = snap
        .tools
        .iter()
        .find(|t| t.name == "list_agents")
        .expect("list_agents summary");
    assert!(!list_agents.enabled);
    assert!(!registry.is_tool_enabled("list_agents"));

    controller
        .execute(FrontendCommand::SetToolGroupEnabled {
            group: GROUP_ATTENTION.to_string(),
            enabled: false,
        })
        .await
        .unwrap();
    assert!(!registry.is_group_enabled(GROUP_ATTENTION));
    assert!(registry.is_group_enabled(GROUP_AGENTS_READ));

    let err = controller
        .execute(FrontendCommand::SetToolEnabled {
            name: "does_not_exist".to_string(),
            enabled: false,
        })
        .await
        .unwrap_err();
    assert!(err.message.contains("unknown tool"));
}

#[tokio::test]
async fn controller_executes_ctl_focus_and_acknowledge_commands() {
    let (runtime, store) = test_runtime();
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let controller = OrchestratorController::new(runtime, registry);

    let w = sample_agent("w1", "Nav");
    store.upsert_agent(&w).unwrap();
    store
        .upsert_attention(&AttentionItem {
            id: "a1".to_string(),
            agent_id: "w1".to_string(),
            agent_name: "Nav".to_string(),
            reason: AttentionReason::Completed,
            summary: "Done".to_string(),
            needs_from_user: None,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        })
        .unwrap();

    let ctl_out = controller
        .execute(FrontendCommand::Ctl {
            request: CtlRequest::Mute,
        })
        .await
        .unwrap();
    assert!(matches!(ctl_out, FrontendOutcome::Ctl { .. }));
    assert!(controller.snapshot().status.muted);

    controller
        .execute(FrontendCommand::SwitchFocus {
            agent_id: "w1".to_string(),
        })
        .await
        .unwrap();
    assert_eq!(
        controller.snapshot().status.focused_agent_id.as_deref(),
        Some("w1")
    );
    // State-derived Attention Queue retains the Agent after SwitchFocus.
    assert_eq!(controller.snapshot().attention.len(), 1);

    store
        .upsert_attention(&AttentionItem {
            id: "a2".to_string(),
            agent_id: "w1".to_string(),
            agent_name: "Nav".to_string(),
            reason: AttentionReason::NeedsInput,
            summary: "Question".to_string(),
            needs_from_user: Some("Yes or no?".to_string()),
            created_at: "2026-01-01T00:01:00Z".to_string(),
            updated_at: "2026-01-01T00:01:00Z".to_string(),
        })
        .unwrap();

    let ack = controller
        .execute(FrontendCommand::AcknowledgeAttention {
            agent_id: "w1".to_string(),
        })
        .await
        .unwrap();
    assert_eq!(
        ack,
        FrontendOutcome::AttentionAcknowledged { acknowledged: true }
    );
    assert!(controller.snapshot().attention.is_empty());
}

#[tokio::test]
async fn controller_subscribe_forwards_external_runtime_and_registry_changes() {
    let (runtime, _store) = test_runtime();
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let controller = OrchestratorController::new(runtime.clone(), registry.clone());
    let mut rx = controller.subscribe();

    runtime.append_streaming_delta(OrchestratorRole::User, None, "hello");
    tokio::time::timeout(Duration::from_secs(1), rx.changed())
        .await
        .expect("should forward runtime revision")
        .unwrap();
    assert_eq!(controller.snapshot().streaming_messages[0].text, "hello");

    registry.set_tool_enabled("list_projects", false).unwrap();
    tokio::time::timeout(Duration::from_secs(1), rx.changed())
        .await
        .expect("should forward registry revision")
        .unwrap();
    let proj = controller
        .snapshot()
        .tools
        .into_iter()
        .find(|t| t.name == "list_projects")
        .unwrap();
    assert!(!proj.enabled);
}

#[tokio::test]
async fn controller_loads_and_saves_settings_in_sqlite() {
    let (runtime, _store) = test_runtime();
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let db_path = PathBuf::from("/tmp/test-ctrl.db");
    let sock_path = PathBuf::from("/tmp/test-ctrl.sock");
    let controller = OrchestratorController::with_paths(
        runtime,
        registry,
        db_path.clone(),
        sock_path.clone(),
    );

    // Initially empty SQLite returns defaults.
    let loaded = controller
        .execute(FrontendCommand::LoadSettings)
        .await
        .unwrap();
    let FrontendOutcome::SettingsLoaded { mut config } = loaded else {
        panic!("expected SettingsLoaded, got {loaded:?}");
    };
    assert_eq!(config.db_path, db_path);
    assert_eq!(config.socket_path, sock_path);

    // Save updated settings and reload.
    config.default_agent_cli = AgentCli::Agy;
    config.default_agent_model = Some("gemini-4-neon-high".into());
    config.gemini_api_key = Some("sk-gem-test".into());
    let saved = controller
        .execute(FrontendCommand::SaveSettings {
            config: config.clone(),
        })
        .await
        .unwrap();
    assert_eq!(saved, FrontendOutcome::Ack);

    let reloaded = controller
        .execute(FrontendCommand::LoadSettings)
        .await
        .unwrap();
    let FrontendOutcome::SettingsLoaded { config: got } = reloaded else {
        panic!("expected SettingsLoaded, got {reloaded:?}");
    };
    assert_eq!(got.default_agent_cli, AgentCli::Agy);
    assert_eq!(got.default_agent_model.as_deref(), Some("gemini-4-neon-high"));
    assert_eq!(got.gemini_api_key.as_deref(), Some("sk-gem-test"));
}

#[tokio::test]
async fn controller_executes_restore_restore_all_and_archive_commands() {
    let tmp = tempfile::tempdir().unwrap();
    let existing_repo = tmp.path().join("repo-ok");
    std::fs::create_dir_all(&existing_repo).unwrap();
    let missing_repo = tmp.path().join("repo-missing");

    let config = AppConfig::from_map(&std::collections::HashMap::new()).unwrap();
    let store = Arc::new(Store::open_in_memory().unwrap());
    let backend = Arc::new(fake_backend::FakeAgentBackend::default().with_kitty_spawn());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &config,
        store.clone(),
        backend,
    ));
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let controller = OrchestratorController::new(runtime.clone(), registry);

    // Seed an active focused agent, two interrupted agents with valid dirs, and one with missing dir.
    let mut active = sample_agent("w-live", "Live");
    active.repo_path = existing_repo.clone();
    store.upsert_agent(&active).unwrap();
    store.set_focus(Some("w-live")).unwrap();

    let mut i1 = sample_agent("w-i1", "Alpha");
    i1.repo_path = existing_repo.clone();
    i1.status = AgentStatus::Interrupted;
    i1.previous_status = Some(AgentStatus::Running);
    i1.session_id = Some("sess-1".into());
    store.upsert_agent(&i1).unwrap();
    store
        .upsert_attention(&AttentionItem {
            id: "att-i1".into(),
            agent_id: "w-i1".into(),
            agent_name: "Alpha".into(),
            reason: AttentionReason::Interrupted,
            summary: "Stopped unexpectedly".into(),
            needs_from_user: Some("Restore or archive".into()),
            created_at: "2026-01-01T00:00:00Z".into(),
            updated_at: "2026-01-01T00:00:00Z".into(),
        })
        .unwrap();

    let mut i2 = sample_agent("w-i2", "Beta");
    i2.repo_path = existing_repo.clone();
    i2.status = AgentStatus::Interrupted;
    i2.previous_status = Some(AgentStatus::Idle);
    store.upsert_agent(&i2).unwrap();

    let mut i3 = sample_agent("w-i3", "Broken");
    i3.repo_path = missing_repo;
    i3.status = AgentStatus::Interrupted;
    i3.previous_status = Some(AgentStatus::Running);
    store.upsert_agent(&i3).unwrap();

    // RestoreAgent shifts Focus by default and clears previous_status + attention.
    let restored_out = controller
        .execute(FrontendCommand::RestoreAgent {
            agent_id: "w-i1".into(),
            resume_turn: None,
            prompt: None,
            focus: true,
        })
        .await
        .unwrap();
    let FrontendOutcome::AgentRestored { agent: restored } = restored_out else {
        panic!("expected AgentRestored, got {restored_out:?}");
    };
    assert_eq!(restored.id, "w-i1");
    assert_eq!(restored.status, AgentStatus::Running);
    assert_eq!(restored.previous_status, None);
    assert_eq!(
        controller.snapshot().status.focused_agent_id.as_deref(),
        Some("w-i1")
    );
    assert!(controller.snapshot().attention.is_empty());

    // RestoreAllAgents preserves Focus ("w-i1") and reports partial failures.
    let batch_out = controller
        .execute(FrontendCommand::RestoreAllAgents {
            resume_turn: None,
            prompt: None,
        })
        .await
        .unwrap();
    let FrontendOutcome::AgentsRestored { restored, failed } = batch_out else {
        panic!("expected AgentsRestored, got {batch_out:?}");
    };
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0].id, "w-i2");
    assert_eq!(restored[0].status, AgentStatus::Idle);
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].agent_id, "w-i3");
    assert_eq!(
        controller.snapshot().status.focused_agent_id.as_deref(),
        Some("w-i1")
    );

    // ArchiveAgent archives w-i3 and returns AgentArchived.
    let archived_out = controller
        .execute(FrontendCommand::ArchiveAgent {
            agent_id: "w-i3".into(),
            force: false,
        })
        .await
        .unwrap();
    let FrontendOutcome::AgentArchived { agent: archived } = archived_out else {
        panic!("expected AgentArchived, got {archived_out:?}");
    };
    assert_eq!(archived.id, "w-i3");
    assert_eq!(archived.status, AgentStatus::Archived);
}

#[tokio::test]
async fn controller_tui_focus_lost_clears_previous_focus_target() {
    use hypersession_core::FrontendOutcome;
    use hypersession_terminal::{FocusTuiOutcome, KittyAgentBackend, KittyWindowInfo, TuiWindowTarget};
    use std::sync::Mutex;

    struct ToggleTransport {
        windows: Mutex<Vec<KittyWindowInfo>>,
    }

    #[async_trait::async_trait]
    impl hypersession_terminal::TerminalTransport for ToggleTransport {
        async fn discover_sockets(&self) -> Result<Vec<String>, hypersession_terminal::TransportError> {
            Ok(vec!["unix:/tmp/kitty-ctrl".to_string()])
        }
        async fn list_windows(
            &self,
            _socket: &str,
        ) -> Result<Vec<KittyWindowInfo>, hypersession_terminal::TransportError> {
            Ok(self.windows.lock().unwrap().clone())
        }
        async fn focus_window(
            &self,
            _socket: &str,
            window_id: u64,
        ) -> Result<(), hypersession_terminal::TransportError> {
            for win in self.windows.lock().unwrap().iter_mut() {
                win.is_focused = win.window_id == window_id;
                win.window_focused = win.window_id == window_id;
            }
            Ok(())
        }
        async fn close_window(
            &self,
            _socket: &str,
            _window_id: u64,
        ) -> Result<(), hypersession_terminal::TransportError> {
            Ok(())
        }
        async fn get_text(
            &self,
            _socket: &str,
            _window_id: u64,
            _lines: usize,
        ) -> Result<String, hypersession_terminal::TransportError> {
            Ok(String::new())
        }
        async fn send_text(
            &self,
            _socket: &str,
            _window_id: u64,
            _text: &str,
            _bracketed_paste: bool,
        ) -> Result<(), hypersession_terminal::TransportError> {
            Ok(())
        }
        async fn send_key(
            &self,
            _socket: &str,
            _window_id: u64,
            _keys: &[&str],
        ) -> Result<(), hypersession_terminal::TransportError> {
            Ok(())
        }
        async fn launch_tab(
            &self,
            _socket: &str,
            _cwd: &std::path::Path,
            _title: Option<&str>,
            _cmd: &[String],
        ) -> Result<u64, hypersession_terminal::TransportError> {
            Ok(99)
        }
        async fn omp_ipc_request(
            &self,
            _pid: u32,
            _request: &hypersession_terminal::OmpIpcRequest,
        ) -> Result<hypersession_terminal::OmpIpcResponse, hypersession_terminal::TransportError>
        {
            Err(hypersession_terminal::TransportError::SocketUnavailable(
                "unsupported".to_string(),
            ))
        }
    }

    let kitty_sock = "unix:/tmp/kitty-ctrl".to_string();
    let transport = Arc::new(ToggleTransport {
        windows: Mutex::new(vec![
            KittyWindowInfo {
                socket: kitty_sock.clone(),
                os_window_id: 1,
                tab_id: 1,
                window_id: 10,
                title: Some("tui".to_string()),
                pid: 1010,
                cwd: None,
                cmdline: Vec::new(),
                is_focused: false,
                os_window_focused: true,
                tab_focused: false,
                window_focused: false,
                foreground_processes: Vec::new(),
            },
            KittyWindowInfo {
                socket: kitty_sock.clone(),
                os_window_id: 1,
                tab_id: 2,
                window_id: 20,
                title: Some("editor".to_string()),
                pid: 2020,
                cwd: None,
                cmdline: Vec::new(),
                is_focused: true,
                os_window_focused: true,
                tab_focused: true,
                window_focused: true,
                foreground_processes: Vec::new(),
            },
        ]),
    });
    let paths = DiscoveryPaths {
        hypersession_agents_dir: PathBuf::from("/tmp/hypersession-nonexistent-56-ctrl"),
        session_bridge_dir: PathBuf::from("/tmp/hypersession-nonexistent-56-ctrl-omp"),
        proc_root: PathBuf::from("/proc"),
        agy_summaries_db_path: None,
    };
    let config = AppConfig::from_map(&std::collections::HashMap::new()).unwrap();
    let store = Arc::new(Store::open_in_memory().unwrap());
    let backend = Arc::new(
        KittyAgentBackend::new(transport, paths).with_hyprland_raise(false),
    );
    let runtime = Arc::new(DaemonRuntime::with_backend(&config, store, backend));
    runtime.set_tui_window(Some(TuiWindowTarget {
        kitty_socket: Some(kitty_sock),
        kitty_window_id: Some(10),
        kitty_pid: Some(4242),
    }));
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let controller = OrchestratorController::new(runtime.clone(), registry);

    // Jump from editor (20) to TUI (10): remembers editor.
    assert_eq!(runtime.focus_tui().await.unwrap(), FocusTuiOutcome::TuiFocused);

    // Dispatch TuiFocusLost through OrchestratorController (RuntimeFrontend seam).
    let outcome = controller
        .execute(FrontendCommand::TuiFocusLost)
        .await
        .unwrap();
    assert_eq!(outcome, FrontendOutcome::Ack);

    // Invoking focus_tui again while in TUI must now be a clean no-op.
    assert_eq!(
        runtime.focus_tui().await.unwrap(),
        FocusTuiOutcome::TuiAlreadyFocused
    );
}
