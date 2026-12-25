use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use hypersession_core::{
    AppConfig, AttentionItem, AttentionReason, CtlRequest, FrontendCommand, FrontendOutcome,
    OrchestratorRole, RuntimeFrontend, Store, Worker, WorkerCli, WorkerStatus,
};
use hypersession_daemon::DaemonRuntime;
use hypersession_orchestrator::OrchestratorController;
use hypersession_terminal::DiscoveryPaths;
use hypersession_tools::{GROUP_ATTENTION, GROUP_WORKERS_READ, builtin_tool_registry};

mod support;

fn test_runtime() -> (Arc<DaemonRuntime>, Arc<Store>) {
    let config = AppConfig::from_map(&std::collections::HashMap::new()).unwrap();
    let store = Arc::new(Store::open_in_memory().unwrap());
    let transport = Arc::new(support::NoopTransport);
    let paths = DiscoveryPaths {
        hypersession_workers_dir: PathBuf::from("/tmp/hypersession-nonexistent-22-ctrl"),
        session_bridge_dir: PathBuf::from("/tmp/hypersession-nonexistent-22-ctrl-omp"),
        proc_root: PathBuf::from("/proc"),
    };
    let runtime = Arc::new(DaemonRuntime::with_transport(
        &config,
        store.clone(),
        transport,
        paths,
    ));
    (runtime, store)
}

fn sample_worker(id: &str, name: &str) -> Worker {
    Worker {
        id: id.to_string(),
        cli: WorkerCli::Omp,
        name: name.to_string(),
        adopted: false,
        pid: 4242,
        proc_start_time: Some(99),
        kitty_socket: None,
        kitty_window_id: None,
        session_id: None,
        transcript_path: None,
        repo_path: PathBuf::from("/tmp/repo"),
        worktree_path: None,
        branch_name: Some("main".to_string()),
        model: None,
        status: WorkerStatus::Running,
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

    let w = sample_worker("w1", "Auth");
    store.upsert_worker(&w).unwrap();
    store
        .upsert_attention(&AttentionItem {
            id: "a1".to_string(),
            worker_id: "w1".to_string(),
            worker_name: "Auth".to_string(),
            reason: AttentionReason::NeedsInput,
            summary: "Need approval".to_string(),
            needs_from_user: Some("OK?".to_string()),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        })
        .unwrap();
    runtime.append_streaming_delta(OrchestratorRole::Assistant, Some("s1"), "On it");

    let snap = controller.snapshot();
    assert_eq!(snap.workers.len(), 1);
    assert_eq!(snap.attention.len(), 1);
    assert_eq!(snap.tools.len(), 15);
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
            name: "list_workers".to_string(),
            enabled: false,
        })
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(1), rx.changed())
        .await
        .expect("subscriber should be notified on tool toggle")
        .unwrap();

    let snap = controller.snapshot();
    let list_workers = snap
        .tools
        .iter()
        .find(|t| t.name == "list_workers")
        .expect("list_workers summary");
    assert!(!list_workers.enabled);
    assert!(!registry.is_tool_enabled("list_workers"));

    controller
        .execute(FrontendCommand::SetToolGroupEnabled {
            group: GROUP_ATTENTION.to_string(),
            enabled: false,
        })
        .await
        .unwrap();
    assert!(!registry.is_group_enabled(GROUP_ATTENTION));
    assert!(registry.is_group_enabled(GROUP_WORKERS_READ));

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

    let w = sample_worker("w1", "Nav");
    store.upsert_worker(&w).unwrap();
    store
        .upsert_attention(&AttentionItem {
            id: "a1".to_string(),
            worker_id: "w1".to_string(),
            worker_name: "Nav".to_string(),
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
            worker_id: "w1".to_string(),
        })
        .await
        .unwrap();
    assert_eq!(
        controller.snapshot().status.focused_worker_id.as_deref(),
        Some("w1")
    );
    assert!(controller.snapshot().attention.is_empty());

    store
        .upsert_attention(&AttentionItem {
            id: "a2".to_string(),
            worker_id: "w1".to_string(),
            worker_name: "Nav".to_string(),
            reason: AttentionReason::NeedsInput,
            summary: "Question".to_string(),
            needs_from_user: Some("Yes or no?".to_string()),
            created_at: "2026-01-01T00:01:00Z".to_string(),
            updated_at: "2026-01-01T00:01:00Z".to_string(),
        })
        .unwrap();

    let ack = controller
        .execute(FrontendCommand::AcknowledgeAttention {
            worker_id: "w1".to_string(),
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
    config.default_worker_cli = WorkerCli::Agy;
    config.default_worker_model = Some("gemini-4-neon-high".into());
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
    assert_eq!(got.default_worker_cli, WorkerCli::Agy);
    assert_eq!(got.default_worker_model.as_deref(), Some("gemini-4-neon-high"));
    assert_eq!(got.gemini_api_key.as_deref(), Some("sk-gem-test"));
}
