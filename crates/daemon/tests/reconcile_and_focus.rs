use std::path::{Path, PathBuf};
use std::sync::Arc;

use hypersession_core::{
    AppConfig, AttentionReason, Store, TurnBoundaryDecision, AgentCli, AgentStatus,
};
use hypersession_daemon::DaemonRuntime;
use hypersession_terminal::{DescriptorSource, DiscoveredAgent};
use hypersession_terminal::test_support::FakeAgentBackend;

#[tokio::test]
async fn reconcile_adopts_archives_and_switch_focus_is_logical() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("daemon.db");
    let sock = dir.path().join("daemon.sock");

    let backend = Arc::new(FakeAgentBackend::default());
    *backend.discovered.lock().unwrap() = vec![
        DiscoveredAgent {
            cli: AgentCli::Omp,
            pid: 2001,
            proc_start_time: Some(1111),
            name: "agent-one".into(),
            cwd: PathBuf::from("/tmp/one"),
            kitty_socket: Some("unix:/tmp/k1".into()),
            kitty_window_id: Some(10),
            kitty_focused: Some(false),
            ipc_socket: None,
            session_id: None,
            session_name: None,
            model: None,
            effort: None,
            status: AgentStatus::Running,
            source: DescriptorSource::Hypersession,
        },
        DiscoveredAgent {
            cli: AgentCli::Agy,
            pid: 2002,
            proc_start_time: Some(2222),
            name: "AgentTwo".into(),
            cwd: PathBuf::from("/tmp/two"),
            kitty_socket: Some("unix:/tmp/k1".into()),
            kitty_window_id: Some(20),
            kitty_focused: Some(true),
            ipc_socket: None,
            session_id: Some("conv-2".into()),
            session_name: None,
            model: None,
            effort: None,
            status: AgentStatus::NeedsInput,
            source: DescriptorSource::SessionBridge,
        },
    ];

    let mut env = std::collections::HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open(&db).unwrap());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));

    // Initial reconciliation adopts both live agents.
    let rep1 = runtime.reconcile_agents().await.unwrap();
    assert_eq!(rep1.adopted.len(), 2);
    assert!(rep1.archived.is_empty());

    let agents = store.list_agents(false).unwrap();
    assert_eq!(agents.len(), 2);
    let w1 = agents.iter().find(|w| w.cli == AgentCli::Omp).unwrap().clone();
    let w2 = agents.iter().find(|w| w.cli == AgentCli::Agy).unwrap().clone();
    assert_eq!(w1.name, "agent-one");
    assert_eq!(w1.status, AgentStatus::Running);
    assert_eq!(w2.name, "AgentTwo");
    assert_eq!(w2.status, AgentStatus::NeedsInput);

    // Transition w1 to NeedsInput and shift Focus to w1.
    let mut w1_waiting = w1.clone();
    w1_waiting.status = AgentStatus::NeedsInput;
    w1_waiting.last_summary = Some("Need approval".into());
    store.upsert_agent(&w1_waiting).unwrap();
    if let Some(d) = backend
        .discovered
        .lock()
        .unwrap()
        .iter_mut()
        .find(|d| d.pid == 2001)
    {
        d.status = AgentStatus::NeedsInput;
    }

    runtime.switch_focus(&w1.id).await.unwrap();
    assert_eq!(store.get_focus().unwrap().as_deref(), Some(w1.id.as_str()));
    // Under state-derived Attention Queue membership, switch_focus keeps queued Agents in the queue,
    // and adopted non-Running w2 is also present.
    let queued_ids: Vec<String> = store
        .list_attention()
        .unwrap()
        .into_iter()
        .map(|i| i.agent_id)
        .collect();
    assert!(queued_ids.contains(&w1.id));
    assert!(queued_ids.contains(&w2.id));
    assert_eq!(
        *backend.presented_agent_ids.lock().unwrap(),
        vec![w1.id.clone()]
    );

    // Reconcile reports w2 cleanly exited -> w2 archived and removed from Attention Queue; Focus stays on w1.
    backend.discovered.lock().unwrap().retain(|d| d.pid != 2002);
    *backend.cleanly_exited_agent_ids.lock().unwrap() = vec![w2.id.clone()];
    let rep2 = runtime.reconcile_agents().await.unwrap();
    assert_eq!(rep2.archived, vec![w2.id.clone()]);
    assert!(rep2.interrupted.is_empty());
    assert_eq!(
        store.get_agent(&w2.id).unwrap().unwrap().status,
        AgentStatus::Archived
    );
    assert_eq!(store.get_focus().unwrap().as_deref(), Some(w1.id.as_str()));
    let remaining_ids: Vec<String> = store
        .list_attention()
        .unwrap()
        .into_iter()
        .map(|i| i.agent_id)
        .collect();
    assert!(!remaining_ids.contains(&w2.id));
    assert!(remaining_ids.contains(&w1.id));
}

#[tokio::test]
async fn logical_focus_works_for_non_kitty_agent_with_noop_present_agent() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("daemon.db");
    let sock = dir.path().join("daemon.sock");

    let backend = Arc::new(FakeAgentBackend::default());
    let mut env = std::collections::HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open(&db).unwrap());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));
    let mut rev_rx = runtime.subscribe();
    let rev_before = *rev_rx.borrow();

    // Non-Kitty agent: kitty_socket = None, kitty_window_id = None.
    let mut agent = hypersession_core::test_support::sample_agent("headless-1", AgentCli::Omp, 9001);
    agent.status = AgentStatus::Completed;
    agent.last_summary = Some("Finished cleanly".into());
    agent.updated_at = "2026-12-24T00:00:00Z".into();
    store.upsert_agent(&agent).unwrap();

    // switch_focus persists Focus, KEEPS Attention Queue item, notifies subscribers, calls present_agent.
    runtime.switch_focus(&agent.id).await.unwrap();
    assert_eq!(store.get_focus().unwrap().as_deref(), Some("headless-1"));
    assert_eq!(store.list_attention().unwrap().len(), 1);
    assert_eq!(
        *backend.presented_agent_ids.lock().unwrap(),
        vec!["headless-1".to_string()]
    );
    rev_rx.changed().await.unwrap();
    assert!(*rev_rx.borrow() > rev_before);

    // Clear Focus, transition agent to NeedsInput, and verify Turn Boundary focuses it.
    store.set_focus(None).unwrap();
    backend.presented_agent_ids.lock().unwrap().clear();
    agent.status = AgentStatus::NeedsInput;
    agent.last_summary = Some("Needs answer".into());
    agent.needs_from_user = Some("Pick option A or B".into());
    agent.updated_at = "2026-12-24T00:00:01Z".into();
    store.upsert_agent(&agent).unwrap();

    let (decision, prompt) = runtime.drain_attention_queue().await.unwrap();
    assert!(matches!(decision, TurnBoundaryDecision::FocusNext { .. }));
    assert!(prompt.is_some());
    assert_eq!(store.get_focus().unwrap().as_deref(), Some("headless-1"));
    assert_eq!(store.list_attention().unwrap().len(), 1);
    assert_eq!(
        *backend.presented_agent_ids.lock().unwrap(),
        vec!["headless-1".to_string()]
    );
}

fn run_git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git command failed");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

#[tokio::test]
async fn reconcile_adoption_resolves_git_metadata_for_main_and_linked_worktrees() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("daemon.db");
    let sock = dir.path().join("daemon.sock");
    let project_dir = dir.path().join("hypersession");
    let main_repo = project_dir.join("hypersession-main");
    let linked_wt = project_dir.join("hypersession-1");
    std::fs::create_dir_all(&main_repo).unwrap();

    run_git(&main_repo, &["init", "-b", "main"]);
    run_git(&main_repo, &["config", "user.email", "test@example.com"]);
    run_git(&main_repo, &["config", "user.name", "Test User"]);
    std::fs::write(main_repo.join("README.md"), "# demo\n").unwrap();
    run_git(&main_repo, &["add", "README.md"]);
    run_git(&main_repo, &["commit", "-m", "init"]);
    let wt_str = linked_wt.to_string_lossy().into_owned();
    run_git(&main_repo, &["worktree", "add", "-b", "agent/feat-1", &wt_str]);

    let canonical_main = std::fs::canonicalize(&main_repo).unwrap();
    let canonical_wt = std::fs::canonicalize(&linked_wt).unwrap();

    let backend = Arc::new(FakeAgentBackend::default());
    *backend.discovered.lock().unwrap() = vec![
        DiscoveredAgent {
            cli: AgentCli::Omp,
            pid: 3001,
            proc_start_time: Some(3333),
            name: "wt-agent".into(),
            cwd: linked_wt.clone(),
            kitty_socket: Some("unix:/tmp/k1".into()),
            kitty_window_id: Some(31),
            kitty_focused: Some(false),
            ipc_socket: None,
            session_id: None,
            session_name: None,
            model: None,
            effort: None,
            status: AgentStatus::Idle,
            source: DescriptorSource::Hypersession,
        },
        DiscoveredAgent {
            cli: AgentCli::Agy,
            pid: 3002,
            proc_start_time: Some(4444),
            name: "main-agent".into(),
            cwd: main_repo.clone(),
            kitty_socket: Some("unix:/tmp/k1".into()),
            kitty_window_id: Some(32),
            kitty_focused: Some(true),
            ipc_socket: None,
            session_id: Some("conv-main".into()),
            session_name: None,
            model: None,
            effort: None,
            status: AgentStatus::Idle,
            source: DescriptorSource::SessionBridge,
        },
    ];

    let mut env = std::collections::HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open(&db).unwrap());
    let runtime = DaemonRuntime::with_backend(&cfg, store.clone(), backend);

    let report = runtime.reconcile_agents().await.unwrap();
    assert_eq!(report.adopted.len(), 2);

    let agents = store.list_agents(false).unwrap();
    let wt_agent = agents.iter().find(|w| w.pid == 3001).unwrap();
    assert_eq!(wt_agent.repo_path, canonical_main);
    assert_eq!(wt_agent.worktree_path, Some(canonical_wt));
    assert_eq!(wt_agent.branch_name.as_deref(), Some("agent/feat-1"));

    let main_agent = agents.iter().find(|w| w.pid == 3002).unwrap();
    assert_eq!(main_agent.repo_path, canonical_main);
    assert_eq!(main_agent.worktree_path, None);
    assert_eq!(main_agent.branch_name.as_deref(), Some("main"));
}

#[tokio::test]
async fn reconcile_does_not_readopt_archived_agent_still_tearing_down() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("daemon.db");
    let sock = dir.path().join("daemon.sock");

    let backend = Arc::new(FakeAgentBackend::default());
    let mut env = std::collections::HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open(&db).unwrap());
    let runtime = DaemonRuntime::with_backend(&cfg, store.clone(), backend.clone());

    let mut archived = hypersession_core::test_support::sample_agent("agy-milou", AgentCli::Agy, 4242);
    archived.name = "Milou".into();
    archived.proc_start_time = Some(77777);
    archived.kitty_socket = Some("unix:/tmp/k1".into());
    archived.kitty_window_id = Some(88);
    archived.status = AgentStatus::Archived;
    store.upsert_agent(&archived).unwrap();

    // Same exact process is still reported during teardown: must NOT be re-adopted.
    *backend.discovered.lock().unwrap() = vec![DiscoveredAgent {
        cli: AgentCli::Agy,
        pid: 4242,
        proc_start_time: Some(77777),
        name: "Milou".into(),
        cwd: PathBuf::from("/tmp/repo"),
        kitty_socket: Some("unix:/tmp/k1".into()),
        kitty_window_id: Some(88),
        kitty_focused: Some(false),
        ipc_socket: None,
        session_id: None,
        session_name: None,
        model: None,
        effort: None,
        status: AgentStatus::Idle,
        source: DescriptorSource::SessionBridge,
    }];

    let rep1 = runtime.reconcile_agents().await.unwrap();
    assert!(rep1.adopted.is_empty(), "archived agent must not be re-adopted");
    assert!(store.list_agents(false).unwrap().is_empty());

    // A genuinely new process reusing PID 4242 with a different proc_start_time IS adopted.
    backend.discovered.lock().unwrap()[0].proc_start_time = Some(88888);
    let rep2 = runtime.reconcile_agents().await.unwrap();
    assert_eq!(rep2.adopted.len(), 1);
}

#[tokio::test]
async fn reconcile_updates_session_name_on_spawned_and_adopted_agents() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("daemon.db");
    let sock = dir.path().join("daemon.sock");

    let backend = Arc::new(FakeAgentBackend::default());
    let mut env = std::collections::HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open(&db).unwrap());
    let runtime = DaemonRuntime::with_backend(&cfg, store.clone(), backend.clone());

    let mut spawned = hypersession_core::test_support::sample_agent("agy-spawned", AgentCli::Agy, 3001);
    spawned.name = "Milou".into();
    spawned.adopted = false;
    spawned.proc_start_time = Some(10101);
    store.upsert_agent(&spawned).unwrap();

    *backend.discovered.lock().unwrap() = vec![
        DiscoveredAgent {
            cli: AgentCli::Agy,
            pid: 3001,
            proc_start_time: Some(10101),
            name: "my-repo".into(),
            cwd: PathBuf::from("/tmp/repo"),
            kitty_socket: None,
            kitty_window_id: None,
            kitty_focused: None,
            ipc_socket: None,
            session_id: Some("conv-3001".into()),
            session_name: Some("Refactor TUI".into()),
            model: None,
            effort: None,
            status: AgentStatus::Running,
            source: DescriptorSource::Hypersession,
        },
        DiscoveredAgent {
            cli: AgentCli::Omp,
            pid: 3002,
            proc_start_time: Some(20202),
            name: "Initial Title".into(),
            cwd: PathBuf::from("/tmp/other"),
            kitty_socket: None,
            kitty_window_id: None,
            kitty_focused: None,
            ipc_socket: None,
            session_id: Some("sess-3002".into()),
            session_name: Some("Initial Title".into()),
            model: None,
            effort: None,
            status: AgentStatus::Idle,
            source: DescriptorSource::Hypersession,
        },
    ];

    let rep1 = runtime.reconcile_agents().await.unwrap();
    assert_eq!(rep1.updated, vec!["agy-spawned".to_string()]);
    assert_eq!(rep1.adopted.len(), 1);

    let spawned_after = store.get_agent("agy-spawned").unwrap().unwrap();
    assert_eq!(spawned_after.name, "Milou", "spawned agent name must be preserved");
    assert_eq!(
        spawned_after.session_name.as_deref(),
        Some("Refactor TUI")
    );

    let adopted_id = rep1.adopted[0].clone();
    let adopted_after = store.get_agent(&adopted_id).unwrap().unwrap();
    assert_eq!(adopted_after.session_name.as_deref(), Some("Initial Title"));

    // Subsequent rename updates session_name on both agents.
    {
        let mut list = backend.discovered.lock().unwrap();
        list[0].session_name = Some("Refactor TUI v2".into());
        list[1].session_name = Some("Renamed Session".into());
    }
    runtime.reconcile_agents().await.unwrap();

    assert_eq!(
        store.get_agent("agy-spawned").unwrap().unwrap().session_name.as_deref(),
        Some("Refactor TUI v2")
    );
    assert_eq!(
        store.get_agent(&adopted_id).unwrap().unwrap().session_name.as_deref(),
        Some("Renamed Session")
    );
}

#[tokio::test]
async fn single_agent_runtime_operations_auto_focus_explicit_target() {
    use hypersession_core::DispatchMode;
    use hypersession_terminal::CliControlAction;

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("autofocus.db");
    let sock = dir.path().join("autofocus.sock");

    let mut env = std::collections::HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open(&db).unwrap());
    let backend = Arc::new(FakeAgentBackend::default());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));

    let mut a = hypersession_core::test_support::sample_agent("a-1", AgentCli::Omp, 7001);
    a.status = AgentStatus::Completed;
    let mut b = hypersession_core::test_support::sample_agent("b-2", AgentCli::Omp, 7002);
    b.status = AgentStatus::Completed;
    store.upsert_agent(&a).unwrap();
    store.upsert_agent(&b).unwrap();
    store.set_focus(Some(&a.id)).unwrap();

    // read_agent_context targeting non-focused Agent updates Focus + presents it, keeps it queued.
    runtime.read_agent_context(Some(&b.id), 5).await.unwrap();
    assert_eq!(store.get_focus().unwrap().as_deref(), Some(b.id.as_str()));
    assert_eq!(
        *backend.presented_agent_ids.lock().unwrap(),
        vec![b.id.clone()]
    );
    assert!(
        store
            .list_attention()
            .unwrap()
            .iter()
            .any(|i| i.agent_id == b.id)
    );

    // cancel_agent targeting non-focused Agent updates Focus + presents it.
    backend.presented_agent_ids.lock().unwrap().clear();
    runtime.cancel_agent(Some(&a.id)).await.unwrap();
    assert_eq!(store.get_focus().unwrap().as_deref(), Some(a.id.as_str()));
    assert_eq!(
        *backend.presented_agent_ids.lock().unwrap(),
        vec![a.id.clone()]
    );

    // control_agent_cli targeting non-focused Agent updates Focus + presents it.
    backend.presented_agent_ids.lock().unwrap().clear();
    runtime
        .control_agent_cli(Some(&b.id), CliControlAction::Compact)
        .await
        .unwrap();
    assert_eq!(store.get_focus().unwrap().as_deref(), Some(b.id.as_str()));
    assert_eq!(
        *backend.presented_agent_ids.lock().unwrap(),
        vec![b.id.clone()]
    );

    // dispatch_to_agent targeting non-focused Agent updates Focus + presents it and clears queue (Running).
    backend.presented_agent_ids.lock().unwrap().clear();
    runtime
        .dispatch_to_agent(Some(&a.id), "follow up", DispatchMode::Steer)
        .await
        .unwrap();
    assert_eq!(store.get_focus().unwrap().as_deref(), Some(a.id.as_str()));
    assert_eq!(
        *backend.presented_agent_ids.lock().unwrap(),
        vec![a.id.clone()]
    );
    assert!(
        !store
            .list_attention()
            .unwrap()
            .iter()
            .any(|i| i.agent_id == a.id)
    );

    // call_skill targeting non-focused Agent updates Focus + presents it even when skill is not found.
    backend.presented_agent_ids.lock().unwrap().clear();
    runtime
        .call_skill(Some(&b.id), "nonexistent-skill", None, DispatchMode::Steer)
        .await
        .unwrap();
    assert_eq!(store.get_focus().unwrap().as_deref(), Some(b.id.as_str()));
    assert_eq!(
        *backend.presented_agent_ids.lock().unwrap(),
        vec![b.id.clone()]
    );
    assert!(
        store
            .list_attention()
            .unwrap()
            .iter()
            .any(|i| i.agent_id == b.id)
    );
}

#[tokio::test]
async fn interrupted_lifecycle_guards_briefing_shutdown_and_reattachment() {
    use hypersession_core::{AgentEvent, DispatchMode, PendingQuestion};
    use hypersession_daemon::DaemonError;
    use hypersession_terminal::CliControlAction;

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("daemon.db");
    let sock = dir.path().join("daemon.sock");
    let backend = Arc::new(FakeAgentBackend::default());
    let mut env = std::collections::HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open(&db).unwrap());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));

    // Register 3 agents: a (Running, with session_id), b (NeedsInput with question), c (Running for clean shutdown).
    *backend.discovered.lock().unwrap() = vec![
        DiscoveredAgent {
            cli: AgentCli::Agy,
            pid: 3001,
            proc_start_time: Some(111),
            name: "Alpha".into(),
            cwd: dir.path().to_path_buf(),
            kitty_socket: Some("unix:/tmp/k1".into()),
            kitty_window_id: Some(1),
            kitty_focused: Some(false),
            ipc_socket: None,
            session_id: Some("sess-alpha".into()),
            session_name: Some("Alpha Work".into()),
            model: None,
            effort: None,
            status: AgentStatus::Running,
            source: DescriptorSource::Hypersession,
        },
        DiscoveredAgent {
            cli: AgentCli::Omp,
            pid: 3002,
            proc_start_time: Some(222),
            name: "Beta".into(),
            cwd: dir.path().to_path_buf(),
            kitty_socket: Some("unix:/tmp/k1".into()),
            kitty_window_id: Some(2),
            kitty_focused: Some(false),
            ipc_socket: None,
            session_id: Some("sess-beta".into()),
            session_name: None,
            model: None,
            effort: None,
            status: AgentStatus::NeedsInput,
            source: DescriptorSource::SessionBridge,
        },
        DiscoveredAgent {
            cli: AgentCli::Omp,
            pid: 3003,
            proc_start_time: Some(333),
            name: "Gamma".into(),
            cwd: dir.path().to_path_buf(),
            kitty_socket: Some("unix:/tmp/k1".into()),
            kitty_window_id: Some(3),
            kitty_focused: Some(false),
            ipc_socket: None,
            session_id: Some("sess-gamma".into()),
            session_name: None,
            model: None,
            effort: None,
            status: AgentStatus::Running,
            source: DescriptorSource::SessionBridge,
        },
    ];
    runtime.reconcile_agents().await.unwrap();
    let agents = store.list_agents(false).unwrap();
    let a = agents.iter().find(|w| w.name == "Alpha").unwrap().clone();
    let mut b = agents.iter().find(|w| w.name == "Beta").unwrap().clone();
    let c = agents.iter().find(|w| w.name == "Gamma").unwrap().clone();

    b.pending_question = Some(PendingQuestion {
        request_id: "q-beta".into(),
        question: "Continue?".into(),
        options: vec![],
        multi_select: false,
        questions: vec![],
        current_index: 0,
        answered: vec![],
        raw_html: None,
        created_at: "2026-12-25T00:00:00Z".into(),
    });
    store.upsert_agent(&b).unwrap();

    // 1. Unexpected Shutdown event (clean: false) marks Alpha Interrupted, preserving previous_status.
    runtime
        .process_agent_event(AgentEvent::Shutdown {
            cli: AgentCli::Agy,
            pid: 3001,
            clean: false,
        })
        .await
        .unwrap();
    let a_int = store.get_agent(&a.id).unwrap().unwrap();
    assert_eq!(a_int.status, AgentStatus::Interrupted);
    assert_eq!(a_int.previous_status, Some(AgentStatus::Running));
    assert_eq!(a_int.kitty_socket, None);
    assert_eq!(a_int.kitty_window_id, None);
    assert_eq!(a_int.proc_start_time, None);

    // 2. Clean Shutdown event (clean: true) archives Gamma, clears Focus, removes attention.
    store.set_focus(Some(&c.id)).unwrap();
    runtime
        .process_agent_event(AgentEvent::Shutdown {
            cli: AgentCli::Omp,
            pid: 3003,
            clean: true,
        })
        .await
        .unwrap();
    let c_arch = store.get_agent(&c.id).unwrap().unwrap();
    assert_eq!(c_arch.status, AgentStatus::Archived);
    assert_eq!(store.get_focus().unwrap(), None);
    assert!(
        !store
            .list_attention()
            .unwrap()
            .iter()
            .any(|i| i.agent_id == c.id)
    );

    // 3. Reconcile unexpected stop marks Beta Interrupted, clears stale pending_question.
    backend.discovered.lock().unwrap().clear();
    *backend.dead_agent_ids.lock().unwrap() = vec![b.id.clone()];
    let rep = runtime.reconcile_agents().await.unwrap();
    assert_eq!(rep.interrupted, vec![b.id.clone()]);
    let b_int = store.get_agent(&b.id).unwrap().unwrap();
    assert_eq!(b_int.status, AgentStatus::Interrupted);
    assert_eq!(b_int.previous_status, Some(AgentStatus::NeedsInput));
    assert!(b_int.pending_question.is_none());

    // 4. Multiple Interrupted agents remain queued and drain_attention_queue focuses the first waiting one.
    let attention = store.list_attention().unwrap();
    assert_eq!(attention.len(), 2);
    assert!(
        attention
            .iter()
            .all(|i| i.reason == AttentionReason::Interrupted)
    );
    let (decision, _prompt) = runtime.drain_attention_queue().await.unwrap();
    match decision {
        TurnBoundaryDecision::FocusNext { candidate } => {
            assert_eq!(candidate.reason, AttentionReason::Interrupted);
            assert_eq!(candidate.agent_id, a.id);
        }
        other => panic!("expected FocusNext for first interrupted agent, got {other:?}"),
    }
    assert_eq!(store.list_attention().unwrap().len(), 2);

    // 5. Logical switch_focus succeeds without calling present_agent on Interrupted agent.
    backend.presented_agent_ids.lock().unwrap().clear();
    runtime.switch_focus(&a.id).await.unwrap();
    assert_eq!(store.get_focus().unwrap().as_deref(), Some(a.id.as_str()));
    assert!(backend.presented_agent_ids.lock().unwrap().is_empty());

    // 6. All live actions fail with DaemonError::AgentInterrupted.
    assert!(matches!(
        runtime
            .dispatch_to_agent(Some(&a.id), "hi", DispatchMode::Steer)
            .await,
        Err(DaemonError::AgentInterrupted(_))
    ));
    assert!(matches!(
        runtime
            .call_skill(Some(&a.id), "review", None, DispatchMode::Steer)
            .await,
        Err(DaemonError::AgentInterrupted(_))
    ));
    assert!(matches!(
        runtime.cancel_agent(Some(&a.id)).await,
        Err(DaemonError::AgentInterrupted(_))
    ));
    assert!(matches!(
        runtime
            .control_agent_cli(Some(&a.id), CliControlAction::Clear)
            .await,
        Err(DaemonError::AgentInterrupted(_))
    ));
    assert!(matches!(
        runtime
            .reset_agent_branch(Some(&a.id), "main", None, false)
            .await,
        Err(DaemonError::AgentInterrupted(_))
    ));

    // 7. Manual relaunch with matching (cli, session_id) reattaches Alpha in place.
    backend.dead_agent_ids.lock().unwrap().clear();
    *backend.discovered.lock().unwrap() = vec![DiscoveredAgent {
        cli: AgentCli::Agy,
        pid: 4001,
        proc_start_time: Some(999),
        name: "Alpha".into(),
        cwd: dir.path().to_path_buf(),
        kitty_socket: Some("unix:/tmp/k2".into()),
        kitty_window_id: Some(9),
        kitty_focused: Some(true),
        ipc_socket: None,
        session_id: Some("sess-alpha".into()),
        session_name: Some("Alpha Resumed".into()),
        model: None,
        effort: None,
        status: AgentStatus::Running,
        source: DescriptorSource::Hypersession,
    }];
    let reattach_rep = runtime.reconcile_agents().await.unwrap();
    assert_eq!(reattach_rep.reattached, vec![a.id.clone()]);
    assert!(reattach_rep.adopted.is_empty());

    let a_live = store.get_agent(&a.id).unwrap().unwrap();
    assert_eq!(a_live.pid, 4001);
    assert_eq!(a_live.proc_start_time, Some(999));
    assert_eq!(a_live.kitty_socket.as_deref(), Some("unix:/tmp/k2"));
    assert_eq!(a_live.kitty_window_id, Some(9));
    assert_eq!(a_live.status, AgentStatus::Running);
    assert_eq!(a_live.previous_status, None);
    assert!(
        !store
            .list_attention()
            .unwrap()
            .iter()
            .any(|i| i.agent_id == a.id)
    );
}

#[tokio::test]
async fn reconcile_preserves_waiting_statuses_across_idle_discovery_and_promotes_live_state() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("daemon.db");
    let sock = dir.path().join("daemon.sock");

    let backend = Arc::new(FakeAgentBackend::default());
    let mut env = std::collections::HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open(&db).unwrap());
    let runtime = DaemonRuntime::with_backend(&cfg, store.clone(), backend.clone());

    let completed_since = "2026-12-25T10:00:00Z";
    let failed_since = "2026-12-25T10:01:00Z";
    let needs_input_since = "2026-12-25T10:02:00Z";

    let mut completed = hypersession_core::test_support::sample_agent("a-completed", AgentCli::Omp, 5001);
    completed.status = AgentStatus::Completed;
    completed.attention_since = Some(completed_since.into());
    completed.updated_at = completed_since.into();
    completed.proc_start_time = Some(5111);

    let mut failed = hypersession_core::test_support::sample_agent("a-failed", AgentCli::Omp, 5002);
    failed.status = AgentStatus::Failed;
    failed.attention_since = Some(failed_since.into());
    failed.updated_at = failed_since.into();
    failed.proc_start_time = Some(5222);

    let mut needs_input = hypersession_core::test_support::sample_agent("a-needs-input", AgentCli::Agy, 5003);
    needs_input.status = AgentStatus::NeedsInput;
    needs_input.attention_since = Some(needs_input_since.into());
    needs_input.updated_at = needs_input_since.into();
    needs_input.proc_start_time = Some(5333);

    let mut idle = hypersession_core::test_support::sample_agent("a-idle", AgentCli::Omp, 5004);
    idle.status = AgentStatus::Idle;
    idle.attention_since = Some("2026-12-25T10:03:00Z".into());
    idle.updated_at = "2026-12-25T10:03:00Z".into();
    idle.proc_start_time = Some(5444);

    store.upsert_agent(&completed).unwrap();
    store.upsert_agent(&failed).unwrap();
    store.upsert_agent(&needs_input).unwrap();
    store.upsert_agent(&idle).unwrap();

    // Generic Idle discovery tick must preserve Completed, Failed, and NeedsInput
    // along with their attention_since timestamps.
    *backend.discovered.lock().unwrap() = vec![
        DiscoveredAgent {
            cli: AgentCli::Omp,
            pid: 5001,
            proc_start_time: Some(5111),
            name: completed.name.clone(),
            cwd: PathBuf::from("/tmp/repo"),
            kitty_socket: None,
            kitty_window_id: None,
            kitty_focused: None,
            ipc_socket: None,
            session_id: None,
            session_name: None,
            model: None,
            effort: None,
            status: AgentStatus::Idle,
            source: DescriptorSource::Hypersession,
        },
        DiscoveredAgent {
            cli: AgentCli::Omp,
            pid: 5002,
            proc_start_time: Some(5222),
            name: failed.name.clone(),
            cwd: PathBuf::from("/tmp/repo"),
            kitty_socket: None,
            kitty_window_id: None,
            kitty_focused: None,
            ipc_socket: None,
            session_id: None,
            session_name: None,
            model: None,
            effort: None,
            status: AgentStatus::Idle,
            source: DescriptorSource::Hypersession,
        },
        DiscoveredAgent {
            cli: AgentCli::Agy,
            pid: 5003,
            proc_start_time: Some(5333),
            name: needs_input.name.clone(),
            cwd: PathBuf::from("/tmp/repo"),
            kitty_socket: None,
            kitty_window_id: None,
            kitty_focused: None,
            ipc_socket: None,
            session_id: None,
            session_name: None,
            model: None,
            effort: None,
            status: AgentStatus::Idle,
            source: DescriptorSource::SessionBridge,
        },
        DiscoveredAgent {
            cli: AgentCli::Omp,
            pid: 5004,
            proc_start_time: Some(5444),
            name: idle.name.clone(),
            cwd: PathBuf::from("/tmp/repo"),
            kitty_socket: None,
            kitty_window_id: None,
            kitty_focused: None,
            ipc_socket: None,
            session_id: None,
            session_name: None,
            model: None,
            effort: None,
            status: AgentStatus::Idle,
            source: DescriptorSource::Hypersession,
        },
    ];

    let rep_idle = runtime.reconcile_agents().await.unwrap();
    assert!(
        rep_idle.updated.is_empty(),
        "generic Idle discovery must not update waiting agents, got {:?}",
        rep_idle.updated
    );

    let c_after = store.get_agent("a-completed").unwrap().unwrap();
    assert_eq!(c_after.status, AgentStatus::Completed);
    assert_eq!(c_after.attention_since.as_deref(), Some(completed_since));

    let f_after = store.get_agent("a-failed").unwrap().unwrap();
    assert_eq!(f_after.status, AgentStatus::Failed);
    assert_eq!(f_after.attention_since.as_deref(), Some(failed_since));

    let n_after = store.get_agent("a-needs-input").unwrap().unwrap();
    assert_eq!(n_after.status, AgentStatus::NeedsInput);
    assert_eq!(n_after.attention_since.as_deref(), Some(needs_input_since));

    // Metadata update alongside generic Idle still applies metadata while preserving status & attention_since.
    backend.discovered.lock().unwrap()[0].session_name = Some("Completed Task".into());
    let rep_meta = runtime.reconcile_agents().await.unwrap();
    assert_eq!(rep_meta.updated, vec!["a-completed".to_string()]);
    let c_meta = store.get_agent("a-completed").unwrap().unwrap();
    assert_eq!(c_meta.session_name.as_deref(), Some("Completed Task"));
    assert_eq!(c_meta.status, AgentStatus::Completed);
    assert_eq!(c_meta.attention_since.as_deref(), Some(completed_since));

    // Live promotions: Completed -> Running, Failed -> NeedsInput, Idle -> Running.
    {
        let mut list = backend.discovered.lock().unwrap();
        list[0].status = AgentStatus::Running;
        list[1].status = AgentStatus::NeedsInput;
        list[3].status = AgentStatus::Running;
    }
    let rep_promote = runtime.reconcile_agents().await.unwrap();
    assert_eq!(rep_promote.updated.len(), 3);

    let c_run = store.get_agent("a-completed").unwrap().unwrap();
    assert_eq!(c_run.status, AgentStatus::Running);
    assert_eq!(c_run.attention_since, None);

    let f_ni = store.get_agent("a-failed").unwrap().unwrap();
    assert_eq!(f_ni.status, AgentStatus::NeedsInput);
    assert_ne!(f_ni.attention_since.as_deref(), Some(failed_since));

    let i_run = store.get_agent("a-idle").unwrap().unwrap();
    assert_eq!(i_run.status, AgentStatus::Running);
    assert_eq!(i_run.attention_since, None);
}

#[tokio::test]
async fn registered_event_promotes_spawned_wrapper_pid_by_kitty_window_without_duplicating() {
    use hypersession_core::{AgentEvent, TurnSource};

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("daemon.db");
    let sock = dir.path().join("daemon.sock");
    let backend = Arc::new(FakeAgentBackend::default());
    let mut env = std::collections::HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open(&db).unwrap());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));

    let mut spawned = hypersession_core::test_support::sample_agent("agy-milou", AgentCli::Agy, 5100);
    spawned.name = "Milou".into();
    spawned.adopted = false;
    spawned.proc_start_time = Some(1111);
    spawned.kitty_socket = Some("unix:/tmp/k1".into());
    spawned.kitty_window_id = Some(53);
    spawned.status = AgentStatus::Running;
    store.upsert_agent(&spawned).unwrap();
    runtime.record_turn_source(AgentCli::Agy, 5100, TurnSource::Voice);

    // Child agy process registers on the same Kitty window with its real PID, replacing wrapper proc_start_time.
    runtime
        .process_agent_event(AgentEvent::Registered {
            cli: AgentCli::Agy,
            pid: 5199,
            proc_start_time: Some(9001),
            cwd: dir.path().to_path_buf(),
            kitty_socket: Some("unix:/tmp/k1".into()),
            kitty_window_id: Some(53),
            session_id: Some("sess-milou".into()),
            title: Some("Debug interrupted agent TUI status".into()),
            transcript_path: None,
        })
        .await
        .unwrap();

    let live = store.list_agents(false).unwrap();
    assert_eq!(live.len(), 1);
    let promoted = &live[0];
    assert_eq!(promoted.id, "agy-milou");
    assert!(!promoted.adopted);
    assert_eq!(promoted.name, "Milou");
    assert_eq!(promoted.pid, 5199);
    assert_eq!(promoted.proc_start_time, Some(9001));
    assert_eq!(
        promoted.session_name.as_deref(),
        Some("Debug interrupted agent TUI status")
    );

    // Window fallback matching the same PID with a new proc_start_time replaces the stale Some(...) value.
    runtime
        .process_agent_event(AgentEvent::Registered {
            cli: AgentCli::Agy,
            pid: 5199,
            proc_start_time: Some(9555),
            cwd: dir.path().to_path_buf(),
            kitty_socket: Some("unix:/tmp/k1".into()),
            kitty_window_id: Some(53),
            session_id: Some("sess-milou".into()),
            title: Some("Debug interrupted agent TUI status".into()),
            transcript_path: None,
        })
        .await
        .unwrap();
    let refreshed = store.get_agent("agy-milou").unwrap().unwrap();
    assert_eq!(refreshed.pid, 5199);
    assert_eq!(refreshed.proc_start_time, Some(9555));

    // Promoting to a child PID with proc_start_time: None clears the old Some(...) value.
    runtime
        .process_agent_event(AgentEvent::Registered {
            cli: AgentCli::Agy,
            pid: 5201,
            proc_start_time: None,
            cwd: dir.path().to_path_buf(),
            kitty_socket: Some("unix:/tmp/k1".into()),
            kitty_window_id: Some(53),
            session_id: Some("sess-milou".into()),
            title: Some("Debug interrupted agent TUI status".into()),
            transcript_path: None,
        })
        .await
        .unwrap();
    let cleared = store.get_agent("agy-milou").unwrap().unwrap();
    assert_eq!(cleared.pid, 5201);
    assert_eq!(cleared.proc_start_time, None);

    // Turn source was rekeyed from 5100 -> 5199 -> 5201 so TurnCompleted preserves TurnSource::Voice.
    runtime
        .process_agent_event(AgentEvent::TurnCompleted {
            cli: AgentCli::Agy,
            pid: 5201,
            kitty_focused: Some(true),
            error: None,
            canceled: false,
            session_id: Some("sess-milou".into()),
        })
        .await
        .unwrap();
    let after_turn = store.get_agent("agy-milou").unwrap().unwrap();
    assert_eq!(after_turn.last_turn_source, Some(TurnSource::Voice));

    // Clean shutdown of child PID archives the single row with 0 remaining agents.
    runtime
        .process_agent_event(AgentEvent::Shutdown {
            cli: AgentCli::Agy,
            pid: 5201,
            clean: true,
        })
        .await
        .unwrap();
    assert!(store.list_agents(false).unwrap().is_empty());
    assert_eq!(
        store.get_agent("agy-milou").unwrap().unwrap().status,
        AgentStatus::Archived
    );
}

#[tokio::test]
async fn reconcile_promotes_wrapper_pid_by_kitty_window_and_skips_stale_dead_verdict() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("daemon.db");
    let sock = dir.path().join("daemon.sock");
    let backend = Arc::new(FakeAgentBackend::default());
    let mut env = std::collections::HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open(&db).unwrap());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));

    let mut spawned = hypersession_core::test_support::sample_agent("agy-dumbo", AgentCli::Agy, 5200);
    spawned.name = "Dumbo".into();
    spawned.adopted = false;
    spawned.proc_start_time = Some(1111);
    spawned.kitty_socket = Some("unix:/tmp/k1".into());
    spawned.kitty_window_id = Some(54);
    spawned.status = AgentStatus::Running;
    store.upsert_agent(&spawned).unwrap();

    // Discovery reports the real child PID on the same Kitty window, while liveness reports
    // the stale wrapper PID as dead.
    *backend.discovered.lock().unwrap() = vec![DiscoveredAgent {
        source: DescriptorSource::Hypersession,
        cli: AgentCli::Agy,
        pid: 5299,
        proc_start_time: Some(9002),
        name: "Child Title".into(),
        cwd: dir.path().to_path_buf(),
        kitty_socket: Some("unix:/tmp/k1".into()),
        kitty_window_id: Some(54),
        kitty_focused: Some(false),
        session_id: Some("sess-dumbo".into()),
        session_name: Some("Child Title".into()),
        model: None,
        effort: None,
        status: AgentStatus::Running,
        ipc_socket: None,
    }];
    *backend.dead_agent_ids.lock().unwrap() = vec!["agy-dumbo".into()];

    let rep = runtime.reconcile_agents().await.unwrap();
    assert!(rep.adopted.is_empty());
    assert!(rep.interrupted.is_empty());
    assert_eq!(rep.updated, vec!["agy-dumbo".to_string()]);

    let live = store.list_agents(false).unwrap();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].id, "agy-dumbo");
    assert_eq!(live[0].pid, 5299);
    assert_eq!(live[0].proc_start_time, Some(9002));
    assert!(!live[0].adopted);
    assert_eq!(live[0].name, "Dumbo");
    assert_eq!(live[0].status, AgentStatus::Running);

    // Window fallback matching the same PID with a new proc_start_time replaces the stale Some(...) value.
    backend.dead_agent_ids.lock().unwrap().clear();
    backend.discovered.lock().unwrap()[0].proc_start_time = Some(9555);
    let rep_same_pid = runtime.reconcile_agents().await.unwrap();
    assert!(rep_same_pid.adopted.is_empty());
    assert_eq!(rep_same_pid.updated, vec!["agy-dumbo".to_string()]);
    assert_eq!(
        store.get_agent("agy-dumbo").unwrap().unwrap().proc_start_time,
        Some(9555)
    );

    // Promoting to a new child PID with proc_start_time: None clears the old Some(...) value.
    {
        let mut list = backend.discovered.lock().unwrap();
        list[0].pid = 5300;
        list[0].proc_start_time = None;
    }
    let rep_cleared = runtime.reconcile_agents().await.unwrap();
    assert!(rep_cleared.adopted.is_empty());
    assert_eq!(rep_cleared.updated, vec!["agy-dumbo".to_string()]);
    let after_clear = store.get_agent("agy-dumbo").unwrap().unwrap();
    assert_eq!(after_clear.pid, 5300);
    assert_eq!(after_clear.proc_start_time, None);
}

#[tokio::test]
async fn archive_agent_marks_archived_before_closing_and_ignores_sighup_shutdown() {
    use hypersession_core::AgentEvent;

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("daemon.db");
    let sock = dir.path().join("daemon.sock");
    let mut env = std::collections::HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open(&db).unwrap());
    let backend = Arc::new(FakeAgentBackend::default());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));

    let saw_archived_before_close = Arc::new(std::sync::Mutex::new(None));
    let saw_clone = saw_archived_before_close.clone();
    let store_clone = store.clone();
    let rt_weak = Arc::downgrade(&runtime);
    *backend.on_close.lock().unwrap() = Some(Arc::new(move |agent| {
        let saw_clone = saw_clone.clone();
        let store_clone = store_clone.clone();
        let rt_weak = rt_weak.clone();
        Box::pin(async move {
            let status = store_clone.get_agent(&agent.id).unwrap().unwrap().status;
            *saw_clone.lock().unwrap() = Some(status == AgentStatus::Archived);

            // Simulate SIGHUP unclean shutdown emitted by run-agent when Kitty closes the tab.
            if let Some(rt) = rt_weak.upgrade() {
                rt.process_agent_event(AgentEvent::Shutdown {
                    cli: agent.cli,
                    pid: agent.pid,
                    clean: false,
                })
                .await
                .unwrap();
                rt.process_agent_event(AgentEvent::Shutdown {
                    cli: AgentCli::Agy,
                    pid: 6099,
                    clean: false,
                })
                .await
                .unwrap();
            }
        })
    }));

    let mut wrapper = hypersession_core::test_support::sample_agent("agy-jack", AgentCli::Agy, 6000);
    wrapper.name = "Jack".into();
    wrapper.kitty_socket = Some("unix:/tmp/k1".into());
    wrapper.kitty_window_id = Some(60);
    wrapper.status = AgentStatus::Running;
    store.upsert_agent(&wrapper).unwrap();

    // Simulate a pre-existing duplicate sibling row from an older DB on the same Kitty window.
    let mut sibling = hypersession_core::test_support::sample_agent("agy-jack-dup", AgentCli::Agy, 6099);
    sibling.adopted = true;
    sibling.kitty_socket = Some("unix:/tmp/k1".into());
    sibling.kitty_window_id = Some(60);
    sibling.status = AgentStatus::Idle;
    store.upsert_agent(&sibling).unwrap();

    runtime.archive_agent("agy-jack", false).await.unwrap();

    assert_eq!(*saw_archived_before_close.lock().unwrap(), Some(true));
    assert_eq!(
        store.get_agent("agy-jack").unwrap().unwrap().status,
        AgentStatus::Archived
    );
    assert_eq!(
        store.get_agent("agy-jack-dup").unwrap().unwrap().status,
        AgentStatus::Archived
    );
    assert!(store.list_agents(false).unwrap().is_empty());
}

#[tokio::test]
async fn reconcile_does_not_overwrite_concurrently_archived_agent_to_interrupted() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("daemon.db");
    let sock = dir.path().join("daemon.sock");
    let mut env = std::collections::HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open(&db).unwrap());
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let backend = Arc::new(FakeAgentBackend::default());
    *backend.dead_agent_ids.lock().unwrap() = vec!["agy-dobby".into()];
    *backend.reconcile_entered.lock().unwrap() = Some(entered.clone());
    *backend.reconcile_release.lock().unwrap() = Some(release.clone());
    let runtime = Arc::new(DaemonRuntime::with_backend(&cfg, store.clone(), backend));

    let mut dobby = hypersession_core::test_support::sample_agent("agy-dobby", AgentCli::Agy, 7000);
    dobby.name = "Dobby".into();
    dobby.kitty_socket = Some("unix:/tmp/k1".into());
    dobby.kitty_window_id = Some(70);
    dobby.status = AgentStatus::Running;
    store.upsert_agent(&dobby).unwrap();

    let rt_rec = runtime.clone();
    let reconcile_task = tokio::spawn(async move { rt_rec.reconcile_agents().await.unwrap() });

    entered.notified().await;
    runtime.archive_agent("agy-dobby", false).await.unwrap();
    release.notify_one();

    let rep = reconcile_task.await.unwrap();
    assert!(rep.interrupted.is_empty());
    assert_eq!(
        store.get_agent("agy-dobby").unwrap().unwrap().status,
        AgentStatus::Archived
    );
}

#[tokio::test]
async fn fresh_agy_in_same_kitty_window_after_clean_exit_is_adopted() {
    use hypersession_core::AgentEvent;

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("daemon.db");
    let sock = dir.path().join("daemon.sock");
    let mut env = std::collections::HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open(&db).unwrap());
    let backend = Arc::new(FakeAgentBackend::default());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));

    let mut old = hypersession_core::test_support::sample_agent("agy-old", AgentCli::Agy, 8001);
    old.proc_start_time = Some(1001);
    old.kitty_socket = Some("unix:/tmp/k1".into());
    old.kitty_window_id = Some(81);
    old.status = AgentStatus::Running;
    store.upsert_agent(&old).unwrap();

    // Clean /exit archives the row while keeping (kitty_socket, kitty_window_id).
    runtime
        .process_agent_event(AgentEvent::Shutdown {
            cli: AgentCli::Agy,
            pid: 8001,
            clean: true,
        })
        .await
        .unwrap();
    let old_after = store.get_agent("agy-old").unwrap().unwrap();
    assert_eq!(old_after.status, AgentStatus::Archived);
    assert_eq!(old_after.kitty_socket.as_deref(), Some("unix:/tmp/k1"));
    assert_eq!(old_after.kitty_window_id, Some(81));

    // Fresh agy process with a new PID in the same Kitty window is adopted via Registered.
    runtime
        .process_agent_event(AgentEvent::Registered {
            cli: AgentCli::Agy,
            pid: 8002,
            proc_start_time: Some(2002),
            cwd: dir.path().to_path_buf(),
            kitty_socket: Some("unix:/tmp/k1".into()),
            kitty_window_id: Some(81),
            session_id: Some("sess-fresh-reg".into()),
            title: Some("Fresh Registered".into()),
            transcript_path: None,
        })
        .await
        .unwrap();
    let live_after_reg = store.list_agents(false).unwrap();
    assert_eq!(live_after_reg.len(), 1);
    assert_ne!(live_after_reg[0].id, "agy-old");
    assert_eq!(live_after_reg[0].pid, 8002);
    assert_eq!(live_after_reg[0].proc_start_time, Some(2002));

    // Cleanly exit the second agy so only archived rows remain in that Kitty window.
    runtime
        .process_agent_event(AgentEvent::Shutdown {
            cli: AgentCli::Agy,
            pid: 8002,
            clean: true,
        })
        .await
        .unwrap();
    assert!(store.list_agents(false).unwrap().is_empty());

    // Another fresh agy process with a new PID in the same Kitty window is adopted via reconcile_agents.
    *backend.discovered.lock().unwrap() = vec![DiscoveredAgent {
        cli: AgentCli::Agy,
        pid: 8003,
        proc_start_time: Some(3003),
        name: "Fresh Reconciled".into(),
        cwd: dir.path().to_path_buf(),
        kitty_socket: Some("unix:/tmp/k1".into()),
        kitty_window_id: Some(81),
        kitty_focused: Some(true),
        ipc_socket: None,
        session_id: Some("sess-fresh-rec".into()),
        session_name: Some("Fresh Reconciled".into()),
        model: None,
        effort: None,
        status: AgentStatus::Idle,
        source: DescriptorSource::SessionBridge,
    }];
    let rep = runtime.reconcile_agents().await.unwrap();
    assert_eq!(rep.adopted.len(), 1);
    let live_after_rec = store.list_agents(false).unwrap();
    assert_eq!(live_after_rec.len(), 1);
    assert_ne!(live_after_rec[0].id, "agy-old");
    assert_eq!(live_after_rec[0].pid, 8003);
    assert_eq!(live_after_rec[0].proc_start_time, Some(3003));
}

#[tokio::test]
async fn archive_agent_on_already_archived_row_is_noop_and_preserves_live_sibling() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("daemon.db");
    let sock = dir.path().join("daemon.sock");
    let mut env = std::collections::HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open(&db).unwrap());
    let backend = Arc::new(FakeAgentBackend::default());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));

    let mut archived = hypersession_core::test_support::sample_agent("agy-old", AgentCli::Agy, 8101);
    archived.kitty_socket = Some("unix:/tmp/k1".into());
    archived.kitty_window_id = Some(82);
    archived.status = AgentStatus::Archived;
    store.upsert_agent(&archived).unwrap();

    let mut live_sibling = hypersession_core::test_support::sample_agent("agy-new", AgentCli::Agy, 8102);
    live_sibling.kitty_socket = Some("unix:/tmp/k1".into());
    live_sibling.kitty_window_id = Some(82);
    live_sibling.status = AgentStatus::Running;
    store.upsert_agent(&live_sibling).unwrap();

    let res = runtime.archive_agent("agy-old", false).await.unwrap();
    assert_eq!(res.id, "agy-old");
    assert_eq!(res.status, AgentStatus::Archived);
    assert_eq!(
        store.get_agent("agy-new").unwrap().unwrap().status,
        AgentStatus::Running
    );
    assert!(backend.closed_agent_ids.lock().unwrap().is_empty());
}

#[tokio::test]
async fn reconcile_does_not_reattach_concurrently_archived_interrupted_agent() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("daemon.db");
    let sock = dir.path().join("daemon.sock");
    let mut env = std::collections::HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open(&db).unwrap());
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let backend = Arc::new(FakeAgentBackend::default());
    *backend.discovered.lock().unwrap() = vec![DiscoveredAgent {
        cli: AgentCli::Agy,
        pid: 8299,
        proc_start_time: Some(9299),
        name: "Resumed".into(),
        cwd: dir.path().to_path_buf(),
        kitty_socket: Some("unix:/tmp/k2".into()),
        kitty_window_id: Some(83),
        kitty_focused: Some(true),
        ipc_socket: None,
        session_id: Some("sess-int".into()),
        session_name: Some("Resumed".into()),
        model: None,
        effort: None,
        status: AgentStatus::Running,
        source: DescriptorSource::Hypersession,
    }];
    *backend.reconcile_entered.lock().unwrap() = Some(entered.clone());
    *backend.reconcile_release.lock().unwrap() = Some(release.clone());
    let runtime = Arc::new(DaemonRuntime::with_backend(&cfg, store.clone(), backend));

    let mut interrupted = hypersession_core::test_support::sample_agent("agy-int", AgentCli::Agy, 8201);
    interrupted.session_id = Some("sess-int".into());
    interrupted.status = AgentStatus::Interrupted;
    store.upsert_agent(&interrupted).unwrap();

    let rt_rec = runtime.clone();
    let reconcile_task = tokio::spawn(async move { rt_rec.reconcile_agents().await.unwrap() });

    entered.notified().await;
    runtime.archive_agent("agy-int", false).await.unwrap();
    release.notify_one();

    let rep = reconcile_task.await.unwrap();
    assert!(rep.reattached.is_empty());
    assert_eq!(
        store.get_agent("agy-int").unwrap().unwrap().status,
        AgentStatus::Archived
    );
}

#[tokio::test]
async fn reconcile_running_clears_stale_question_metadata_and_leaves_attention_queue() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("daemon.db");
    let sock = dir.path().join("daemon.sock");
    let mut env = std::collections::HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open(&db).unwrap());
    let backend = Arc::new(FakeAgentBackend::default());
    *backend.discovered.lock().unwrap() = vec![DiscoveredAgent {
        cli: AgentCli::Agy,
        pid: 9101,
        proc_start_time: Some(91010),
        name: "Scooby".into(),
        cwd: dir.path().to_path_buf(),
        kitty_socket: Some("unix:/tmp/k1".into()),
        kitty_window_id: Some(68),
        kitty_focused: Some(false),
        ipc_socket: None,
        session_id: Some("sess-scooby".into()),
        session_name: Some("Scooby".into()),
        model: None,
        effort: None,
        status: AgentStatus::Running,
        source: DescriptorSource::Hypersession,
    }];
    let runtime = Arc::new(DaemonRuntime::with_backend(&cfg, store.clone(), backend));

    let mut agent = hypersession_core::test_support::sample_agent("agy-scooby", AgentCli::Agy, 9101);
    agent.proc_start_time = Some(91010);
    agent.session_id = Some("sess-scooby".into());
    agent.status = AgentStatus::NeedsInput;
    agent.needs_from_user = Some("Pick an option".into());
    agent.pending_question = Some(hypersession_core::PendingQuestion {
        request_id: "req-1".into(),
        question: "Which option?".into(),
        options: vec![],
        multi_select: false,
        questions: vec![],
        current_index: 0,
        answered: vec![],
        raw_html: None,
        created_at: "2026-12-25T21:50:00Z".into(),
    });
    store.upsert_agent(&agent).unwrap();
    assert!(
        store
            .list_attention()
            .unwrap()
            .iter()
            .any(|i| i.agent_id == "agy-scooby")
    );

    let rep = runtime.reconcile_agents().await.unwrap();
    assert_eq!(rep.updated, vec!["agy-scooby".to_string()]);

    let updated = store.get_agent("agy-scooby").unwrap().unwrap();
    assert_eq!(updated.status, AgentStatus::Running);
    assert!(updated.pending_question.is_none());
    assert!(updated.needs_from_user.is_none());
    assert!(
        !store
            .list_attention()
            .unwrap()
            .iter()
            .any(|i| i.agent_id == "agy-scooby")
    );
}

#[tokio::test]
async fn reconcile_propagates_model_and_effort_without_overwriting_with_none() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("daemon.db");
    let sock = dir.path().join("daemon.sock");
    let mut env = std::collections::HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open(&db).unwrap());
    let backend = Arc::new(FakeAgentBackend::default());
    *backend.discovered.lock().unwrap() = vec![DiscoveredAgent {
        cli: AgentCli::Agy,
        pid: 9202,
        proc_start_time: Some(92020),
        name: "Riri".into(),
        cwd: dir.path().to_path_buf(),
        kitty_socket: Some("unix:/tmp/k1".into()),
        kitty_window_id: Some(70),
        kitty_focused: Some(false),
        ipc_socket: None,
        session_id: Some("sess-riri".into()),
        session_name: Some("Riri".into()),
        model: Some("Orchestrator (Neon/Helium)".into()),
        effort: Some("planner=medium, executor=medium".into()),
        status: AgentStatus::Idle,
        source: DescriptorSource::Hypersession,
    }];
    let runtime = Arc::new(DaemonRuntime::with_backend(&cfg, store.clone(), backend.clone()));

    let rep = runtime.reconcile_agents().await.unwrap();
    assert_eq!(rep.adopted.len(), 1);
    let id = &rep.adopted[0];
    let adopted = store.get_agent(id).unwrap().unwrap();
    assert_eq!(adopted.model.as_deref(), Some("Orchestrator (Neon/Helium)"));
    assert_eq!(adopted.effort.as_deref(), Some("planner=medium, executor=medium"));

    // Subsequent reconcile returning None keeps previously stored model/effort.
    {
        let mut list = backend.discovered.lock().unwrap();
        list[0].model = None;
        list[0].effort = None;
    }
    runtime.reconcile_agents().await.unwrap();
    let kept = store.get_agent(id).unwrap().unwrap();
    assert_eq!(kept.model.as_deref(), Some("Orchestrator (Neon/Helium)"));
    assert_eq!(kept.effort.as_deref(), Some("planner=medium, executor=medium"));
}
