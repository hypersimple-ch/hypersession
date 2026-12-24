//! Red-green test slice for OrchestratorToolExecutor across all 13 tools.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use hypersession_core::{
    AppConfig, AttentionItem, AttentionReason, OrchestratorRole, PendingQuestion, QuestionOption,
    Store, Worker, WorkerCli, WorkerStatus,
};
use hypersession_daemon::{DaemonRuntime, OrchestratorToolExecutor};
use hypersession_terminal::{
    DiscoveryPaths, KittyForegroundProcess, KittyWindowInfo, OmpIpcRequest, OmpIpcResponse,
    TerminalTransport, TransportError,
};
use hypersession_voice::orchestrator_tools;
use serde_json::{Value, json};

type LaunchCall = (String, PathBuf, Option<String>, Vec<String>);

#[derive(Default)]
struct MockTransport {
    sockets: Vec<String>,
    next_window_id: Mutex<u64>,
    windows: Mutex<Vec<KittyWindowInfo>>,
    focused: Mutex<Vec<(String, u64)>>,
    launched: Mutex<Vec<LaunchCall>>,
    ipc_calls: Mutex<Vec<(u32, OmpIpcRequest)>>,
    sent_texts: Mutex<Vec<(String, u64, String, bool)>>,
    sent_keys: Mutex<Vec<(String, u64, Vec<String>)>>,
    screen_text: String,
}

#[async_trait::async_trait]
impl TerminalTransport for MockTransport {
    async fn discover_sockets(&self) -> Result<Vec<String>, TransportError> {
        Ok(self.sockets.clone())
    }

    async fn list_windows(&self, _socket: &str) -> Result<Vec<KittyWindowInfo>, TransportError> {
        Ok(self.windows.lock().unwrap().clone())
    }

    async fn focus_window(&self, socket: &str, window_id: u64) -> Result<(), TransportError> {
        self.focused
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
        Ok(self.screen_text.clone())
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
        socket: &str,
        cwd: &Path,
        title: Option<&str>,
        cmd: &[String],
    ) -> Result<u64, TransportError> {
        let mut guard = self.next_window_id.lock().unwrap();
        *guard += 1;
        let wid = *guard;
        self.launched.lock().unwrap().push((
            socket.to_string(),
            cwd.to_path_buf(),
            title.map(str::to_string),
            cmd.to_vec(),
        ));
        self.windows.lock().unwrap().push(KittyWindowInfo {
            socket: socket.to_string(),
            os_window_id: 1,
            window_id: wid,
            tab_id: wid,
            pid: 5000 + wid as u32,
            cwd: Some(cwd.to_string_lossy().into_owned()),
            title: Some(title.unwrap_or("worker").to_string()),
            cmdline: cmd.to_vec(),
            is_focused: false,
            os_window_focused: false,
            tab_focused: false,
            window_focused: false,
            foreground_processes: vec![KittyForegroundProcess {
                pid: 5000 + wid as u32,
                cmdline: cmd.to_vec(),
                cwd: Some(cwd.to_string_lossy().into_owned()),
            }],
        });
        Ok(wid)
    }

    async fn omp_ipc_request(
        &self,
        pid: u32,
        request: &OmpIpcRequest,
    ) -> Result<OmpIpcResponse, TransportError> {
        self.ipc_calls.lock().unwrap().push((pid, request.clone()));
        Ok(OmpIpcResponse {
            ok: true,
            message: Some("ok".into()),
            models: Some(vec!["anthropic/claude-sonnet-live".into()]),
            error: None,
        })
    }
}

fn init_git_repo(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    let run = |args: &[&str]| {
        let st = Command::new("git")
            .args(args)
            .current_dir(path)
            .status()
            .unwrap();
        assert!(st.success(), "git {:?} failed", args);
    };
    run(&["init", "-b", "main"]);
    run(&["config", "user.email", "test@example.com"]);
    run(&["config", "user.name", "Test"]);
    std::fs::write(path.join("README.md"), "# demo\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-m", "init"]);
}

#[tokio::test]
async fn all_13_orchestrator_tools_execute_log_and_return_structured_json() {
    let dir = tempfile::tempdir().unwrap();
    let projects_root = dir.path().join("projects");
    let repo = projects_root.join("alpha");
    init_git_repo(&repo);
    std::fs::write(repo.join("README.md"), "# demo updated\n").unwrap();

    let db = dir.path().join("hs.db");
    let sock = dir.path().join("hs.sock");
    let mut env = HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    env.insert(
        "PROJECT_ROOTS".into(),
        projects_root.to_string_lossy().into_owned(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();

    let store = Arc::new(Store::open(&db).unwrap());
    let transport = Arc::new(MockTransport {
        sockets: vec!["unix:/tmp/kitty-test".into()],
        screen_text: "recent screen text".into(),
        ..Default::default()
    });
    let runtime = Arc::new(DaemonRuntime::with_transport(
        &cfg,
        store.clone(),
        transport.clone(),
        DiscoveryPaths {
            proc_root: dir.path().join("proc"),
            hypersession_workers_dir: dir.path().join("hs-workers"),
            session_bridge_dir: dir.path().join("session-bridge"),
        },
    ));
    let mut rev_rx = runtime.subscribe();
    let executor = OrchestratorToolExecutor::new(runtime.clone());

    // Verify tool schema count and coverage matches prompt.rs verbatim.
    let schema_names: Vec<String> = orchestrator_tools()
        .into_iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(schema_names.len(), 14);

    // 1. list_projects
    let r = executor.execute("list_projects", &json!({})).await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["projects"][0]["name"], "alpha");

    // 2. list_models
    let r = executor
        .execute("list_models", &json!({ "query": "claude" }))
        .await;
    assert_eq!(r["ok"], true, "{r}");
    assert!(!r["models"].as_array().unwrap().is_empty());

    // 3. create_worker (repo dirty is fine when spawning without worktree)
    let r = executor
        .execute(
            "create_worker",
            &json!({
                "project": "alpha",
                "name": "worker-alpha",
                "provider": "omp",
                "model": "anthropic/claude-sonnet-5-5",
                "prompt": "Fix login bug",
                "useWorktree": false,
                "focus": true
            }),
        )
        .await;
    assert_eq!(r["ok"], true, "{r}");
    let worker_id = r["worker"]["id"].as_str().unwrap().to_string();
    assert!(rev_rx.has_changed().unwrap());
    let _ = rev_rx.borrow_and_update();

    // 4. list_workers
    let r = executor
        .execute("list_workers", &json!({ "includeArchived": false }))
        .await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["workers"].as_array().unwrap().len(), 1);

    // 5. dispatch_to_worker (by name)
    let r = executor
        .execute(
            "dispatch_to_worker",
            &json!({
                "worker": "worker-alpha",
                "message": "Run cargo test",
                "mode": "steer"
            }),
        )
        .await;
    assert_eq!(r["ok"], true, "{r}");

    // 6. read_worker_context
    let r = executor
        .execute(
            "read_worker_context",
            &json!({ "worker": worker_id, "limit": 10 }),
        )
        .await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["kind"], "screen_text");
    assert_eq!(r["text"], "recent screen text");

    // 7. get_worker_diff
    let r = executor
        .execute("get_worker_diff", &json!({ "worker": "worker-alpha" }))
        .await;
    assert_eq!(r["ok"], true, "{r}");
    assert!(r["diff"].as_str().unwrap().contains("demo updated"));

    // 8. control_worker_cli
    let r = executor
        .execute(
            "control_worker_cli",
            &json!({
                "worker": "worker-alpha",
                "action": "set_model",
                "value": "anthropic/claude-opus-5-5"
            }),
        )
        .await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["worker"]["model"], "anthropic/claude-opus-5-5");

    // 9. answer_worker_question (set a pending question first)
    let mut w = store.get_worker(&worker_id).unwrap().unwrap();
    w.status = WorkerStatus::NeedsInput;
    w.pending_question = Some(PendingQuestion {
        request_id: "q1".into(),
        question: "Proceed?".into(),
        options: vec![
            QuestionOption {
                id: "yes".into(),
                label: "Yes".into(),
                description: None,
                selected: false,
            },
            QuestionOption {
                id: "no".into(),
                label: "No".into(),
                description: None,
                selected: false,
            },
        ],
        multi_select: false,
        raw_html: None,
        created_at: "2026-12-24T00:00:00Z".into(),
    });
    store.upsert_worker(&w).unwrap();

    let r = executor
        .execute(
            "answer_worker_question",
            &json!({
                "worker": "worker-alpha",
                "answer": "Yes",
                "approve": true
            }),
        )
        .await;
    assert_eq!(r["ok"], true, "{r}");

    // 10. switch_focus (create a second worker directly in SQLite)
    store
        .upsert_worker(&Worker {
            id: "w-beta".into(),
            cli: WorkerCli::Agy,
            name: "beta".into(),
            adopted: true,
            pid: 6001,
            proc_start_time: Some(100),
            kitty_socket: Some("unix:/tmp/kitty-test".into()),
            kitty_window_id: Some(99),
            session_id: None,
            transcript_path: None,
            repo_path: repo.clone(),
            worktree_path: None,
            branch_name: None,
            model: None,
            status: WorkerStatus::Completed,
            last_summary: Some("Beta done".into()),
            needs_from_user: None,
            pending_question: None,
            last_turn_source: None,
            last_cursor: None,
            created_at: "2026-12-24T00:00:01Z".into(),
            updated_at: "2026-12-24T00:00:01Z".into(),
        })
        .unwrap();
    let r = executor
        .execute("switch_focus", &json!({ "worker": "beta" }))
        .await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(store.get_focus().unwrap().as_deref(), Some("w-beta"));

    // 11. drain_attention_queue
    store
        .upsert_attention(&AttentionItem {
            id: "att-1".into(),
            worker_id: worker_id.clone(),
            worker_name: "worker-alpha".into(),
            reason: AttentionReason::Completed,
            summary: "Alpha finished".into(),
            needs_from_user: Some("Review".into()),
            created_at: "2026-12-24T00:00:02Z".into(),
            updated_at: "2026-12-24T00:00:02Z".into(),
        })
        .unwrap();
    let r = executor.execute("drain_attention_queue", &json!({})).await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["decision"]["kind"], "auto_focus");
    assert!(r["prompt"].as_str().unwrap().contains("[TURN_BOUNDARY:AUTO_FOCUS]"));

    // 12. cancel_worker
    let r = executor
        .execute("cancel_worker", &json!({ "worker": "worker-alpha" }))
        .await;
    assert_eq!(r["ok"], true, "{r}");

    // 13. archive_worker
    let r = executor
        .execute(
            "archive_worker",
            &json!({ "worker": "worker-alpha", "force": false }),
        )
        .await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["worker"]["status"], "archived");

    // Domain error returns structured { ok: false, error } without panicking.
    let err_r: Value = executor
        .execute("switch_focus", &json!({ "worker": "does-not-exist" }))
        .await;
    assert_eq!(err_r["ok"], false);
    assert!(err_r["error"].as_str().is_some_and(|s| !s.is_empty()));

    // Unknown tool returns structured error too.
    let unk = executor.execute("bogus_tool", &json!({})).await;
    assert_eq!(unk["ok"], false);

    // Every tool call logged an OrchestratorRole::Tool message in SQLite.
    let msgs = store.list_orchestrator_messages(50).unwrap();
    let tool_msgs: Vec<_> = msgs
        .iter()
        .filter(|m| m.role == OrchestratorRole::Tool)
        .collect();
    assert_eq!(tool_msgs.len(), 15, "expected 13 ok + 2 error tool logs");
}

#[tokio::test]
async fn create_worker_tool_applies_live_sqlite_defaults_auto_names_and_returns_base_branch() {
    let dir = tempfile::tempdir().unwrap();
    let projects_root = dir.path().join("projects");
    let repo = projects_root.join("alpha");
    init_git_repo(&repo);

    let db = dir.path().join("hs.db");
    let sock = dir.path().join("hs.sock");
    let mut cfg = AppConfig::defaults(db.clone(), sock);
    cfg.project_roots = vec![projects_root.clone()];
    cfg.default_worker_cli = WorkerCli::Agy;
    cfg.default_worker_model = Some("gemini-4-neon-high".into());

    let store = Arc::new(Store::open(&db).unwrap());
    store.save_settings(&cfg).unwrap();

    let transport = Arc::new(MockTransport {
        sockets: vec!["unix:/tmp/kitty-test".into()],
        ..Default::default()
    });
    let runtime = Arc::new(DaemonRuntime::with_transport(
        &cfg,
        store.clone(),
        transport.clone(),
        DiscoveryPaths {
            proc_root: dir.path().join("proc"),
            hypersession_workers_dir: dir.path().join("hs-workers"),
            session_bridge_dir: dir.path().join("session-bridge"),
        },
    ));
    let executor = OrchestratorToolExecutor::new(runtime);

    // First spawn omits name, provider, model, and baseBranch.
    let r1 = executor
        .execute("create_worker", &json!({ "project": "alpha", "focus": false }))
        .await;
    assert_eq!(r1["ok"], true, "{r1}");
    assert_eq!(r1["baseBranch"], "main");
    assert_eq!(r1["worker"]["name"], "Milou");
    assert_eq!(r1["worker"]["cli"], "agy");
    assert_eq!(r1["worker"]["model"], "gemini-4-neon-high");
    assert_eq!(r1["worker"]["branch_name"], "worker/milou");
    {
        let launched = transport.launched.lock().unwrap();
        assert_eq!(launched[0].3, vec!["agy", "--model", "gemini-4-neon-high"]);
    }

    // Mutate SQLite defaults live; next tool call picks up omp + claude-opus-5-5 immediately.
    cfg.default_worker_cli = WorkerCli::Omp;
    cfg.default_worker_model = Some("anthropic/claude-opus-5-5".into());
    store.save_settings(&cfg).unwrap();

    let r2 = executor
        .execute("create_worker", &json!({ "project": "alpha", "focus": false }))
        .await;
    assert_eq!(r2["ok"], true, "{r2}");
    assert_eq!(r2["baseBranch"], "main");
    assert_eq!(r2["worker"]["name"], "Paf");
    assert_eq!(r2["worker"]["cli"], "omp");
    assert_eq!(r2["worker"]["model"], "anthropic/claude-opus-5-5");
    assert_eq!(r2["worker"]["branch_name"], "worker/paf");
    {
        let launched = transport.launched.lock().unwrap();
        assert_eq!(
            launched[1].3,
            vec!["omp", "--model", "anthropic/claude-opus-5-5"]
        );
    }
}

#[tokio::test]
async fn reset_worker_branch_tool_handles_clean_rename_fallback_dirty_and_force() {
    let dir = tempfile::tempdir().unwrap();
    let projects_root = dir.path().join("projects");
    let repo = projects_root.join("alpha");
    init_git_repo(&repo);

    // Create a second local base branch with distinct content.
    let run = |path: &Path, args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(path)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    run(&repo, &["checkout", "-b", "feat/new-base"]);
    std::fs::write(repo.join("README.md"), "# new base\n").unwrap();
    std::fs::write(repo.join("new-base.txt"), "hello\n").unwrap();
    run(&repo, &["add", "."]);
    run(&repo, &["commit", "-m", "new base commit"]);
    run(&repo, &["checkout", "main"]);

    let db = dir.path().join("hs.db");
    let sock = dir.path().join("hs.sock");
    let mut env = HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    env.insert(
        "PROJECT_ROOTS".into(),
        projects_root.to_string_lossy().into_owned(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();

    let store = Arc::new(Store::open(&db).unwrap());
    let transport = Arc::new(MockTransport {
        sockets: vec!["unix:/tmp/kitty-test".into()],
        ..Default::default()
    });
    let runtime = Arc::new(DaemonRuntime::with_transport(
        &cfg,
        store.clone(),
        transport.clone(),
        DiscoveryPaths {
            proc_root: dir.path().join("proc"),
            hypersession_workers_dir: dir.path().join("hs-workers"),
            session_bridge_dir: dir.path().join("session-bridge"),
        },
    ));
    let mut rev_rx = runtime.subscribe();
    let executor = OrchestratorToolExecutor::new(runtime.clone());

    // Spawn worker focused on repo/pool from main.
    let created = executor
        .execute(
            "create_worker",
            &json!({
                "project": "alpha",
                "name": "Milou Bot",
                "provider": "omp",
                "branchName": "worker/initial",
                "focus": true
            }),
        )
        .await;
    assert_eq!(created["ok"], true, "{created}");
    let worker_id = created["worker"]["id"].as_str().unwrap().to_string();
    let target_dir = created["worker"]["worktree_path"]
        .as_str()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(created["worker"]["repo_path"].as_str().unwrap()));
    assert_eq!(run(&target_dir, &["branch", "--show-current"]), "worker/initial");
    assert!(!target_dir.join("new-base.txt").exists());
    let _ = rev_rx.borrow_and_update();

    // 1. Clean reset defaulting to Focus and current branch.
    let r = executor
        .execute("reset_worker_branch", &json!({ "baseBranch": "feat/new-base" }))
        .await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["worker"]["branch_name"], "worker/initial");
    assert_eq!(
        store.get_worker(&worker_id).unwrap().unwrap().branch_name.as_deref(),
        Some("worker/initial")
    );
    assert!(target_dir.join("new-base.txt").exists());
    assert!(rev_rx.has_changed().unwrap());
    let _ = rev_rx.borrow_and_update();
    assert_eq!(
        transport
            .sent_texts
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, _, text, _)| text == "/clear")
            .count(),
        1
    );

    // 2. Optional branch rename back to main.
    let r = executor
        .execute(
            "reset_worker_branch",
            &json!({
                "worker": "Milou Bot",
                "baseBranch": "main",
                "branchName": "worker/renamed-branch"
            }),
        )
        .await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["worker"]["branch_name"], "worker/renamed-branch");
    assert_eq!(
        run(&target_dir, &["branch", "--show-current"]),
        "worker/renamed-branch"
    );
    assert_eq!(
        store.get_worker(&worker_id).unwrap().unwrap().branch_name.as_deref(),
        Some("worker/renamed-branch")
    );
    assert!(!target_dir.join("new-base.txt").exists());
    assert_eq!(
        transport
            .sent_texts
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, _, text, _)| text == "/clear")
            .count(),
        2
    );

    // 3. Fallback branch generation worker/<slug(name)> when stored branch_name is None.
    let mut w = store.get_worker(&worker_id).unwrap().unwrap();
    w.branch_name = None;
    store.upsert_worker(&w).unwrap();
    let r = executor
        .execute("reset_worker_branch", &json!({ "baseBranch": "feat/new-base" }))
        .await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["worker"]["branch_name"], "worker/milou-bot");
    assert_eq!(
        run(&target_dir, &["branch", "--show-current"]),
        "worker/milou-bot"
    );
    assert_eq!(
        store.get_worker(&worker_id).unwrap().unwrap().branch_name.as_deref(),
        Some("worker/milou-bot")
    );
    assert_eq!(
        transport
            .sent_texts
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, _, text, _)| text == "/clear")
            .count(),
        3
    );

    // 4. Non-existent local base branch fails without changing git state or sending /clear.
    let r = executor
        .execute("reset_worker_branch", &json!({ "baseBranch": "nonexistent-branch" }))
        .await;
    assert_eq!(r["ok"], false, "{r}");
    assert_eq!(
        run(&target_dir, &["branch", "--show-current"]),
        "worker/milou-bot"
    );
    assert_eq!(
        transport
            .sent_texts
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, _, text, _)| text == "/clear")
            .count(),
        3
    );

    // 5. Dirty worktree rejected without force (no git change, no /clear).
    std::fs::write(target_dir.join("dirty.txt"), "untracked change\n").unwrap();
    std::fs::write(target_dir.join("README.md"), "# dirty tracked edit\n").unwrap();
    let r = executor
        .execute(
            "reset_worker_branch",
            &json!({ "baseBranch": "main", "branchName": "worker/should-not-happen" }),
        )
        .await;
    assert_eq!(r["ok"], false, "{r}");
    assert!(
        r["error"].as_str().unwrap().contains("uncommitted changes"),
        "{r}"
    );
    assert_eq!(
        run(&target_dir, &["branch", "--show-current"]),
        "worker/milou-bot"
    );
    assert_eq!(
        store.get_worker(&worker_id).unwrap().unwrap().branch_name.as_deref(),
        Some("worker/milou-bot")
    );
    assert_eq!(
        transport
            .sent_texts
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, _, text, _)| text == "/clear")
            .count(),
        3
    );

    // 6. force: true overrides dirty worktree, resets git, updates SQLite, and sends /clear.
    let r = executor
        .execute(
            "reset_worker_branch",
            &json!({
                "baseBranch": "main",
                "branchName": "worker/forced-reset",
                "force": true
            }),
        )
        .await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["worker"]["branch_name"], "worker/forced-reset");
    assert_eq!(
        run(&target_dir, &["branch", "--show-current"]),
        "worker/forced-reset"
    );
    assert_eq!(
        store.get_worker(&worker_id).unwrap().unwrap().branch_name.as_deref(),
        Some("worker/forced-reset")
    );
    assert_eq!(
        std::fs::read_to_string(target_dir.join("README.md")).unwrap(),
        "# demo\n"
    );
    assert!(!target_dir.join("new-base.txt").exists());
    assert_eq!(
        transport
            .sent_texts
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, _, text, _)| text == "/clear")
            .count(),
        4
    );
}
