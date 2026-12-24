use std::path::Path;
use std::sync::{Arc, Mutex};

use hypersession_core::{
    AppConfig, AttentionItem, AttentionReason, Store, WorkerCli, WorkerStatus,
};
use hypersession_daemon::DaemonRuntime;
use hypersession_terminal::{
    DiscoveryPaths, KittyForegroundProcess, KittyWindowInfo, OmpIpcRequest, OmpIpcResponse,
    TerminalTransport, TransportError,
};

struct MockTransport {
    sockets: Vec<String>,
    windows: Mutex<Vec<KittyWindowInfo>>,
    focused_calls: Mutex<Vec<(String, u64)>>,
}

#[async_trait::async_trait]
impl TerminalTransport for MockTransport {
    async fn discover_sockets(&self) -> Result<Vec<String>, TransportError> {
        Ok(self.sockets.clone())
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
        self.focused_calls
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
        Ok(99)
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

fn write_proc(proc_root: &Path, pid: u32, comm: &str, state: char, start_time: u64) {
    let dir = proc_root.join(pid.to_string());
    std::fs::create_dir_all(&dir).unwrap();
    let mut fields: Vec<String> = vec![state.to_string(), "1".to_string()];
    for _ in 2..19 {
        fields.push("0".to_string());
    }
    fields.push(start_time.to_string());
    fields.push("0".to_string());
    std::fs::write(
        dir.join("stat"),
        format!("{pid} ({comm}) {}", fields.join(" ")),
    )
    .unwrap();
}

fn make_window(socket: &str, window_id: u64, fg_pid: u32, focused: bool) -> KittyWindowInfo {
    KittyWindowInfo {
        socket: socket.to_string(),
        os_window_id: 1,
        tab_id: window_id,
        window_id,
        pid: 1000,
        cwd: Some("/tmp/repo".into()),
        title: Some(format!("win-{window_id}")),
        cmdline: vec!["zsh".into()],
        foreground_processes: vec![KittyForegroundProcess {
            pid: fg_pid,
            cmdline: vec!["omp".into()],
            cwd: Some("/tmp/repo".into()),
        }],
        is_focused: focused,
        os_window_focused: focused,
        tab_focused: focused,
        window_focused: focused,
    }
}

#[tokio::test]
async fn reconcile_adopts_archives_and_switch_focus_is_unidirectional() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("daemon.db");
    let sock = dir.path().join("daemon.sock");
    let hs_dir = dir.path().join("hs-workers");
    let sb_dir = dir.path().join("session-bridge");
    let proc_root = dir.path().join("proc");
    std::fs::create_dir_all(&hs_dir).unwrap();
    std::fs::create_dir_all(&sb_dir).unwrap();
    std::fs::create_dir_all(&proc_root).unwrap();

    // Two live workers
    write_proc(&proc_root, 2001, "omp", 'S', 1111);
    write_proc(&proc_root, 2002, "agy", 'S', 2222);

    std::fs::write(
        hs_dir.join("2001.json"),
        r#"{"cli":"omp","pid":2001,"proc_start_time":1111,"title":"worker-one","cwd":"/tmp/one","kitty_socket":"unix:/tmp/k1","kitty_window_id":10,"state":"working"}"#,
    )
    .unwrap();
    std::fs::write(
        sb_dir.join("2002.json"),
        r#"{"pid":2002,"sessionName":"✦ WorkerTwo","kittyWindowId":20,"kittySocketPath":"unix:/tmp/k1","state":"waiting","cwd":"/tmp/two","agyConversationId":"conv-2","startTime":2222}"#,
    )
    .unwrap();

    let transport = Arc::new(MockTransport {
        sockets: vec!["unix:/tmp/k1".to_string()],
        windows: Mutex::new(vec![
            make_window("unix:/tmp/k1", 10, 2001, false),
            make_window("unix:/tmp/k1", 20, 2002, true),
        ]),
        focused_calls: Mutex::new(Vec::new()),
    });

    let mut env = std::collections::HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open(&db).unwrap());
    let runtime = Arc::new(DaemonRuntime::with_transport(
        &cfg,
        store.clone(),
        transport.clone(),
        DiscoveryPaths {
            hypersession_workers_dir: hs_dir.clone(),
            session_bridge_dir: sb_dir.clone(),
            proc_root: proc_root.clone(),
        },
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
        *transport.focused_calls.lock().unwrap(),
        vec![("unix:/tmp/k1".to_string(), 10)]
    );

    // Manually focus Kitty window 20 and reconcile -> Orchestrator Focus MUST stay on w1!
    *transport.windows.lock().unwrap() = vec![
        make_window("unix:/tmp/k1", 10, 2001, false),
        make_window("unix:/tmp/k1", 20, 2002, true),
    ];
    let rep2 = runtime.reconcile_workers().await.unwrap();
    assert!(rep2.archived.is_empty());
    assert_eq!(store.get_focus().unwrap().as_deref(), Some(w1.id.as_str()));

    // Close Kitty window 20 -> w2 archived even if process still exists.
    *transport.windows.lock().unwrap() = vec![make_window("unix:/tmp/k1", 10, 2001, true)];
    let rep3 = runtime.reconcile_workers().await.unwrap();
    assert_eq!(rep3.archived, vec![w2.id.clone()]);
    assert_eq!(
        store.get_worker(&w2.id).unwrap().unwrap().status,
        WorkerStatus::Archived
    );

    // Simulate PID reuse on 2001 (start_time changes 1111 -> 9999) -> w1 archived.
    write_proc(&proc_root, 2001, "bash", 'S', 9999);
    let rep4 = runtime.reconcile_workers().await.unwrap();
    assert_eq!(rep4.archived, vec![w1.id.clone()]);
    assert_eq!(
        store.get_worker(&w1.id).unwrap().unwrap().status,
        WorkerStatus::Archived
    );
    assert!(store.list_workers(false).unwrap().is_empty());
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
    let hs_dir = dir.path().join("hs-workers");
    let sb_dir = dir.path().join("session-bridge");
    let proc_root = dir.path().join("proc");
    let project_dir = dir.path().join("hypersession");
    let main_repo = project_dir.join("hypersession-main");
    let linked_wt = project_dir.join("hypersession-1");
    for d in [&hs_dir, &sb_dir, &proc_root, &main_repo] {
        std::fs::create_dir_all(d).unwrap();
    }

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

    write_proc(&proc_root, 3001, "omp", 'S', 3333);
    write_proc(&proc_root, 3002, "agy", 'S', 4444);

    // Worker 3001 in linked worktree, Worker 3002 in main checkout.
    std::fs::write(
        hs_dir.join("3001.json"),
        format!(
            r#"{{"cli":"omp","pid":3001,"proc_start_time":3333,"title":"wt-worker","cwd":"{}","kitty_socket":"unix:/tmp/k1","kitty_window_id":31,"state":"idle"}}"#,
            linked_wt.display()
        ),
    )
    .unwrap();
    std::fs::write(
        sb_dir.join("3002.json"),
        format!(
            r#"{{"pid":3002,"sessionName":"main-worker","kittyWindowId":32,"kittySocketPath":"unix:/tmp/k1","state":"idle","cwd":"{}","agyConversationId":"conv-main","startTime":4444}}"#,
            main_repo.display()
        ),
    )
    .unwrap();

    let transport = Arc::new(MockTransport {
        sockets: vec!["unix:/tmp/k1".to_string()],
        windows: Mutex::new(vec![
            make_window("unix:/tmp/k1", 31, 3001, false),
            make_window("unix:/tmp/k1", 32, 3002, true),
        ]),
        focused_calls: Mutex::new(Vec::new()),
    });

    let mut env = std::collections::HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open(&db).unwrap());
    let runtime = DaemonRuntime::with_transport(
        &cfg,
        store.clone(),
        transport,
        DiscoveryPaths {
            hypersession_workers_dir: hs_dir,
            session_bridge_dir: sb_dir,
            proc_root,
        },
    );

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
