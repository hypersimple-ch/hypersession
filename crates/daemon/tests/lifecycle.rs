use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use hypersession_core::{AppConfig, Store, WorkerCli, WorkerStatus};
use hypersession_daemon::{
    CreateWorkerParams, DaemonRuntime,
};
use hypersession_terminal::{
    DiscoveryPaths, KittyForegroundProcess, KittyWindowInfo, OmpIpcRequest, OmpIpcResponse,
    TerminalTransport, TransportError,
};

struct LaunchedTab {
    socket: String,
    cwd: PathBuf,
    title: Option<String>,
    cmd: Vec<String>,
    window_id: u64,
}

struct MockTransport {
    sockets: Vec<String>,
    next_window_id: Mutex<u64>,
    launched: Mutex<Vec<LaunchedTab>>,
    focused_calls: Mutex<Vec<(String, u64)>>,
    omp_models: HashMap<u32, Vec<String>>,
    windows: Mutex<Vec<KittyWindowInfo>>,
}

impl MockTransport {
    fn new(socket: &str) -> Self {
        Self {
            sockets: vec![socket.to_string()],
            next_window_id: Mutex::new(100),
            launched: Mutex::new(Vec::new()),
            focused_calls: Mutex::new(Vec::new()),
            omp_models: HashMap::new(),
            windows: Mutex::new(Vec::new()),
        }
    }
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
        socket: &str,
        cwd: &Path,
        title: Option<&str>,
        cmd: &[String],
    ) -> Result<u64, TransportError> {
        let mut next = self.next_window_id.lock().unwrap();
        let wid = *next;
        *next += 1;
        let cli_bin = cmd.first().cloned().unwrap_or_else(|| "omp".into());
        self.launched.lock().unwrap().push(LaunchedTab {
            socket: socket.to_string(),
            cwd: cwd.to_path_buf(),
            title: title.map(str::to_string),
            cmd: cmd.to_vec(),
            window_id: wid,
        });
        self.windows.lock().unwrap().push(KittyWindowInfo {
            socket: socket.to_string(),
            os_window_id: 1,
            tab_id: wid,
            window_id: wid,
            pid: 9000 + wid as u32,
            cwd: Some(cwd.to_string_lossy().into_owned()),
            title: title.map(str::to_string),
            cmdline: vec!["zsh".into()],
            foreground_processes: vec![KittyForegroundProcess {
                pid: 5000 + wid as u32,
                cmdline: vec![cli_bin],
                cwd: Some(cwd.to_string_lossy().into_owned()),
            }],
            is_focused: false,
            os_window_focused: false,
            tab_focused: false,
            window_focused: false,
        });
        Ok(wid)
    }

    async fn omp_ipc_request(
        &self,
        pid: u32,
        request: &OmpIpcRequest,
    ) -> Result<OmpIpcResponse, TransportError> {
        match request {
            OmpIpcRequest::ListModels => match self.omp_models.get(&pid) {
                Some(models) => Ok(OmpIpcResponse {
                    ok: true,
                    message: None,
                    models: Some(models.clone()),
                    error: None,
                }),
                None => Err(TransportError::OmpIpcUnavailable(pid)),
            },
            _ => Ok(OmpIpcResponse {
                ok: true,
                message: None,
                models: None,
                error: None,
            }),
        }
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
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
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn init_real_repo(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-b", "main"]);
    git(dir, &["config", "user.email", "test@example.com"]);
    git(dir, &["config", "user.name", "Test User"]);
    std::fs::write(dir.join("main.rs"), "fn main() {}\n").unwrap();
    git(dir, &["add", "main.rs"]);
    git(dir, &["commit", "-m", "init"]);
}

fn make_runtime(
    root: &Path,
    project_roots: Vec<PathBuf>,
    transport: Arc<MockTransport>,
) -> (Arc<DaemonRuntime>, Arc<Store>) {
    let db = root.join("daemon.db");
    let sock = root.join("daemon.sock");
    let mut env = HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    env.insert(
        "PROJECT_ROOTS".into(),
        project_roots
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(","),
    );
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open(&db).unwrap());
    let runtime = Arc::new(DaemonRuntime::with_transport(
        &cfg,
        store.clone(),
        transport,
        DiscoveryPaths {
            hypersession_workers_dir: root.join("hs"),
            session_bridge_dir: root.join("sb"),
            proc_root: root.join("proc"),
        },
    ));
    (runtime, store)
}

#[tokio::test]
async fn list_projects_and_models_combine_live_omp_and_catalog() {
    let tmp = tempfile::tempdir().unwrap();
    let projects_root = tmp.path().join("projects");
    init_real_repo(&projects_root.join("alpha-api"));
    init_real_repo(&projects_root.join("beta-web"));
    init_real_repo(&projects_root.join("node_modules").join("ignored-pkg"));

    let mut transport = MockTransport::new("unix:/tmp/kitty-test");
    transport.omp_models.insert(
        5100,
        vec![
            "live-provider/custom-live-model".to_string(),
            "anthropic/claude-sonnet-5-5".to_string(),
        ],
    );
    let transport = Arc::new(transport);
    let (runtime, store) = make_runtime(tmp.path(), vec![projects_root], transport);

    // Seed an active omp worker whose IPC provides live models.
    let now = "2026-12-24T00:00:00Z".to_string();
    store
        .upsert_worker(&hypersession_core::Worker {
            id: "omp-live".into(),
            cli: WorkerCli::Omp,
            name: "Live OMP".into(),
            adopted: true,
            pid: 5100,
            proc_start_time: None,
            kitty_socket: Some("unix:/tmp/kitty-test".into()),
            kitty_window_id: Some(1),
            session_id: None,
            transcript_path: None,
            repo_path: tmp.path().join("projects/alpha-api"),
            worktree_path: None,
            branch_name: None,
            model: None,
            status: WorkerStatus::Running,
            last_summary: None,
            needs_from_user: None,
            pending_question: None,
            last_turn_source: None,
            last_cursor: None,
            created_at: now.clone(),
            updated_at: now,
        })
        .unwrap();

    let all = runtime.list_projects(None).unwrap();
    let names: Vec<&str> = all.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, vec!["alpha-api", "beta-web"]);

    let filtered = runtime.list_projects(Some("beta")).unwrap();
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].name, "beta-web");

    let live_models = runtime.list_models(Some("custom-live")).await;
    assert_eq!(live_models, vec!["live-provider/custom-live-model"]);

    let gemini_models = runtime.list_models(Some("gemini")).await;
    assert!(!gemini_models.is_empty());
    assert!(gemini_models.iter().all(|m| m.to_lowercase().contains("gemini")));
}

#[tokio::test]
async fn create_diff_and_archive_workers_with_automatic_worktree_isolation() {
    let tmp = tempfile::tempdir().unwrap();
    let projects_root = tmp.path().join("projects");
    let repo = projects_root.join("my-app");
    init_real_repo(&repo);
    let canonical_repo = std::fs::canonicalize(&repo).unwrap();

    let transport = Arc::new(MockTransport::new("unix:/tmp/kitty-test"));
    let (runtime, store) = make_runtime(tmp.path(), vec![projects_root], transport.clone());

    // First worker spawns directly in the clean unoccupied main checkout on a new branch.
    let w1 = runtime
        .create_worker(CreateWorkerParams {
            project: "my-app".into(),
            cli: Some(WorkerCli::Agy),
            name: Some("Primary".into()),
            model: Some("gemini-4-neon-high".into()),
            prompt: Some("inspect repo".into()),
            use_worktree: None,
            branch_name: None,
            base_branch: None,
            focus: true,
        })
        .await
        .unwrap();
    assert_eq!(w1.repo_path, canonical_repo);
    assert!(w1.worktree_path.is_none());
    assert!(w1.branch_name.is_some());
    assert_eq!(w1.kitty_window_id, Some(100));
    assert_eq!(store.get_focus().unwrap().as_deref(), Some(w1.id.as_str()));
    assert_eq!(
        *transport.focused_calls.lock().unwrap(),
        vec![("unix:/tmp/kitty-test".to_string(), 100)]
    );

    // Check launch command passed model & prompt for agy.
    {
        let launched = transport.launched.lock().unwrap();
        assert_eq!(launched.len(), 1);
        assert_eq!(launched[0].cwd, canonical_repo);
        assert!(launched[0].cmd.contains(&"agy".to_string()));
        assert!(launched[0].cmd.contains(&"--model".to_string()));
        assert!(launched[0].cmd.contains(&"gemini-4-neon-high".to_string()));
        assert!(launched[0].cmd.contains(&"--prompt-interactive".to_string()));
        assert!(launched[0].cmd.contains(&"inspect repo".to_string()));
        assert_eq!(launched[0].title.as_deref(), Some("Primary"));
        assert_eq!(launched[0].window_id, 100);
        assert_eq!(launched[0].socket, "unix:/tmp/kitty-test");
    }

    // Second worker on same repo creates a new sibling slot my-app-1.
    let w2 = runtime
        .create_worker(CreateWorkerParams {
            project: "my-app".into(),
            cli: Some(WorkerCli::Omp),
            name: Some("Auth Fix".into()),
            model: Some("claude-sonnet-5-5".into()),
            prompt: Some("fix login".into()),
            use_worktree: None,
            branch_name: None,
            base_branch: None,
            focus: false,
        })
        .await
        .unwrap();
    let wt2 = w2.worktree_path.clone().expect("expected sibling worktree");
    let br2 = w2.branch_name.clone().expect("expected branch name");
    assert!(wt2.exists());
    assert_eq!(wt2, canonical_repo.parent().unwrap().join("my-app-1"));
    assert!(br2.contains("auth-fix"));
    // focus: false leaves Focus on w1.
    assert_eq!(store.get_focus().unwrap().as_deref(), Some(w1.id.as_str()));

    // Verify omp launch command targeted the worktree directory.
    {
        let launched = transport.launched.lock().unwrap();
        assert_eq!(launched.len(), 2);
        assert_eq!(launched[1].cwd, wt2);
        assert_eq!(launched[1].cmd[0], "omp");
        assert!(launched[1].cmd.contains(&"--model".to_string()));
        assert!(launched[1].cmd.contains(&"claude-sonnet-5-5".to_string()));
        assert!(launched[1].cmd.contains(&"fix login".to_string()));
    }

    // Make uncommitted changes in w2 worktree and check truncated diff.
    std::fs::write(wt2.join("main.rs"), format!("fn main() {{ /* {} */ }}\n", "a".repeat(2000))).unwrap();
    std::fs::write(wt2.join("new_file.txt"), "draft\n").unwrap();
    let diff = runtime.get_worker_diff(&w2.id, 300).unwrap();
    assert!(diff.contains("main.rs"));
    assert!(diff.contains("new_file.txt"));
    assert!(diff.len() <= 300);
    assert!(diff.contains("truncated"));

    // Focus w2, queue attention, then archive w2 normally:
    // worktree MUST be retained on disk in the pool and branch preserved untouched.
    runtime.switch_focus(&w2.id).await.unwrap();
    store
        .upsert_attention(&hypersession_core::AttentionItem {
            id: "att-w2".into(),
            worker_id: w2.id.clone(),
            worker_name: w2.name.clone(),
            reason: hypersession_core::AttentionReason::Completed,
            summary: "Done".into(),
            needs_from_user: None,
            created_at: "2026-12-24T00:00:00Z".into(),
            updated_at: "2026-12-24T00:00:00Z".into(),
        })
        .unwrap();

    runtime.archive_worker(&w2.id, false).await.unwrap();
    assert!(wt2.exists(), "worktree must be retained on normal archive");
    assert_eq!(
        store.get_worker(&w2.id).unwrap().unwrap().status,
        WorkerStatus::Archived
    );
    assert!(store.list_attention().unwrap().is_empty());
    // Focus cleared because archived worker was focused.
    assert_eq!(store.get_focus().unwrap(), None);
    // Branch preserved and not auto-merged into main repo.
    assert!(git(&canonical_repo, &["branch", "--list", &br2]).contains(&br2));
    assert!(!canonical_repo.join("new_file.txt").exists());

    // Third worker with explicit branch sees dirty retained my-app-1 and creates my-app-2.
    let w3 = runtime
        .create_worker(CreateWorkerParams {
            project: "my-app".into(),
            cli: Some(WorkerCli::Omp),
            name: Some("Clean Task".into()),
            model: None,
            prompt: None,
            use_worktree: Some(true),
            branch_name: Some("feat/clean-task".into()),
            base_branch: None,
            focus: false,
        })
        .await
        .unwrap();
    let wt3 = w3.worktree_path.clone().unwrap();
    assert_eq!(wt3, canonical_repo.parent().unwrap().join("my-app-2"));
    std::fs::write(wt3.join("clean_only.txt"), "branch commit\n").unwrap();
    git(&wt3, &["add", "clean_only.txt"]);
    git(&wt3, &["commit", "-m", "clean task commit"]);

    // Archiving w3 retains wt3 on disk and preserves its branch without auto-merging.
    runtime.archive_worker(&w3.id, false).await.unwrap();
    assert!(wt3.exists(), "worktree must be retained on normal archive");
    assert_eq!(
        store.get_worker(&w3.id).unwrap().unwrap().status,
        WorkerStatus::Archived
    );
    assert!(git(&canonical_repo, &["branch", "--list", "feat/clean-task"]).contains("feat/clean-task"));
    assert!(!canonical_repo.join("clean_only.txt").exists());
}

#[tokio::test]
async fn list_projects_excludes_linked_worktrees_and_create_worker_resolves_logical_name() {
    let tmp = tempfile::tempdir().unwrap();
    let projects_root = tmp.path().join("projects");
    let project_parent = projects_root.join("hypersession");
    let main_repo = project_parent.join("hypersession-main");
    let linked_wt_1 = project_parent.join("hypersession-1");
    let linked_wt_2 = project_parent.join("hypersession-wt-old");
    init_real_repo(&main_repo);
    let canonical_main = std::fs::canonicalize(&main_repo).unwrap();

    git(
        &main_repo,
        &[
            "worktree",
            "add",
            "-b",
            "worker/existing-1",
            &linked_wt_1.to_string_lossy(),
        ],
    );
    git(
        &main_repo,
        &[
            "worktree",
            "add",
            "-b",
            "worker/existing-2",
            &linked_wt_2.to_string_lossy(),
        ],
    );

    let transport = Arc::new(MockTransport::new("unix:/tmp/kitty-test"));
    let (runtime, _store) = make_runtime(tmp.path(), vec![projects_root], transport);

    let listed = runtime.list_projects(None).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, "hypersession");
    assert_eq!(listed[0].path, canonical_main);
    assert!(listed[0].is_git_repo);

    let filtered = runtime.list_projects(Some("hyper")).unwrap();
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].name, "hypersession");

    let worker = runtime
        .create_worker(CreateWorkerParams {
            project: "hypersession".into(),
            cli: Some(WorkerCli::Omp),
            name: Some("SlotCheck".into()),
            model: None,
            prompt: None,
            use_worktree: Some(false),
            branch_name: None,
            base_branch: None,
            focus: false,
        })
        .await
        .unwrap();
    assert_eq!(worker.repo_path, canonical_main);
    assert!(worker.worktree_path.is_none());
}

#[tokio::test]
async fn worktree_pool_reuses_siblings_guards_dirty_and_occupied_and_retains_on_reconcile_and_archive() {
    let tmp = tempfile::tempdir().unwrap();
    let projects_root = tmp.path().join("projects");
    let proj_parent = projects_root.join("demo");
    let main_repo = proj_parent.join("demo-main");
    init_real_repo(&main_repo);
    let canonical_main = std::fs::canonicalize(&main_repo).unwrap();
    let canonical_parent = std::fs::canonicalize(&proj_parent).unwrap();

    // Add a feature commit on a separate branch for explicit baseBranch verification.
    git(&main_repo, &["checkout", "-b", "feat/base"]);
    std::fs::write(main_repo.join("base.txt"), "from feat/base\n").unwrap();
    git(&main_repo, &["add", "base.txt"]);
    git(&main_repo, &["commit", "-m", "feat base"]);
    git(&main_repo, &["checkout", "main"]);

    // External worktree outside parent dir (must be ignored by pool).
    let ext_wt = tmp.path().join(".paseo").join("worktrees").join("demo-ext");
    std::fs::create_dir_all(ext_wt.parent().unwrap()).unwrap();
    git(
        &main_repo,
        &["worktree", "add", "-b", "worker/ext", &ext_wt.to_string_lossy()],
    );

    // One dirty sibling worktree (staged change) and one clean sibling worktree.
    let wt_dirty = proj_parent.join("demo-1");
    let wt_clean = proj_parent.join("demo-2");
    git(
        &main_repo,
        &["worktree", "add", "-b", "worker/old-1", &wt_dirty.to_string_lossy()],
    );
    std::fs::write(wt_dirty.join("staged.txt"), "staged\n").unwrap();
    git(&wt_dirty, &["add", "staged.txt"]);

    git(
        &main_repo,
        &["worktree", "add", "-b", "worker/old-2", &wt_clean.to_string_lossy()],
    );
    let canonical_clean = std::fs::canonicalize(&wt_clean).unwrap();

    let transport = Arc::new(MockTransport::new("unix:/tmp/kitty-test"));
    let (runtime, store) = make_runtime(tmp.path(), vec![projects_root], transport.clone());

    // 1. First worker skips dirty demo-1 and external .paseo, picks clean sibling demo-2,
    //    and branches from explicit baseBranch feat/base.
    let w1 = runtime
        .create_worker(CreateWorkerParams {
            project: "demo".into(),
            cli: Some(WorkerCli::Omp),
            name: Some("First".into()),
            base_branch: Some("feat/base".into()),
            focus: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(w1.worktree_path, Some(canonical_clean.clone()));
    assert!(canonical_clean.join("base.txt").exists());

    // 2. Second worker skips dirty demo-1 and occupied demo-2, falls back to clean main checkout.
    let w2 = runtime
        .create_worker(CreateWorkerParams {
            project: "demo".into(),
            cli: Some(WorkerCli::Omp),
            name: Some("Second".into()),
            focus: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(w2.worktree_path, None);
    assert_eq!(w2.repo_path, canonical_main);
    assert!(!canonical_main.join("base.txt").exists());

    // 3. Third worker creates new sibling slot demo-3 (demo-1 dirty, demo-2 and main occupied, .paseo ignored).
    let w3 = runtime
        .create_worker(CreateWorkerParams {
            project: "demo".into(),
            cli: Some(WorkerCli::Omp),
            name: Some("Third".into()),
            focus: false,
            ..Default::default()
        })
        .await
        .unwrap();
    let expected_slot3 = canonical_parent.join("demo-3");
    assert_eq!(w3.worktree_path, Some(expected_slot3.clone()));
    assert!(expected_slot3.exists());

    // 4. Reconciliation archives exited worker w3 (closed Kitty window / dead PID)
    //    and retains demo-3 on disk in the pool.
    transport
        .windows
        .lock()
        .unwrap()
        .retain(|w| w.window_id != w3.kitty_window_id.unwrap());
    let report = runtime.reconcile_workers().await.unwrap();
    assert!(report.archived.contains(&w3.id));
    assert_eq!(
        store.get_worker(&w3.id).unwrap().unwrap().status,
        WorkerStatus::Archived
    );
    assert!(expected_slot3.exists());

    // 5. Archiving w1 normally also retains demo-2 on disk, allowing reuse.
    runtime.archive_worker(&w1.id, false).await.unwrap();
    assert!(canonical_clean.exists());
    let w4 = runtime
        .create_worker(CreateWorkerParams {
            project: "demo".into(),
            cli: Some(WorkerCli::Omp),
            name: Some("Reuse".into()),
            focus: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        w4.worktree_path == Some(canonical_clean) || w4.worktree_path == Some(expected_slot3),
        "expected w4 to reuse a retained sibling worktree, got {:?}",
        w4.worktree_path
    );
}

#[tokio::test]
async fn create_worker_auto_names_fictional_characters_uses_worker_branch_and_collision_suffix() {
    let tmp = tempfile::tempdir().unwrap();
    let projects_root = tmp.path().join("projects");
    let repo = projects_root.join("alpha");
    init_real_repo(&repo);
    let canonical_repo = std::fs::canonicalize(&repo).unwrap();

    // Pre-create worker/milou so the first auto-named worker (Milou) hits a git branch collision.
    git(&canonical_repo, &["branch", "worker/milou"]);

    let transport = Arc::new(MockTransport::new("unix:/tmp/kitty-test"));
    let (runtime, store) = make_runtime(tmp.path(), vec![projects_root], transport.clone());

    // First auto-named worker gets Milou; branch gets a short disambiguating suffix because worker/milou exists.
    let c1 = runtime
        .create_worker_detailed(CreateWorkerParams {
            project: "alpha".into(),
            focus: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(c1.worker.name, "Milou");
    assert_eq!(c1.base_branch, "main");
    let b1 = c1.worker.branch_name.as_deref().unwrap();
    assert!(
        b1.starts_with("worker/milou-") && b1.len() > "worker/milou-".len(),
        "expected collision suffix on {b1}"
    );

    // Second auto-named worker gets next unused fictional name (Paf) with clean worker/paf branch.
    let c2 = runtime
        .create_worker_detailed(CreateWorkerParams {
            project: "alpha".into(),
            focus: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(c2.worker.name, "Paf");
    assert_eq!(c2.worker.branch_name.as_deref(), Some("worker/paf"));
    assert_eq!(c2.base_branch, "main");

    // Case-insensitive collision check: an active worker named "JACK" skips Jack and picks Groot.
    let mut manual = c2.worker.clone();
    manual.id = "manual-jack".into();
    manual.name = "JACK".into();
    manual.pid = 7777;
    manual.kitty_window_id = Some(999);
    manual.worktree_path = Some(tmp.path().join("fake-jack"));
    store.upsert_worker(&manual).unwrap();

    let c3 = runtime
        .create_worker_detailed(CreateWorkerParams {
            project: "alpha".into(),
            focus: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(c3.worker.name, "Groot");
    assert_eq!(c3.worker.branch_name.as_deref(), Some("worker/groot"));

    // Explicit name overrides auto-naming and uses worker/<slug>.
    let c4 = runtime
        .create_worker_detailed(CreateWorkerParams {
            project: "alpha".into(),
            name: Some("Custom Bot".into()),
            focus: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(c4.worker.name, "Custom Bot");
    assert_eq!(c4.worker.branch_name.as_deref(), Some("worker/custom-bot"));

    // Kitty tab titles receive the resolved worker names.
    let launched = transport.launched.lock().unwrap();
    assert_eq!(launched[0].title.as_deref(), Some("Milou"));
    assert_eq!(launched[1].title.as_deref(), Some("Paf"));
    assert_eq!(launched[2].title.as_deref(), Some("Groot"));
    assert_eq!(launched[3].title.as_deref(), Some("Custom Bot"));
}

#[tokio::test]
async fn create_worker_reads_default_cli_and_model_live_from_sqlite() {
    let tmp = tempfile::tempdir().unwrap();
    let projects_root = tmp.path().join("projects");
    let repo = projects_root.join("beta");
    init_real_repo(&repo);

    let transport = Arc::new(MockTransport::new("unix:/tmp/kitty-test"));
    let (runtime, store) = make_runtime(tmp.path(), vec![projects_root.clone()], transport.clone());

    // Configure initial SQLite defaults: agy + gemini-4-neon-high.
    let mut cfg = AppConfig::defaults(tmp.path().join("daemon.db"), tmp.path().join("daemon.sock"));
    cfg.project_roots = vec![projects_root];
    cfg.default_worker_cli = WorkerCli::Agy;
    cfg.default_worker_model = Some("gemini-4-neon-high".into());
    store.save_settings(&cfg).unwrap();

    let w1 = runtime
        .create_worker(CreateWorkerParams {
            project: "beta".into(),
            cli: None,
            model: None,
            focus: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(w1.cli, WorkerCli::Agy);
    assert_eq!(w1.model.as_deref(), Some("gemini-4-neon-high"));
    {
        let launched = transport.launched.lock().unwrap();
        assert_eq!(launched[0].cmd, vec!["agy", "--model", "gemini-4-neon-high"]);
    }

    // Update defaults live in SQLite without recreating DaemonRuntime.
    cfg.default_worker_cli = WorkerCli::Omp;
    cfg.default_worker_model = Some("anthropic/claude-opus-5-5".into());
    store.save_settings(&cfg).unwrap();

    let w2 = runtime
        .create_worker(CreateWorkerParams {
            project: "beta".into(),
            cli: None,
            model: None,
            focus: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(w2.cli, WorkerCli::Omp);
    assert_eq!(w2.model.as_deref(), Some("anthropic/claude-opus-5-5"));
    {
        let launched = transport.launched.lock().unwrap();
        assert_eq!(launched[1].cmd, vec!["omp", "--model", "anthropic/claude-opus-5-5"]);
    }
}

#[tokio::test]
async fn create_worker_auto_name_falls_back_to_numeric_suffix_when_list_exhausted() {
    let tmp = tempfile::tempdir().unwrap();
    let projects_root = tmp.path().join("projects");
    let repo = projects_root.join("gamma");
    init_real_repo(&repo);

    let transport = Arc::new(MockTransport::new("unix:/tmp/kitty-test"));
    let (runtime, store) = make_runtime(tmp.path(), vec![projects_root], transport);

    // Mark every curated default name as occupied by an active non-archived worker.
    let now = "2026-12-24T00:00:00Z".to_string();
    for (idx, name) in hypersession_daemon::DEFAULT_WORKER_NAMES.iter().enumerate() {
        store
            .upsert_worker(&hypersession_core::Worker {
                id: format!("occ-{idx}"),
                cli: WorkerCli::Omp,
                name: name.to_lowercase(),
                adopted: false,
                pid: 8000 + idx as u32,
                proc_start_time: None,
                kitty_socket: Some("unix:/tmp/kitty-test".into()),
                kitty_window_id: Some(800 + idx as u64),
                session_id: None,
                transcript_path: None,
                repo_path: repo.clone(),
                worktree_path: Some(tmp.path().join(format!("fake-wt-{idx}"))),
                branch_name: Some(format!("worker/occ-{idx}")),
                model: None,
                status: WorkerStatus::Idle,
                last_summary: None,
                needs_from_user: None,
                pending_question: None,
                last_turn_source: None,
                last_cursor: None,
                created_at: now.clone(),
                updated_at: now.clone(),
            })
            .unwrap();
    }

    let w = runtime
        .create_worker(CreateWorkerParams {
            project: "gamma".into(),
            focus: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(w.name, "Milou-2");
    assert_eq!(w.branch_name.as_deref(), Some("worker/milou-2"));
}
