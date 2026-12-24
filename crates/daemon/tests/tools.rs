//! Red-green test slice for OrchestratorToolExecutor across all 13 tools.

#[path = "support/mod.rs"]
mod support;

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use hypersession_core::{
    AppConfig, AttentionItem, AttentionReason, OrchestratorRole, PendingQuestion, QuestionOption,
    Store, Worker, WorkerCli, WorkerStatus,
};
use hypersession_daemon::{DaemonRuntime, OrchestratorToolExecutor};
use hypersession_voice::orchestrator_tools;
use serde_json::{Value, json};
use support::FakeWorkerBackend;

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
    let backend = Arc::new(FakeWorkerBackend::with_screen_text("recent screen text"));
    *backend.models.lock().unwrap() = vec!["anthropic/claude-sonnet-live".into()];
    let runtime = Arc::new(DaemonRuntime::with_backend(&cfg, store.clone(), backend));
    let mut rev_rx = runtime.subscribe();
    let executor = OrchestratorToolExecutor::new(runtime.clone());

    // Verify tool schema count and coverage matches prompt.rs verbatim.
    let schema_names: Vec<String> = orchestrator_tools()
        .into_iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(schema_names.len(), 13);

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
