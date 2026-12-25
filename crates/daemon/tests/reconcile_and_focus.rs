#[path = "support/mod.rs"]
mod support;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use hypersession_core::{
    AppConfig, AttentionItem, AttentionReason, Store, TurnBoundaryDecision, WorkerCli, WorkerStatus,
};
use hypersession_daemon::DaemonRuntime;
use hypersession_terminal::{DescriptorSource, DiscoveredWorker};
use support::FakeWorkerBackend;

#[tokio::test]
async fn reconcile_adopts_archives_and_switch_focus_is_logical() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("daemon.db");
    let sock = dir.path().join("daemon.sock");

    let backend = Arc::new(FakeWorkerBackend::default());
    *backend.discovered.lock().unwrap() = vec![
        DiscoveredWorker {
            cli: WorkerCli::Omp,
            pid: 2001,
            proc_start_time: Some(1111),
            name: "worker-one".into(),
            cwd: PathBuf::from("/tmp/one"),
            kitty_socket: Some("unix:/tmp/k1".into()),
            kitty_window_id: Some(10),
            kitty_focused: Some(false),
            ipc_socket: None,
            session_id: None,
            status: WorkerStatus::Running,
            source: DescriptorSource::Hypersession,
        },
        DiscoveredWorker {
            cli: WorkerCli::Agy,
            pid: 2002,
            proc_start_time: Some(2222),
            name: "WorkerTwo".into(),
            cwd: PathBuf::from("/tmp/two"),
            kitty_socket: Some("unix:/tmp/k1".into()),
            kitty_window_id: Some(20),
            kitty_focused: Some(true),
            ipc_socket: None,
            session_id: Some("conv-2".into()),
            status: WorkerStatus::NeedsInput,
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

    // Initial reconciliation adopts both live workers.
    let rep1 = runtime.reconcile_workers().await.unwrap();
    assert_eq!(rep1.adopted.len(), 2);
    assert!(rep1.archived.is_empty());

    let workers = store.list_workers(false).unwrap();
    assert_eq!(workers.len(), 2);
    let w1 = workers.iter().find(|w| w.cli == WorkerCli::Omp).unwrap().clone();
    let w2 = workers.iter().find(|w| w.cli == WorkerCli::Agy).unwrap().clone();
    assert_eq!(w1.name, "worker-one");
    assert_eq!(w1.status, WorkerStatus::Running);
    assert_eq!(w2.name, "WorkerTwo");
    assert_eq!(w2.status, WorkerStatus::NeedsInput);

    // Queue attention for w1 and shift Focus to w1.
    store
        .upsert_attention(&AttentionItem {
            id: "att-1".into(),
            worker_id: w1.id.clone(),
            worker_name: w1.name.clone(),
            reason: AttentionReason::NeedsInput,
            summary: "Need approval".into(),
            needs_from_user: None,
            created_at: "2026-12-24T00:00:00Z".into(),
            updated_at: "2026-12-24T00:00:00Z".into(),
        })
        .unwrap();

    runtime.switch_focus(&w1.id).await.unwrap();
    assert_eq!(store.get_focus().unwrap().as_deref(), Some(w1.id.as_str()));
    assert!(store.list_attention().unwrap().is_empty());
    assert_eq!(
        *backend.presented_worker_ids.lock().unwrap(),
        vec![w1.id.clone()]
    );

    // Reconcile reports w2 dead -> w2 archived; Focus stays on w1.
    backend.discovered.lock().unwrap().retain(|d| d.pid != 2002);
    *backend.dead_worker_ids.lock().unwrap() = vec![w2.id.clone()];
    let rep2 = runtime.reconcile_workers().await.unwrap();
    assert_eq!(rep2.archived, vec![w2.id.clone()]);
    assert_eq!(
        store.get_worker(&w2.id).unwrap().unwrap().status,
        WorkerStatus::Archived
    );
    assert_eq!(store.get_focus().unwrap().as_deref(), Some(w1.id.as_str()));
}

#[tokio::test]
async fn logical_focus_works_for_non_kitty_worker_with_noop_present_worker() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("daemon.db");
    let sock = dir.path().join("daemon.sock");

    let backend = Arc::new(FakeWorkerBackend::default());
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

    // Non-Kitty worker: kitty_socket = None, kitty_window_id = None.
    let worker = support::sample_worker("headless-1", WorkerCli::Omp, 9001);
    store.upsert_worker(&worker).unwrap();
    store
        .upsert_attention(&AttentionItem {
            id: "att-nk-1".into(),
            worker_id: worker.id.clone(),
            worker_name: worker.name.clone(),
            reason: AttentionReason::Completed,
            summary: "Finished cleanly".into(),
            needs_from_user: None,
            created_at: "2026-12-24T00:00:00Z".into(),
            updated_at: "2026-12-24T00:00:00Z".into(),
        })
        .unwrap();

    // switch_focus persists Focus, clears Attention Queue, notifies subscribers, calls present_worker.
    runtime.switch_focus(&worker.id).await.unwrap();
    assert_eq!(store.get_focus().unwrap().as_deref(), Some("headless-1"));
    assert!(store.list_attention().unwrap().is_empty());
    assert_eq!(
        *backend.presented_worker_ids.lock().unwrap(),
        vec!["headless-1".to_string()]
    );
    rev_rx.changed().await.unwrap();
    assert!(*rev_rx.borrow() > rev_before);

    // Clear Focus, re-enqueue attention, and verify Turn Boundary ConfirmNext keeps Focus unchanged
    // until switch_focus is explicitly called after confirmation.
    store.set_focus(None).unwrap();
    backend.presented_worker_ids.lock().unwrap().clear();
    store
        .upsert_attention(&AttentionItem {
            id: "att-nk-2".into(),
            worker_id: worker.id.clone(),
            worker_name: worker.name.clone(),
            reason: AttentionReason::NeedsInput,
            summary: "Needs answer".into(),
            needs_from_user: Some("Pick option A or B".into()),
            created_at: "2026-12-24T00:00:01Z".into(),
            updated_at: "2026-12-24T00:00:01Z".into(),
        })
        .unwrap();

    let (decision, prompt) = runtime.drain_attention_queue().await.unwrap();
    assert!(matches!(decision, TurnBoundaryDecision::ConfirmNext { .. }));
    assert!(prompt.is_some());
    assert!(store.get_focus().unwrap().is_none());
    assert_eq!(store.list_attention().unwrap().len(), 1);
    assert!(backend.presented_worker_ids.lock().unwrap().is_empty());

    // After confirmation, switch_focus shifts Focus, clears the queue, and presents the worker.
    runtime.switch_focus(&worker.id).await.unwrap();
    assert_eq!(store.get_focus().unwrap().as_deref(), Some("headless-1"));
    assert!(store.list_attention().unwrap().is_empty());
    assert_eq!(
        *backend.presented_worker_ids.lock().unwrap(),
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
    run_git(&main_repo, &["worktree", "add", "-b", "worker/feat-1", &wt_str]);

    let canonical_main = std::fs::canonicalize(&main_repo).unwrap();
    let canonical_wt = std::fs::canonicalize(&linked_wt).unwrap();

    let backend = Arc::new(FakeWorkerBackend::default());
    *backend.discovered.lock().unwrap() = vec![
        DiscoveredWorker {
            cli: WorkerCli::Omp,
            pid: 3001,
            proc_start_time: Some(3333),
            name: "wt-worker".into(),
            cwd: linked_wt.clone(),
            kitty_socket: Some("unix:/tmp/k1".into()),
            kitty_window_id: Some(31),
            kitty_focused: Some(false),
            ipc_socket: None,
            session_id: None,
            status: WorkerStatus::Idle,
            source: DescriptorSource::Hypersession,
        },
        DiscoveredWorker {
            cli: WorkerCli::Agy,
            pid: 3002,
            proc_start_time: Some(4444),
            name: "main-worker".into(),
            cwd: main_repo.clone(),
            kitty_socket: Some("unix:/tmp/k1".into()),
            kitty_window_id: Some(32),
            kitty_focused: Some(true),
            ipc_socket: None,
            session_id: Some("conv-main".into()),
            status: WorkerStatus::Idle,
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

    let report = runtime.reconcile_workers().await.unwrap();
    assert_eq!(report.adopted.len(), 2);

    let workers = store.list_workers(false).unwrap();
    let wt_worker = workers.iter().find(|w| w.pid == 3001).unwrap();
    assert_eq!(wt_worker.repo_path, canonical_main);
    assert_eq!(wt_worker.worktree_path, Some(canonical_wt));
    assert_eq!(wt_worker.branch_name.as_deref(), Some("worker/feat-1"));

    let main_worker = workers.iter().find(|w| w.pid == 3002).unwrap();
    assert_eq!(main_worker.repo_path, canonical_main);
    assert_eq!(main_worker.worktree_path, None);
    assert_eq!(main_worker.branch_name.as_deref(), Some("main"));
}

#[tokio::test]
async fn reconcile_does_not_readopt_archived_worker_still_tearing_down() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("daemon.db");
    let sock = dir.path().join("daemon.sock");

    let backend = Arc::new(FakeWorkerBackend::default());
    let mut env = std::collections::HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open(&db).unwrap());
    let runtime = DaemonRuntime::with_backend(&cfg, store.clone(), backend.clone());

    let mut archived = support::sample_worker("agy-milou", WorkerCli::Agy, 4242);
    archived.name = "Milou".into();
    archived.proc_start_time = Some(77777);
    archived.kitty_socket = Some("unix:/tmp/k1".into());
    archived.kitty_window_id = Some(88);
    archived.status = WorkerStatus::Archived;
    store.upsert_worker(&archived).unwrap();

    // Same exact process is still reported during teardown: must NOT be re-adopted.
    *backend.discovered.lock().unwrap() = vec![DiscoveredWorker {
        cli: WorkerCli::Agy,
        pid: 4242,
        proc_start_time: Some(77777),
        name: "Milou".into(),
        cwd: PathBuf::from("/tmp/repo"),
        kitty_socket: Some("unix:/tmp/k1".into()),
        kitty_window_id: Some(88),
        kitty_focused: Some(false),
        ipc_socket: None,
        session_id: None,
        status: WorkerStatus::Idle,
        source: DescriptorSource::SessionBridge,
    }];

    let rep1 = runtime.reconcile_workers().await.unwrap();
    assert!(rep1.adopted.is_empty(), "archived worker must not be re-adopted");
    assert!(store.list_workers(false).unwrap().is_empty());

    // A genuinely new process reusing PID 4242 with a different proc_start_time IS adopted.
    backend.discovered.lock().unwrap()[0].proc_start_time = Some(88888);
    let rep2 = runtime.reconcile_workers().await.unwrap();
    assert_eq!(rep2.adopted.len(), 1);
}
