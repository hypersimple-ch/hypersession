use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

use hypersession_core::{
    AppConfig, AttentionItem, AttentionReason, DispatchMode, PendingQuestion, QuestionOption,
    Store, Worker, WorkerCli, WorkerStatus,
};
use hypersession_daemon::DaemonRuntime;
use hypersession_terminal::{
    AnswerDeliveryMethod, AnswerQuestionResult, CliControlAction, SpawnWorkerRequest,
    SpawnedWorkerHandle, TransportError, WorkerBackend, WorkerContext, WorkerLivenessReport,
};
use hypersession_tools::{
    ToolContext, builtin_tool_registry, GROUP_ATTENTION, GROUP_WORKERS_CONTROL,
    GROUP_WORKERS_LIFECYCLE, GROUP_WORKERS_READ,
};
use hypersession_voice::orchestrator_tools;
use serde_json::{Value, json};

#[derive(Default)]
struct FakeWorkerBackend {
    models: Mutex<Vec<String>>,
    screen_text: Mutex<String>,
    next_spawn_pid: Mutex<u32>,
    dispatches: Mutex<Vec<(String, String, DispatchMode)>>,
    cancels: Mutex<Vec<String>>,
    controls: Mutex<Vec<(String, CliControlAction)>>,
    answers: Mutex<Vec<(String, String, String)>>,
    presented: Mutex<Vec<String>>,
}

impl FakeWorkerBackend {
    fn with_defaults() -> Self {
        Self {
            models: Mutex::new(vec![
                "anthropic/claude-sonnet-live".into(),
                "gemini-2.5-pro".into(),
            ]),
            screen_text: Mutex::new("recent screen text".into()),
            next_spawn_pid: Mutex::new(5100),
            ..Default::default()
        }
    }
}

#[async_trait::async_trait]
impl WorkerBackend for FakeWorkerBackend {
    async fn discover_for_reconcile(
        &self,
        _existing: &[Worker],
    ) -> Result<WorkerLivenessReport, TransportError> {
        Ok(WorkerLivenessReport {
            discovered: vec![],
            dead_worker_ids: vec![],
        })
    }

    async fn spawn_worker(
        &self,
        _request: &SpawnWorkerRequest,
    ) -> Result<SpawnedWorkerHandle, TransportError> {
        let mut next = self.next_spawn_pid.lock().unwrap();
        let pid = *next;
        *next += 1;
        Ok(SpawnedWorkerHandle {
            pid,
            proc_start_time: Some(100),
            kitty_socket: Some("unix:/tmp/fake-kitty".into()),
            kitty_window_id: Some((pid - 5000) as u64),
            session_id: None,
            transcript_path: None,
        })
    }

    async fn dispatch(
        &self,
        worker: &Worker,
        message: &str,
        mode: DispatchMode,
    ) -> Result<(), TransportError> {
        self.dispatches
            .lock()
            .unwrap()
            .push((worker.id.clone(), message.to_string(), mode));
        Ok(())
    }

    async fn answer_question(
        &self,
        worker: &Worker,
        question: &PendingQuestion,
        answer: &str,
    ) -> Result<AnswerQuestionResult, TransportError> {
        self.answers.lock().unwrap().push((
            worker.id.clone(),
            question.request_id.clone(),
            answer.to_string(),
        ));
        Ok(AnswerQuestionResult {
            matched_option: hypersession_terminal::match_question_option(question, answer),
            used_other: false,
            used_fallback: false,
            delivery_method: AnswerDeliveryMethod::OptionKeypress,
        })
    }

    async fn cancel(&self, worker: &Worker) -> Result<(), TransportError> {
        self.cancels.lock().unwrap().push(worker.id.clone());
        Ok(())
    }

    async fn control(
        &self,
        worker: &Worker,
        action: &CliControlAction,
    ) -> Result<(), TransportError> {
        self.controls
            .lock()
            .unwrap()
            .push((worker.id.clone(), action.clone()));
        Ok(())
    }

    async fn list_models(&self, _workers: &[Worker]) -> Result<Vec<String>, TransportError> {
        Ok(self.models.lock().unwrap().clone())
    }

    async fn read_context(
        &self,
        _worker: &Worker,
        _max_turns: usize,
    ) -> Result<WorkerContext, TransportError> {
        Ok(WorkerContext::ScreenText {
            text: self.screen_text.lock().unwrap().clone(),
        })
    }

    async fn present_worker(&self, worker: &Worker) -> Result<(), TransportError> {
        self.presented.lock().unwrap().push(worker.id.clone());
        Ok(())
    }

    async fn is_worker_focused(&self, _worker: &Worker) -> Option<bool> {
        Some(false)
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
async fn all_13_builtin_tools_match_schemas_groups_and_execute_against_daemon_runtime() {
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
    let backend = Arc::new(FakeWorkerBackend::with_defaults());
    let runtime = Arc::new(DaemonRuntime::with_backend(&cfg, store.clone(), backend));
    let registry = builtin_tool_registry(runtime.clone());

    // Verify all 13 specs match hypersession_voice::orchestrator_tools() verbatim.
    let active_specs = registry.active_specs();
    assert_eq!(active_specs.len(), 13);

    let legacy_tools: HashMap<String, Value> = orchestrator_tools()
        .into_iter()
        .map(|t| (t["name"].as_str().unwrap().to_string(), t))
        .collect();
    for spec in &active_specs {
        let legacy = legacy_tools
            .get(&spec.name)
            .unwrap_or_else(|| panic!("unexpected tool {}", spec.name));
        assert_eq!(spec.description, legacy["description"].as_str().unwrap());
        assert_eq!(spec.parameters, legacy["parameters"]);
    }

    // Verify exact group assignments.
    let group_of: HashMap<String, String> = active_specs
        .iter()
        .map(|s| (s.name.clone(), s.group.clone()))
        .collect();
    let expected_groups: HashSet<(&str, &str)> = [
        ("list_workers", GROUP_WORKERS_READ),
        ("list_projects", GROUP_WORKERS_READ),
        ("list_models", GROUP_WORKERS_READ),
        ("read_worker_context", GROUP_WORKERS_READ),
        ("get_worker_diff", GROUP_WORKERS_READ),
        ("dispatch_to_worker", GROUP_WORKERS_CONTROL),
        ("answer_worker_question", GROUP_WORKERS_CONTROL),
        ("switch_focus", GROUP_WORKERS_CONTROL),
        ("control_worker_cli", GROUP_WORKERS_CONTROL),
        ("create_worker", GROUP_WORKERS_LIFECYCLE),
        ("cancel_worker", GROUP_WORKERS_LIFECYCLE),
        ("archive_worker", GROUP_WORKERS_LIFECYCLE),
        ("drain_attention_queue", GROUP_ATTENTION),
    ]
    .into_iter()
    .collect();
    for (name, grp) in expected_groups {
        assert_eq!(group_of.get(name).map(String::as_str), Some(grp), "{name}");
    }

    // 1. list_projects
    let r = registry
        .execute("list_projects", json!({}), ToolContext::default())
        .await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["projects"][0]["name"], "alpha");

    // 2. list_models (filtered by provider)
    let r = registry
        .execute(
            "list_models",
            json!({ "query": "claude", "provider": "omp" }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(r["ok"], true, "{r}");
    let models = r["models"].as_array().unwrap();
    assert!(models.iter().any(|m| m == "anthropic/claude-sonnet-live"));
    assert!(
        models
            .iter()
            .all(|m| m.as_str().is_some_and(|s| s.contains('/')))
    );

    // 3. create_worker
    let r = registry
        .execute(
            "create_worker",
            json!({
                "project": "alpha",
                "name": "worker-alpha",
                "provider": "omp",
                "model": "anthropic/claude-sonnet-5-5",
                "prompt": "Fix login bug",
                "useWorktree": false,
                "focus": true
            }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(r["ok"], true, "{r}");
    let worker_id = r["worker"]["id"].as_str().unwrap().to_string();

    // 4. list_workers
    let r = registry
        .execute(
            "list_workers",
            json!({ "includeArchived": false }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["focusedWorkerId"], worker_id);
    assert_eq!(r["workers"].as_array().unwrap().len(), 1);

    // 5. dispatch_to_worker
    let r = registry
        .execute(
            "dispatch_to_worker",
            json!({
                "worker": "worker-alpha",
                "message": "Run cargo test",
                "mode": "steer"
            }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["mode"], "steer");

    // 6. read_worker_context
    let r = registry
        .execute(
            "read_worker_context",
            json!({ "worker": worker_id, "limit": 10 }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["kind"], "screen_text");
    assert_eq!(r["text"], "recent screen text");

    // 7. get_worker_diff
    let r = registry
        .execute(
            "get_worker_diff",
            json!({ "worker": "worker-alpha" }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(r["ok"], true, "{r}");
    assert!(r["diff"].as_str().unwrap().contains("demo updated"));

    // 8. control_worker_cli
    let r = registry
        .execute(
            "control_worker_cli",
            json!({
                "worker": "worker-alpha",
                "action": "set_model",
                "value": "anthropic/claude-opus-5-5"
            }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["worker"]["model"], "anthropic/claude-opus-5-5");

    // 9. answer_worker_question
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

    let r = registry
        .execute(
            "answer_worker_question",
            json!({
                "worker": "worker-alpha",
                "answer": "Yes",
                "approve": true
            }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(r["ok"], true, "{r}");

    // 10. switch_focus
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
    let r = registry
        .execute(
            "switch_focus",
            json!({ "worker": "beta" }),
            ToolContext::default(),
        )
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
    let r = registry
        .execute("drain_attention_queue", json!({}), ToolContext::default())
        .await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["decision"]["kind"], "auto_focus");
    assert!(
        r["prompt"]
            .as_str()
            .unwrap()
            .contains("[TURN_BOUNDARY:AUTO_FOCUS]")
    );

    // 12. cancel_worker
    let r = registry
        .execute(
            "cancel_worker",
            json!({ "worker": "worker-alpha" }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(r["ok"], true, "{r}");

    // 13. archive_worker
    let r = registry
        .execute(
            "archive_worker",
            json!({ "worker": "worker-alpha", "force": false }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["worker"]["status"], "archived");

    // Domain error returns structured { ok: false, error }.
    let err = registry
        .execute(
            "switch_focus",
            json!({ "worker": "does-not-exist" }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(err["ok"], false);
    assert!(err["error"].as_str().is_some_and(|s| !s.is_empty()));

    // Disabling workers.control rejects dispatch_to_worker while workers.read still works.
    registry
        .set_group_enabled(GROUP_WORKERS_CONTROL, false)
        .unwrap();
    let rejected = registry
        .execute(
            "dispatch_to_worker",
            json!({ "message": "hi" }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(rejected["ok"], false);
    assert_eq!(rejected["code"], "tool_disabled");

    let still_ok = registry
        .execute("list_workers", json!({}), ToolContext::default())
        .await;
    assert_eq!(still_ok["ok"], true);
}
