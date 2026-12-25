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
    AnswerDeliveryMethod, AnswerQuestionResult, CliControlAction, SkillEntry, SkillKind,
    SkillSource, SpawnWorkerRequest, SpawnedWorkerHandle, TransportError, WorkerBackend,
    WorkerContext, WorkerLivenessReport,
};
use hypersession_tools::{
    ToolContext, builtin_tool_registry, GROUP_ATTENTION, GROUP_WORKERS_CONTROL,
    GROUP_WORKERS_LIFECYCLE, GROUP_WORKERS_READ,
};
use serde_json::json;

#[derive(Default)]
struct FakeWorkerBackend {
    models: Mutex<Vec<String>>,
    skills: Mutex<Vec<SkillEntry>>,
    screen_text: Mutex<String>,
    transcript: Mutex<Option<(std::path::PathBuf, Vec<hypersession_terminal::TranscriptEntry>)>>,
    next_spawn_pid: Mutex<u32>,
    dispatches: Mutex<Vec<(String, String, DispatchMode)>>,
    slash_dispatches: Mutex<Vec<(String, String, DispatchMode)>>,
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

    async fn list_skills(&self, _worker: &Worker) -> Result<Vec<SkillEntry>, TransportError> {
        Ok(self.skills.lock().unwrap().clone())
    }

    async fn dispatch_slash_command(
        &self,
        worker: &Worker,
        command_text: &str,
        mode: DispatchMode,
    ) -> Result<(), TransportError> {
        self.slash_dispatches
            .lock()
            .unwrap()
            .push((worker.id.clone(), command_text.to_string(), mode));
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
        if let Some((path, entries)) = self.transcript.lock().unwrap().clone() {
            return Ok(WorkerContext::Transcript { path, entries });
        }
        Ok(WorkerContext::ScreenText {
            text: self.screen_text.lock().unwrap().clone(),
        })
    }

    async fn present_worker(&self, worker: &Worker) -> Result<(), TransportError> {
        self.presented.lock().unwrap().push(worker.id.clone());
        Ok(())
    }

    async fn close_worker(&self, _worker: &Worker) -> Result<(), TransportError> {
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
async fn all_14_builtin_tools_match_schemas_groups_and_execute_against_daemon_runtime() {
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

    // Verify all 13 built-in tool specs are active with valid descriptions and schemas.
    let active_specs = registry.active_specs();
    assert_eq!(active_specs.len(), 13);
    for spec in &active_specs {
        assert!(!spec.description.is_empty(), "empty description for {}", spec.name);
        assert_eq!(spec.parameters["type"], "object", "non-object schema for {}", spec.name);
    }

    // Verify exact group assignments.
    let spec_by_name: HashMap<String, _> = active_specs
        .iter()
        .map(|s| (s.name.clone(), s))
        .collect();
    let dispatch_spec = spec_by_name["dispatch_to_worker"];
    assert!(dispatch_spec.description.contains("focused Worker"));
    assert!(
        !dispatch_spec
            .description
            .to_lowercase()
            .contains("read-only")
    );
    assert!(
        !dispatch_spec
            .description
            .to_lowercase()
            .contains("head-start")
    );
    let dispatch_msg_desc = dispatch_spec.parameters["properties"]["message"]["description"]
        .as_str()
        .unwrap();
    assert!(dispatch_msg_desc.contains("do NOT over-summarize"));
    assert!(!dispatch_msg_desc.to_lowercase().contains("read-only"));
    assert!(
        dispatch_spec.parameters["properties"]["mode"]["description"]
            .as_str()
            .unwrap()
            .contains("delivers mid-turn to agy")
    );
    let create_spec = spec_by_name["create_worker"];
    assert!(
        create_spec
            .description
            .contains("never ask for a model or task first")
    );
    assert!(
        create_spec
            .description
            .contains("omitting prompt for an idle Worker")
    );
    assert!(
        !create_spec
            .description
            .to_lowercase()
            .contains("read-only")
    );
    assert!(
        !create_spec
            .description
            .to_lowercase()
            .contains("head-start")
    );
    let create_prompt_desc = create_spec.parameters["properties"]["prompt"]["description"]
        .as_str()
        .unwrap();
    assert!(create_prompt_desc.contains("do NOT over-summarize"));
    assert!(create_prompt_desc.contains("Omit by default"));
    assert!(!create_prompt_desc.to_lowercase().contains("read-only"));
    let call_skill_spec = spec_by_name["call_skill"];
    assert!(call_skill_spec.description.contains("focused Worker"));
    assert!(
        call_skill_spec
            .description
            .contains("faithfully preserved prompt")
    );
    assert!(
        !call_skill_spec
            .description
            .to_lowercase()
            .contains("read-only")
    );
    assert!(
        call_skill_spec.parameters["properties"]["prompt"]["description"]
            .as_str()
            .unwrap()
            .contains("do NOT over-summarize")
    );
    assert_eq!(
        dispatch_spec.parameters["properties"]["option"]["type"],
        "integer"
    );

    let group_of: HashMap<String, String> = active_specs
        .iter()
        .map(|s| (s.name.clone(), s.group.clone()))
        .collect();
    let expected_groups: HashSet<(&str, &str)> = [
        ("list_workers", GROUP_WORKERS_READ),
        ("list_projects", GROUP_WORKERS_READ),
        ("list_models", GROUP_WORKERS_READ),
        ("read_worker_context", GROUP_WORKERS_READ),
        ("dispatch_to_worker", GROUP_WORKERS_CONTROL),
        ("call_skill", GROUP_WORKERS_CONTROL),
        ("switch_focus", GROUP_WORKERS_CONTROL),
        ("control_worker_cli", GROUP_WORKERS_CONTROL),
        ("create_worker", GROUP_WORKERS_LIFECYCLE),
        ("cancel_worker", GROUP_WORKERS_LIFECYCLE),
        ("archive_worker", GROUP_WORKERS_LIFECYCLE),
        ("reset_worker_branch", GROUP_WORKERS_LIFECYCLE),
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

    // 9. dispatch_to_worker answering a NeedsInput pending_question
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
        raw_html: Some("<p>secret</p>".into()),
        created_at: "2026-12-24T00:00:00Z".into(),
    });
    store.upsert_worker(&w).unwrap();

    let listed = registry
        .execute("list_workers", json!({}), ToolContext::default())
        .await;
    let listed_w = listed["workers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["id"] == worker_id)
        .unwrap();
    let pq = &listed_w["pending_question"];
    assert_eq!(pq["question"], "Proceed?");
    assert_eq!(pq["options"], json!(["1. Yes", "2. No"]));
    assert!(pq.get("raw_html").is_none());
    assert!(pq.get("request_id").is_none());
    assert!(pq.get("created_at").is_none());

    let r = registry
        .execute(
            "dispatch_to_worker",
            json!({
                "worker": "worker-alpha",
                "message": "Yes",
                "option": 1
            }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["delivery"]["delivery_method"], "option_keypress");
    assert_eq!(r["worker"]["status"], "running");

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
    assert_eq!(r["decision"]["kind"], "confirm_next");
    assert!(
        r["prompt"]
            .as_str()
            .unwrap()
            .contains("[TURN_BOUNDARY:CONFIRM_NEXT]")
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

    let backend = Arc::new(FakeWorkerBackend::with_defaults());
    let runtime = Arc::new(DaemonRuntime::with_backend(&cfg, store.clone(), backend));
    let registry = builtin_tool_registry(runtime);

    // First spawn omits name, provider, model, and baseBranch.
    let r1 = registry
        .execute(
            "create_worker",
            json!({ "project": "alpha", "focus": false }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(r1["ok"], true, "{r1}");
    assert_eq!(r1["baseBranch"], "main");
    assert_eq!(r1["worker"]["name"], "Milou");
    assert_eq!(r1["worker"]["cli"], "agy");
    assert_eq!(r1["worker"]["model"], "gemini-4-neon-high");
    assert_eq!(r1["worker"]["branch_name"], "worker/milou");

    // Mutate SQLite defaults live; next tool call picks up omp + claude-opus-5-5 immediately.
    cfg.default_worker_cli = WorkerCli::Omp;
    cfg.default_worker_model = Some("anthropic/claude-opus-5-5".into());
    store.save_settings(&cfg).unwrap();

    let r2 = registry
        .execute(
            "create_worker",
            json!({ "project": "alpha", "focus": false }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(r2["ok"], true, "{r2}");
    assert_eq!(r2["baseBranch"], "main");
    assert_eq!(r2["worker"]["name"], "Paf");
    assert_eq!(r2["worker"]["cli"], "omp");
    assert_eq!(r2["worker"]["model"], "anthropic/claude-opus-5-5");
    assert_eq!(r2["worker"]["branch_name"], "worker/paf");
}

#[tokio::test]
async fn reset_worker_branch_tool_handles_clean_dirty_and_force_and_dispatches_clear() {
    let dir = tempfile::tempdir().unwrap();
    let projects_root = dir.path().join("projects");
    let repo = projects_root.join("alpha");
    init_git_repo(&repo);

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
    };
    run(&repo, &["checkout", "-b", "feat/new-base"]);
    std::fs::write(repo.join("new-base.txt"), "hello\n").unwrap();
    run(&repo, &["add", "."]);
    run(&repo, &["commit", "-m", "new base commit"]);
    run(&repo, &["checkout", "main"]);

    let db = dir.path().join("hs.db");
    let sock = dir.path().join("hs.sock");
    let mut cfg = AppConfig::defaults(db.clone(), sock);
    cfg.project_roots = vec![projects_root];

    let store = Arc::new(Store::open(&db).unwrap());
    let backend = Arc::new(FakeWorkerBackend::with_defaults());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));
    let registry = builtin_tool_registry(runtime);

    let spawned = registry
        .execute(
            "create_worker",
            json!({ "project": "alpha", "useWorktree": true, "focus": true }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(spawned["ok"], true, "{spawned}");
    let worker_id = spawned["worker"]["id"].as_str().unwrap().to_string();
    assert!(spawned["worker"].get("worktree_path").is_none());
    assert!(spawned["worker"].get("repo_path").is_none());
    let wt_path = store
        .get_worker(&worker_id)
        .unwrap()
        .unwrap()
        .worktree_path
        .unwrap_or_else(|| repo.clone());

    // Clean reset succeeds and dispatches /clear.
    let reset = registry
        .execute(
            "reset_worker_branch",
            json!({
                "worker": worker_id,
                "baseBranch": "feat/new-base",
                "branchName": "worker/restarted"
            }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(reset["ok"], true, "{reset}");
    assert_eq!(reset["worker"]["branch_name"], "worker/restarted");
    assert!(wt_path.join("new-base.txt").exists());
    assert!(
        backend
            .controls
            .lock()
            .unwrap()
            .iter()
            .any(|(id, act)| id == &worker_id && matches!(act, CliControlAction::Clear))
    );

    // Dirty reset refused without force.
    std::fs::write(wt_path.join("dirty.txt"), "wip\n").unwrap();
    let refused = registry
        .execute(
            "reset_worker_branch",
            json!({ "worker": worker_id, "baseBranch": "main" }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(refused["ok"], false, "{refused}");

    // Force reset succeeds on dirty worktree.
    let forced = registry
        .execute(
            "reset_worker_branch",
            json!({ "worker": worker_id, "baseBranch": "main", "force": true }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(forced["ok"], true, "{forced}");
}

#[tokio::test]
async fn call_skill_tool_handles_dispatch_ambiguity_and_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    init_git_repo(&repo);

    let db = dir.path().join("hs.db");
    let sock = dir.path().join("hs.sock");
    let cfg = AppConfig::defaults(db.clone(), sock);
    let store = Arc::new(Store::open(&db).unwrap());
    let backend = Arc::new(FakeWorkerBackend::with_defaults());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));
    let registry = builtin_tool_registry(runtime);

    store
        .upsert_worker(&Worker {
            id: "w-agy".into(),
            cli: WorkerCli::Agy,
            name: "AgyWorker".into(),
            adopted: true,
            pid: 8001,
            proc_start_time: Some(1),
            kitty_socket: Some("unix:/tmp/k".into()),
            kitty_window_id: Some(1),
            session_id: None,
            transcript_path: None,
            repo_path: repo.clone(),
            worktree_path: None,
            branch_name: None,
            model: None,
            status: WorkerStatus::Idle,
            last_summary: None,
            needs_from_user: None,
            pending_question: None,
            last_turn_source: None,
            last_cursor: None,
            created_at: "2026-12-24T00:00:00Z".into(),
            updated_at: "2026-12-24T00:00:00Z".into(),
        })
        .unwrap();
    store.set_focus(Some("w-agy")).unwrap();

    *backend.skills.lock().unwrap() = vec![
        SkillEntry {
            name: "grill-me".into(),
            slash_command: "/grill-me".into(),
            kind: SkillKind::Skill,
            source: SkillSource::Global,
            path: repo.join("SKILL.md"),
        },
        SkillEntry {
            name: "grilling".into(),
            slash_command: "/grilling".into(),
            kind: SkillKind::Skill,
            source: SkillSource::Global,
            path: repo.join("grilling/SKILL.md"),
        },
        SkillEntry {
            name: "mergeit".into(),
            slash_command: "/mergeit".into(),
            kind: SkillKind::Command,
            source: SkillSource::Global,
            path: repo.join("mergeit.md"),
        },
    ];

    // Exact match with prompt dispatches.
    let ok = registry
        .execute(
            "call_skill",
            json!({ "skill": "Grill Me", "prompt": "our new tool", "mode": "queue" }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(ok["ok"], true, "{ok}");
    assert_eq!(ok["status"], "dispatched");
    assert_eq!(ok["slashCommand"], "/grill-me");
    assert_eq!(ok["dispatchedText"], "/grill-me our new tool");
    assert_eq!(backend.slash_dispatches.lock().unwrap().len(), 1);

    // Ambiguous returns ok: false with suggestions (no description field) and does NOT dispatch.
    let amb = registry
        .execute(
            "call_skill",
            json!({ "skill": "grill" }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(amb["ok"], false, "{amb}");
    assert_eq!(amb["status"], "ambiguous");
    let suggestions = amb["suggestions"].as_array().unwrap();
    assert_eq!(suggestions.len(), 2);
    assert!(suggestions[0].get("description").is_none());
    assert_eq!(backend.slash_dispatches.lock().unwrap().len(), 1);

    // Unknown returns ok: false with empty suggestions.
    let missing = registry
        .execute(
            "call_skill",
            json!({ "skill": "totally-missing-xyz" }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(missing["ok"], false, "{missing}");
    assert_eq!(missing["status"], "not_found");
    assert!(missing["suggestions"].as_array().unwrap().is_empty());
}

fn assert_compact_worker(w: &serde_json::Value, label: &str) {
    assert!(w.get("id").is_some(), "{label}: missing id in {w}");
    assert!(w.get("name").is_some(), "{label}: missing name in {w}");
    assert!(w.get("cli").is_some(), "{label}: missing cli in {w}");
    assert!(w.get("status").is_some(), "{label}: missing status in {w}");
    for forbidden in [
        "kitty_socket",
        "transcript_path",
        "repo_path",
        "worktree_path",
        "created_at",
        "updated_at",
        "pid",
        "proc_start_time",
        "kitty_window_id",
        "session_id",
        "adopted",
        "last_turn_source",
        "last_cursor",
        "pending_question",
    ] {
        assert!(
            w.get(forbidden).is_none(),
            "{label}: unexpected internal field '{forbidden}' in {w}"
        );
    }
}

#[tokio::test]
async fn worker_tools_return_compact_worker_json_including_call_skill() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    init_git_repo(&repo);
    let projects_root = dir.path().join("projects");
    let proj_repo = projects_root.join("beta");
    init_git_repo(&proj_repo);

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
    *backend.skills.lock().unwrap() = vec![SkillEntry {
        name: "review".into(),
        slash_command: "/review".into(),
        kind: SkillKind::Skill,
        source: SkillSource::Global,
        path: repo.join("review.md"),
    }];
    let runtime = Arc::new(DaemonRuntime::with_backend(&cfg, store.clone(), backend));
    let registry = builtin_tool_registry(runtime);

    store
        .upsert_worker(&Worker {
            id: "w-compact".into(),
            cli: WorkerCli::Omp,
            name: "Compact".into(),
            adopted: false,
            pid: 7001,
            proc_start_time: Some(42),
            kitty_socket: Some("unix:/tmp/kitty-secret".into()),
            kitty_window_id: Some(7),
            session_id: Some("sess-1".into()),
            transcript_path: Some("/tmp/secret-transcript.jsonl".into()),
            repo_path: repo.clone(),
            worktree_path: Some(dir.path().join("wt")),
            branch_name: Some("worker/compact".into()),
            model: Some("anthropic/claude-sonnet-5-5".into()),
            status: WorkerStatus::Running,
            last_summary: Some("Working".into()),
            needs_from_user: Some("".into()), // empty must be omitted
            pending_question: Some(PendingQuestion {
                request_id: "q1".into(),
                question: "Continue?".into(),
                options: vec![QuestionOption {
                    id: "opt-1".into(),
                    label: "Yes".into(),
                    description: None,
                    selected: false,
                }],
                multi_select: false,
                raw_html: None,
                created_at: "2026-12-24T00:00:00Z".into(),
            }),
            last_turn_source: None,
            last_cursor: None,
            created_at: "2026-12-24T00:00:00Z".into(),
            updated_at: "2026-12-24T00:00:00Z".into(),
        })
        .unwrap();
    store.set_focus(Some("w-compact")).unwrap();

    // list_workers
    let list = registry
        .execute("list_workers", json!({}), ToolContext::default())
        .await;
    assert_eq!(list["ok"], true, "{list}");
    let w = &list["workers"][0];
    assert_compact_worker(w, "list_workers");
    assert_eq!(w["branch_name"], "worker/compact");
    assert_eq!(w["model"], "anthropic/claude-sonnet-5-5");
    assert_eq!(w["last_summary"], "Working");
    assert!(w.get("needs_from_user").is_none(), "empty needs_from_user must be omitted");

    // dispatch_to_worker
    let dispatch = registry
        .execute(
            "dispatch_to_worker",
            json!({ "worker": "w-compact", "message": "hello" }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(dispatch["ok"], true, "{dispatch}");
    assert_compact_worker(&dispatch["worker"], "dispatch_to_worker");

    // call_skill
    let skill = registry
        .execute(
            "call_skill",
            json!({ "worker": "w-compact", "skill": "review" }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(skill["ok"], true, "{skill}");
    assert_eq!(skill["status"], "dispatched");
    assert_compact_worker(&skill["worker"], "call_skill");

    // dispatch_to_worker (when worker is NeedsInput with pending_question)
    {
        let mut w = store.get_worker("w-compact").unwrap().unwrap();
        w.status = WorkerStatus::NeedsInput;
        store.upsert_worker(&w).unwrap();
    }
    let answer = registry
        .execute(
            "dispatch_to_worker",
            json!({ "worker": "w-compact", "message": "Yes", "option": 1 }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(answer["ok"], true, "{answer}");
    assert_compact_worker(&answer["worker"], "dispatch_to_worker (needs_input)");

    // switch_focus
    let focus = registry
        .execute(
            "switch_focus",
            json!({ "worker": "w-compact" }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(focus["ok"], true, "{focus}");
    assert_compact_worker(&focus["worker"], "switch_focus");

    // control_worker_cli
    let ctrl = registry
        .execute(
            "control_worker_cli",
            json!({ "worker": "w-compact", "action": "compact" }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(ctrl["ok"], true, "{ctrl}");
    assert_compact_worker(&ctrl["worker"], "control_worker_cli");

    // create_worker
    let created = registry
        .execute(
            "create_worker",
            json!({ "project": "beta", "useWorktree": true, "focus": false }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(created["ok"], true, "{created}");
    assert_compact_worker(&created["worker"], "create_worker");
    let created_id = created["worker"]["id"].as_str().unwrap().to_string();

    // cancel_worker
    let cancelled = registry
        .execute(
            "cancel_worker",
            json!({ "worker": &created_id }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(cancelled["ok"], true, "{cancelled}");
    assert_compact_worker(&cancelled["worker"], "cancel_worker");

    // reset_worker_branch
    let reset = registry
        .execute(
            "reset_worker_branch",
            json!({ "worker": &created_id, "baseBranch": "main" }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(reset["ok"], true, "{reset}");
    assert_compact_worker(&reset["worker"], "reset_worker_branch");

    // archive_worker
    let archived = registry
        .execute(
            "archive_worker",
            json!({ "worker": &created_id }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(archived["ok"], true, "{archived}");
    assert_compact_worker(&archived["worker"], "archive_worker");
}

#[tokio::test]
async fn read_worker_context_enforces_budgets_and_omits_transcript_path() {
    use hypersession_terminal::{TranscriptEntry, TranscriptRole};

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("hs.db");
    let sock = dir.path().join("hs.sock");
    let cfg = AppConfig::defaults(db.clone(), sock);
    let store = Arc::new(Store::open(&db).unwrap());
    let backend = Arc::new(FakeWorkerBackend::with_defaults());
    *backend.screen_text.lock().unwrap() = "x".repeat(6_000);
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));
    let registry = builtin_tool_registry(runtime);

    store
        .upsert_worker(&Worker {
            id: "w-ctx".into(),
            cli: WorkerCli::Omp,
            name: "CtxWorker".into(),
            adopted: false,
            pid: 7002,
            proc_start_time: Some(42),
            kitty_socket: Some("unix:/tmp/kitty-secret".into()),
            kitty_window_id: Some(8),
            session_id: Some("sess-2".into()),
            transcript_path: Some("/tmp/secret-transcript.jsonl".into()),
            repo_path: dir.path().to_path_buf(),
            worktree_path: None,
            branch_name: Some("worker/ctx".into()),
            model: None,
            status: WorkerStatus::Running,
            last_summary: None,
            needs_from_user: None,
            pending_question: None,
            last_turn_source: None,
            last_cursor: None,
            created_at: "2026-12-24T00:00:00Z".into(),
            updated_at: "2026-12-24T00:00:00Z".into(),
        })
        .unwrap();

    // Oversized ScreenText is tail-truncated with truncated: true.
    let screen = registry
        .execute(
            "read_worker_context",
            json!({ "worker": "w-ctx", "limit": 10 }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(screen["ok"], true, "{screen}");
    assert_eq!(screen["kind"], "screen_text");
    assert_eq!(screen["truncated"], true);
    let text = screen["text"].as_str().unwrap();
    assert!(text.starts_with("… [truncated]\n"));
    assert!(
        text.chars().count() <= 4_000,
        "screen text exceeded 4,000 chars: {}",
        text.chars().count()
    );

    // Oversized Transcript omits path, caps per-entry at 600 chars, keeps newest within 4,000 total.
    let entries: Vec<TranscriptEntry> = (0..10)
        .map(|i| TranscriptEntry {
            role: if i % 2 == 0 {
                TranscriptRole::User
            } else {
                TranscriptRole::Assistant
            },
            text: format!("entry-{i:02} {}", "a".repeat(800)),
            tool_name: None,
            timestamp: Some("2026-12-24T00:00:00Z".into()),
            question: None,
        })
        .collect();
    *backend.transcript.lock().unwrap() =
        Some((dir.path().join("secret.jsonl"), entries));

    let tx = registry
        .execute(
            "read_worker_context",
            json!({ "worker": "w-ctx", "limit": 10 }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(tx["ok"], true, "{tx}");
    assert_eq!(tx["kind"], "transcript");
    assert!(tx.get("path").is_none(), "transcript path must be omitted: {tx}");
    assert_eq!(tx["truncated"], true);
    let returned = tx["entries"].as_array().unwrap();
    assert!(returned.len() < 10, "expected global budget trimming");
    let mut total_chars = 0usize;
    for entry in returned {
        let len = entry["text"].as_str().unwrap().chars().count();
        assert!(len <= 600, "entry exceeded 600 chars: {len}");
        total_chars += len;
    }
    assert!(total_chars <= 4_000, "total exceeded 4,000 chars: {total_chars}");
    // Newest entry must be preserved.
    assert!(
        returned
            .last()
            .unwrap()["text"]
            .as_str()
            .unwrap()
            .starts_with("entry-09 ")
    );
}
