use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

use hypersession_core::{
    AppConfig, DispatchMode, PendingQuestion, PromptRefinementMode, QuestionOption, Store, Agent,
    AgentCli, AgentStatus,
};
use hypersession_daemon::DaemonRuntime;
use hypersession_terminal::{
    AnswerDeliveryMethod, AnswerQuestionResult, CliControlAction, RestoreAgentRequest, SkillEntry,
    SkillKind, SkillSource, SpawnAgentRequest, SpawnedAgentHandle, TransportError, AgentBackend,
    AgentContext, AgentLivenessReport,
};
use hypersession_tools::{
    ToolContext, ToolTranscriptPolicy, builtin_tool_registry, GROUP_ATTENTION, GROUP_AGENTS_CONTROL,
    GROUP_AGENTS_LIFECYCLE, GROUP_AGENTS_READ,
};
use serde_json::json;

#[derive(Default)]
struct FakeAgentBackend {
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
    restores: Mutex<Vec<RestoreAgentRequest>>,
}

impl FakeAgentBackend {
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
impl AgentBackend for FakeAgentBackend {
    async fn discover_for_reconcile(
        &self,
        _existing: &[Agent],
    ) -> Result<AgentLivenessReport, TransportError> {
        Ok(AgentLivenessReport {
            discovered: vec![],
            dead_agent_ids: vec![],
            cleanly_exited_agent_ids: vec![],
        })
    }

    async fn spawn_agent(
        &self,
        _request: &SpawnAgentRequest,
    ) -> Result<SpawnedAgentHandle, TransportError> {
        let mut next = self.next_spawn_pid.lock().unwrap();
        let pid = *next;
        *next += 1;
        Ok(SpawnedAgentHandle {
            pid,
            proc_start_time: Some(100),
            kitty_socket: Some("unix:/tmp/fake-kitty".into()),
            kitty_window_id: Some((pid - 5000) as u64),
            session_id: None,
            transcript_path: None,
        })
    }

    async fn restore_agent(
        &self,
        request: &RestoreAgentRequest,
    ) -> Result<SpawnedAgentHandle, TransportError> {
        self.restores.lock().unwrap().push(request.clone());
        let mut next = self.next_spawn_pid.lock().unwrap();
        let pid = *next;
        *next += 1;
        Ok(SpawnedAgentHandle {
            pid,
            proc_start_time: Some(200),
            kitty_socket: Some("unix:/tmp/fake-kitty".into()),
            kitty_window_id: Some((pid - 5000) as u64),
            session_id: request.session_id.clone(),
            transcript_path: None,
        })
    }

    async fn dispatch(
        &self,
        agent: &Agent,
        message: &str,
        mode: DispatchMode,
    ) -> Result<(), TransportError> {
        self.dispatches
            .lock()
            .unwrap()
            .push((agent.id.clone(), message.to_string(), mode));
        Ok(())
    }

    async fn list_skills(&self, _agent: &Agent) -> Result<Vec<SkillEntry>, TransportError> {
        Ok(self.skills.lock().unwrap().clone())
    }

    async fn dispatch_slash_command(
        &self,
        agent: &Agent,
        command_text: &str,
        mode: DispatchMode,
    ) -> Result<(), TransportError> {
        self.slash_dispatches
            .lock()
            .unwrap()
            .push((agent.id.clone(), command_text.to_string(), mode));
        Ok(())
    }

    async fn answer_question(
        &self,
        agent: &Agent,
        question: &PendingQuestion,
        answer: &str,
    ) -> Result<AnswerQuestionResult, TransportError> {
        self.answers.lock().unwrap().push((
            agent.id.clone(),
            question.request_id.clone(),
            answer.to_string(),
        ));
        Ok(AnswerQuestionResult {
            matched_option: hypersession_terminal::match_question_option(question, answer),
            matched_options: Vec::new(),
            used_other: false,
            used_fallback: false,
            delivery_method: AnswerDeliveryMethod::OptionKeypress,
            answered_count: 1,
            remaining_count: question.remaining_count().saturating_sub(1),
            confirmed_submit: false,
        })
    }

    async fn cancel(&self, agent: &Agent) -> Result<(), TransportError> {
        self.cancels.lock().unwrap().push(agent.id.clone());
        Ok(())
    }

    async fn control(
        &self,
        agent: &Agent,
        action: &CliControlAction,
    ) -> Result<(), TransportError> {
        self.controls
            .lock()
            .unwrap()
            .push((agent.id.clone(), action.clone()));
        Ok(())
    }

    async fn list_models(&self, _agents: &[Agent]) -> Result<Vec<String>, TransportError> {
        Ok(self.models.lock().unwrap().clone())
    }

    async fn read_context(
        &self,
        _agent: &Agent,
        _max_turns: usize,
    ) -> Result<AgentContext, TransportError> {
        if let Some((path, entries)) = self.transcript.lock().unwrap().clone() {
            return Ok(AgentContext::Transcript { path, entries });
        }
        Ok(AgentContext::ScreenText {
            text: self.screen_text.lock().unwrap().clone(),
        })
    }

    async fn present_agent(&self, agent: &Agent) -> Result<(), TransportError> {
        self.presented.lock().unwrap().push(agent.id.clone());
        Ok(())
    }

    async fn close_agent(&self, _agent: &Agent) -> Result<(), TransportError> {
        Ok(())
    }

    async fn is_agent_focused(&self, _agent: &Agent) -> Option<bool> {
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
    let backend = Arc::new(FakeAgentBackend::with_defaults());
    let runtime = Arc::new(DaemonRuntime::with_backend(&cfg, store.clone(), backend.clone()));
    let registry = builtin_tool_registry(runtime.clone());

    // Verify all 14 built-in tool specs are active with valid descriptions and schemas.
    let active_specs = registry.active_specs();
    assert_eq!(active_specs.len(), 14);
    for spec in &active_specs {
        assert!(!spec.description.is_empty(), "empty description for {}", spec.name);
        assert_eq!(spec.parameters["type"], "object", "non-object schema for {}", spec.name);
    }

    // Verify exact group assignments.
    let spec_by_name: HashMap<String, _> = active_specs
        .iter()
        .map(|s| (s.name.clone(), s))
        .collect();
    let dispatch_spec = spec_by_name["dispatch_to_agent"];
    assert!(dispatch_spec.description.contains("focused Agent"));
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
    let dispatch_mode_desc = dispatch_spec.parameters["properties"]["mode"]["description"]
        .as_str()
        .unwrap();
    assert!(dispatch_mode_desc.contains("delivers mid-turn to agy"));
    assert!(dispatch_mode_desc.contains("until the Agent stops its current turn on both omp and agy"));
    let create_spec = spec_by_name["create_agent"];
    assert!(
        create_spec
            .description
            .contains("never ask for a model or task first")
    );
    assert!(
        create_spec
            .description
            .contains("omitting prompt for an idle Agent")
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
    assert!(call_skill_spec.description.contains("focused Agent"));
    assert!(
        call_skill_spec
            .description
            .contains("faithfully preserved prompt")
    );
    let call_skill_mode_desc = call_skill_spec.parameters["properties"]["mode"]["description"]
        .as_str()
        .unwrap();
    assert!(call_skill_mode_desc.contains("delivers mid-turn without cancelling on both omp and agy"));
    assert!(call_skill_mode_desc.contains("until the Agent stops its current turn on both omp and agy"));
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
        ("list_agents", GROUP_AGENTS_READ),
        ("list_projects", GROUP_AGENTS_READ),
        ("list_models", GROUP_AGENTS_READ),
        ("read_agent_context", GROUP_AGENTS_READ),
        ("dispatch_to_agent", GROUP_AGENTS_CONTROL),
        ("call_skill", GROUP_AGENTS_CONTROL),
        ("switch_focus", GROUP_AGENTS_CONTROL),
        ("control_agent_cli", GROUP_AGENTS_CONTROL),
        ("create_agent", GROUP_AGENTS_LIFECYCLE),
        ("cancel_agent", GROUP_AGENTS_LIFECYCLE),
        ("archive_agent", GROUP_AGENTS_LIFECYCLE),
        ("reset_agent_branch", GROUP_AGENTS_LIFECYCLE),
        ("drain_attention_queue", GROUP_ATTENTION),
    ]
    .into_iter()
    .collect();
    for (name, grp) in expected_groups {
        assert_eq!(group_of.get(name).map(String::as_str), Some(grp), "{name}");
    }

    // 1. list_projects (schema description discourages calling it before create_agent)
    let list_projects_spec = active_specs
        .iter()
        .find(|s| s.name == "list_projects")
        .expect("list_projects spec");
    assert!(
        list_projects_spec
            .description
            .contains("Do NOT call this before create_agent"),
        "unexpected list_projects description: {}",
        list_projects_spec.description
    );
    assert!(
        list_projects_spec
            .description
            .contains("after create_agent fails"),
        "unexpected list_projects description: {}",
        list_projects_spec.description
    );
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

    // 3. create_agent
    let r = registry
        .execute(
            "create_agent",
            json!({
                "project": "alpha",
                "name": "agent-alpha",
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
    let agent_id = r["agent"]["id"].as_str().unwrap().to_string();

    // 4. list_agents
    let r = registry
        .execute(
            "list_agents",
            json!({ "includeArchived": false }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["focusedAgentId"], agent_id);
    assert_eq!(r["agents"].as_array().unwrap().len(), 1);

    // 5. dispatch_to_agent defaults to steer and honors explicit queue.
    let r = registry
        .execute(
            "dispatch_to_agent",
            json!({
                "agent": "agent-alpha",
                "message": "Run cargo test"
            }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["mode"], "steer");
    assert_eq!(
        backend.dispatches.lock().unwrap().last().unwrap().2,
        DispatchMode::Steer
    );

    let r = registry
        .execute(
            "dispatch_to_agent",
            json!({
                "agent": "agent-alpha",
                "message": "After current turn",
                "mode": "queue"
            }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["mode"], "queue");
    assert_eq!(
        backend.dispatches.lock().unwrap().last().unwrap().2,
        DispatchMode::Queue
    );

    // 6. read_agent_context
    let r = registry
        .execute(
            "read_agent_context",
            json!({ "agent": agent_id, "limit": 10 }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["kind"], "screen_text");
    assert_eq!(r["text"], "recent screen text");

    // 8. control_agent_cli
    let r = registry
        .execute(
            "control_agent_cli",
            json!({
                "agent": "agent-alpha",
                "action": "set_model",
                "value": "anthropic/claude-opus-5-5"
            }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["agent"]["model"], "anthropic/claude-opus-5-5");

    // 9. dispatch_to_agent answering a NeedsInput pending_question
    let mut w = store.get_agent(&agent_id).unwrap().unwrap();
    w.status = AgentStatus::NeedsInput;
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
        questions: Vec::new(),
        current_index: 0,
        answered: Vec::new(),
        raw_html: Some("<p>secret</p>".into()),
        created_at: "2026-12-24T00:00:00Z".into(),
    });
    store.upsert_agent(&w).unwrap();

    let listed = registry
        .execute("list_agents", json!({}), ToolContext::default())
        .await;
    let listed_w = listed["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["id"] == agent_id)
        .unwrap();
    let pq = &listed_w["pending_question"];
    assert_eq!(pq["question"], "Proceed?");
    assert_eq!(pq["options"], json!(["1. Yes", "2. No"]));
    assert!(pq.get("raw_html").is_none());
    assert!(pq.get("request_id").is_none());
    assert!(pq.get("created_at").is_none());

    let r = registry
        .execute(
            "dispatch_to_agent",
            json!({
                "agent": "agent-alpha",
                "message": "Yes",
                "option": 1
            }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["delivery"]["delivery_method"], "option_keypress");
    assert_eq!(r["agent"]["status"], "running");

    // 10. switch_focus
    store
        .upsert_agent(&Agent {
            id: "w-beta".into(),
            cli: AgentCli::Agy,
            name: "beta".into(),
            adopted: true,
            pid: 6001,
            proc_start_time: Some(100),
            kitty_socket: Some("unix:/tmp/kitty-test".into()),
            kitty_window_id: Some(99),
            session_id: None,
            session_name: None,
            transcript_path: None,
            repo_path: repo.clone(),
            worktree_path: None,
            branch_name: None,
            model: None,
            status: AgentStatus::Completed,
            previous_status: None,
            attention_since: None,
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
            json!({ "agent": "beta" }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(store.get_focus().unwrap().as_deref(), Some("w-beta"));

    // 11. drain_attention_queue
    let mut alpha = store.get_agent(&agent_id).unwrap().unwrap();
    alpha.status = AgentStatus::Completed;
    alpha.last_summary = Some("Alpha finished".into());
    alpha.needs_from_user = Some("Review".into());
    alpha.updated_at = "2026-12-24T00:00:02Z".into();
    store.upsert_agent(&alpha).unwrap();
    let r = registry
        .execute("drain_attention_queue", json!({}), ToolContext::default())
        .await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["decision"]["kind"], "focus_next", "{r}");
    assert_eq!(r["decision"]["candidate"]["agent_id"], agent_id);
    assert_eq!(r["decision"]["candidate"]["agent_name"], "agent-alpha");
    assert_eq!(r["decision"]["candidate"]["reason"], "completed");
    assert_eq!(r["decision"]["candidate"]["summary"], "Alpha finished");
    assert_eq!(r["decision"]["candidate"]["needs_from_user"], "Review");
    assert!(r["decision"]["candidate"]["project_name"].as_str().is_some());
    assert_eq!(store.get_focus().unwrap().as_deref(), Some(agent_id.as_str()));
    assert!(
        r["prompt"]
            .as_str()
            .unwrap()
            .contains("[PULL_FOCUS_NEXT]")
    );

    // 12. cancel_agent
    let r = registry
        .execute(
            "cancel_agent",
            json!({ "agent": "agent-alpha" }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(r["ok"], true, "{r}");

    // 13. archive_agent
    let r = registry
        .execute(
            "archive_agent",
            json!({ "agent": "agent-alpha", "force": false }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["agent"]["status"], "archived");

    // Domain error returns structured { ok: false, error }.
    let err = registry
        .execute(
            "switch_focus",
            json!({ "agent": "does-not-exist" }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(err["ok"], false);
    assert!(err["error"].as_str().is_some_and(|s| !s.is_empty()));

    // Disabling agents.control rejects dispatch_to_agent while agents.read still works.
    registry
        .set_group_enabled(GROUP_AGENTS_CONTROL, false)
        .unwrap();
    let rejected = registry
        .execute(
            "dispatch_to_agent",
            json!({ "message": "hi" }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(rejected["ok"], false);
    assert_eq!(rejected["code"], "tool_disabled");

    let still_ok = registry
        .execute("list_agents", json!({}), ToolContext::default())
        .await;
    assert_eq!(still_ok["ok"], true);
}

#[tokio::test]
async fn create_agent_tool_applies_live_sqlite_defaults_auto_names_and_returns_base_branch() {
    let dir = tempfile::tempdir().unwrap();
    let projects_root = dir.path().join("projects");
    let repo = projects_root.join("alpha");
    init_git_repo(&repo);

    let db = dir.path().join("hs.db");
    let sock = dir.path().join("hs.sock");
    let mut cfg = AppConfig::defaults(db.clone(), sock);
    cfg.project_roots = vec![projects_root.clone()];
    cfg.default_agent_cli = AgentCli::Agy;
    cfg.default_agent_model = Some("gemini-4-neon-high".into());

    let store = Arc::new(Store::open(&db).unwrap());
    store.save_settings(&cfg).unwrap();

    let backend = Arc::new(FakeAgentBackend::with_defaults());
    let runtime = Arc::new(DaemonRuntime::with_backend(&cfg, store.clone(), backend.clone()));
    let registry = builtin_tool_registry(runtime);

    // First spawn omits name, provider, model, and baseBranch.
    let r1 = registry
        .execute(
            "create_agent",
            json!({ "project": "alpha", "focus": false }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(r1["ok"], true, "{r1}");
    assert_eq!(r1["baseBranch"], "main");
    let name1 = r1["agent"]["name"].as_str().unwrap().to_string();
    assert!(
        hypersession_daemon::DEFAULT_AGENT_NAMES.contains(&name1.as_str()),
        "unexpected auto name {name1}"
    );
    assert_eq!(r1["agent"]["cli"], "agy");
    assert_eq!(r1["agent"]["model"], "gemini-4-neon-high");
    assert_eq!(
        r1["agent"]["branch_name"],
        format!("agent/{}", name1.to_lowercase())
    );

    // Mutate SQLite defaults live; next tool call picks up omp + claude-opus-5-5 immediately.
    cfg.default_agent_cli = AgentCli::Omp;
    cfg.default_agent_model = Some("anthropic/claude-opus-5-5".into());
    store.save_settings(&cfg).unwrap();

    let r2 = registry
        .execute(
            "create_agent",
            json!({ "project": "alpha", "focus": false }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(r2["ok"], true, "{r2}");
    assert_eq!(r2["baseBranch"], "main");
    let name2 = r2["agent"]["name"].as_str().unwrap().to_string();
    assert!(
        hypersession_daemon::DEFAULT_AGENT_NAMES.contains(&name2.as_str()),
        "unexpected auto name {name2}"
    );
    assert_ne!(name2.to_lowercase(), name1.to_lowercase());
    assert_eq!(r2["agent"]["cli"], "omp");
    assert_eq!(r2["agent"]["model"], "anthropic/claude-opus-5-5");
    assert_eq!(
        r2["agent"]["branch_name"],
        format!("agent/{}", name2.to_lowercase())
    );
}

#[tokio::test]
async fn reset_agent_branch_tool_handles_clean_dirty_and_force_and_dispatches_clear() {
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
    let backend = Arc::new(FakeAgentBackend::with_defaults());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));
    let registry = builtin_tool_registry(runtime);

    let spawned = registry
        .execute(
            "create_agent",
            json!({ "project": "alpha", "useWorktree": true, "focus": true }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(spawned["ok"], true, "{spawned}");
    let agent_id = spawned["agent"]["id"].as_str().unwrap().to_string();
    assert!(spawned["agent"].get("worktree_path").is_none());
    assert!(spawned["agent"].get("repo_path").is_none());
    let wt_path = store
        .get_agent(&agent_id)
        .unwrap()
        .unwrap()
        .worktree_path
        .unwrap_or_else(|| repo.clone());

    // Clean reset succeeds and dispatches /clear.
    let reset = registry
        .execute(
            "reset_agent_branch",
            json!({
                "agent": agent_id,
                "baseBranch": "feat/new-base",
                "branchName": "agent/restarted"
            }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(reset["ok"], true, "{reset}");
    assert_eq!(reset["agent"]["branch_name"], "agent/restarted");
    assert!(wt_path.join("new-base.txt").exists());
    assert!(
        backend
            .controls
            .lock()
            .unwrap()
            .iter()
            .any(|(id, act)| id == &agent_id && matches!(act, CliControlAction::Clear))
    );

    // Dirty reset refused without force.
    std::fs::write(wt_path.join("dirty.txt"), "wip\n").unwrap();
    let refused = registry
        .execute(
            "reset_agent_branch",
            json!({ "agent": agent_id, "baseBranch": "main" }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(refused["ok"], false, "{refused}");

    // Force reset succeeds on dirty worktree.
    let forced = registry
        .execute(
            "reset_agent_branch",
            json!({ "agent": agent_id, "baseBranch": "main", "force": true }),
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
    let backend = Arc::new(FakeAgentBackend::with_defaults());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));
    let registry = builtin_tool_registry(runtime);

    store
        .upsert_agent(&Agent {
            id: "w-agy".into(),
            cli: AgentCli::Agy,
            name: "AgyAgent".into(),
            adopted: true,
            pid: 8001,
            proc_start_time: Some(1),
            kitty_socket: Some("unix:/tmp/k".into()),
            kitty_window_id: Some(1),
            session_id: None,
            session_name: None,
            transcript_path: None,
            repo_path: repo.clone(),
            worktree_path: None,
            branch_name: None,
            model: None,
            status: AgentStatus::Idle,
            previous_status: None,
            attention_since: None,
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

    // Omitting mode defaults call_skill to steer.
    let ok_default = registry
        .execute(
            "call_skill",
            json!({ "skill": "Grill Me", "prompt": "immediate" }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(ok_default["ok"], true, "{ok_default}");
    assert_eq!(ok_default["mode"], "steer");
    assert_eq!(
        backend.slash_dispatches.lock().unwrap().last().unwrap().2,
        DispatchMode::Steer
    );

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
    assert_eq!(ok["mode"], "queue");
    assert_eq!(backend.slash_dispatches.lock().unwrap().len(), 2);
    assert_eq!(
        backend.slash_dispatches.lock().unwrap().last().unwrap().2,
        DispatchMode::Queue
    );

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
    assert_eq!(backend.slash_dispatches.lock().unwrap().len(), 2);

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

fn assert_compact_agent(w: &serde_json::Value, label: &str) {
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
async fn agent_tools_return_compact_agent_json_including_call_skill() {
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
    let backend = Arc::new(FakeAgentBackend::with_defaults());
    *backend.skills.lock().unwrap() = vec![SkillEntry {
        name: "review".into(),
        slash_command: "/review".into(),
        kind: SkillKind::Skill,
        source: SkillSource::Global,
        path: repo.join("review.md"),
    }];
    let runtime = Arc::new(DaemonRuntime::with_backend(&cfg, store.clone(), backend.clone()));
    let registry = builtin_tool_registry(runtime);

    store
        .upsert_agent(&Agent {
            id: "w-compact".into(),
            cli: AgentCli::Omp,
            name: "Compact".into(),
            adopted: false,
            pid: 7001,
            proc_start_time: Some(42),
            kitty_socket: Some("unix:/tmp/kitty-secret".into()),
            kitty_window_id: Some(7),
            session_id: Some("sess-1".into()),
            session_name: None,
            transcript_path: Some("/tmp/secret-transcript.jsonl".into()),
            repo_path: repo.clone(),
            worktree_path: Some(dir.path().join("wt")),
            branch_name: Some("agent/compact".into()),
            model: Some("anthropic/claude-sonnet-5-5".into()),
            status: AgentStatus::Running,
            previous_status: None,
            attention_since: None,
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
                questions: Vec::new(),
                current_index: 0,
                answered: Vec::new(),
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

    // list_agents
    let list = registry
        .execute("list_agents", json!({}), ToolContext::default())
        .await;
    assert_eq!(list["ok"], true, "{list}");
    let w = &list["agents"][0];
    assert_compact_agent(w, "list_agents");
    assert_eq!(w["branch_name"], "agent/compact");
    assert_eq!(w["model"], "anthropic/claude-sonnet-5-5");
    assert_eq!(w["last_summary"], "Working");
    assert!(w.get("needs_from_user").is_none(), "empty needs_from_user must be omitted");

    // dispatch_to_agent
    let dispatch = registry
        .execute(
            "dispatch_to_agent",
            json!({ "agent": "w-compact", "message": "hello" }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(dispatch["ok"], true, "{dispatch}");
    assert_compact_agent(&dispatch["agent"], "dispatch_to_agent");

    // call_skill
    let skill = registry
        .execute(
            "call_skill",
            json!({ "agent": "w-compact", "skill": "review" }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(skill["ok"], true, "{skill}");
    assert_eq!(skill["status"], "dispatched");
    assert_compact_agent(&skill["agent"], "call_skill");

    // dispatch_to_agent (when agent is NeedsInput with pending_question)
    {
        let mut w = store.get_agent("w-compact").unwrap().unwrap();
        w.status = AgentStatus::NeedsInput;
        store.upsert_agent(&w).unwrap();
    }
    let answer = registry
        .execute(
            "dispatch_to_agent",
            json!({ "agent": "w-compact", "message": "Yes", "option": 1 }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(answer["ok"], true, "{answer}");
    assert_compact_agent(&answer["agent"], "dispatch_to_agent (needs_input)");

    // switch_focus
    let focus = registry
        .execute(
            "switch_focus",
            json!({ "agent": "w-compact" }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(focus["ok"], true, "{focus}");
    assert_compact_agent(&focus["agent"], "switch_focus");

    // control_agent_cli
    let ctrl = registry
        .execute(
            "control_agent_cli",
            json!({ "agent": "w-compact", "action": "compact" }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(ctrl["ok"], true, "{ctrl}");
    assert_compact_agent(&ctrl["agent"], "control_agent_cli");

    // create_agent
    let created = registry
        .execute(
            "create_agent",
            json!({ "project": "beta", "useWorktree": true, "focus": false }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(created["ok"], true, "{created}");
    assert_compact_agent(&created["agent"], "create_agent");
    let created_id = created["agent"]["id"].as_str().unwrap().to_string();

    // cancel_agent
    let cancelled = registry
        .execute(
            "cancel_agent",
            json!({ "agent": &created_id }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(cancelled["ok"], true, "{cancelled}");
    assert_compact_agent(&cancelled["agent"], "cancel_agent");

    // reset_agent_branch
    let reset = registry
        .execute(
            "reset_agent_branch",
            json!({ "agent": &created_id, "baseBranch": "main" }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(reset["ok"], true, "{reset}");
    assert_compact_agent(&reset["agent"], "reset_agent_branch");

    // archive_agent
    let archived = registry
        .execute(
            "archive_agent",
            json!({ "agent": &created_id }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(archived["ok"], true, "{archived}");
    assert_compact_agent(&archived["agent"], "archive_agent");
}

#[tokio::test]
async fn read_agent_context_enforces_budgets_and_omits_transcript_path() {
    use hypersession_terminal::{TranscriptEntry, TranscriptRole};

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("hs.db");
    let sock = dir.path().join("hs.sock");
    let cfg = AppConfig::defaults(db.clone(), sock);
    let store = Arc::new(Store::open(&db).unwrap());
    let backend = Arc::new(FakeAgentBackend::with_defaults());
    *backend.screen_text.lock().unwrap() = "x".repeat(6_000);
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));
    let registry = builtin_tool_registry(runtime);

    store
        .upsert_agent(&Agent {
            id: "w-ctx".into(),
            cli: AgentCli::Omp,
            name: "CtxAgent".into(),
            adopted: false,
            pid: 7002,
            proc_start_time: Some(42),
            kitty_socket: Some("unix:/tmp/kitty-secret".into()),
            kitty_window_id: Some(8),
            session_id: Some("sess-2".into()),
            session_name: None,
            transcript_path: Some("/tmp/secret-transcript.jsonl".into()),
            repo_path: dir.path().to_path_buf(),
            worktree_path: None,
            branch_name: Some("agent/ctx".into()),
            model: None,
            status: AgentStatus::Running,
            previous_status: None,
            attention_since: None,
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
            "read_agent_context",
            json!({ "agent": "w-ctx", "limit": 10 }),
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
            "read_agent_context",
            json!({ "agent": "w-ctx", "limit": 10 }),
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

#[tokio::test]
async fn dispatch_to_agent_exposes_remaining_questions_and_supports_multi_select_and_batch() {
    use hypersession_core::QuestionItem;

    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    init_git_repo(&repo);
    let db = dir.path().join("hs.db");
    let sock = dir.path().join("hs.sock");
    let mut env = HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open(&db).unwrap());
    let backend = Arc::new(FakeAgentBackend::with_defaults());
    let runtime = Arc::new(DaemonRuntime::with_backend(&cfg, store.clone(), backend));
    let registry = builtin_tool_registry(runtime);

    let mut agent = Agent {
        id: "w-mq".into(),
        cli: AgentCli::Agy,
        name: "MultiAgent".into(),
        session_name: None,
        adopted: false,
        pid: 9001,
        proc_start_time: Some(1),
        kitty_socket: Some("unix:/tmp/k".into()),
        kitty_window_id: Some(1),
        session_id: None,
        transcript_path: None,
        repo_path: repo,
        worktree_path: None,
        branch_name: Some("main".into()),
        model: None,
        status: AgentStatus::NeedsInput,
        previous_status: None,
        attention_since: None,
        last_summary: None,
        needs_from_user: Some("Pick DB".into()),
        pending_question: Some(PendingQuestion {
            request_id: "mq-1".into(),
            question: "Pick DB?".into(),
            options: vec![
                QuestionOption {
                    id: "1".into(),
                    label: "SQLite".into(),
                    description: None,
                    selected: false,
                },
                QuestionOption {
                    id: "2".into(),
                    label: "Postgres".into(),
                    description: None,
                    selected: false,
                },
            ],
            multi_select: false,
            questions: vec![
                QuestionItem {
                    id: Some("db".into()),
                    header: Some("DB".into()),
                    question: "Pick DB?".into(),
                    options: vec![
                        QuestionOption {
                            id: "1".into(),
                            label: "SQLite".into(),
                            description: None,
                            selected: false,
                        },
                        QuestionOption {
                            id: "2".into(),
                            label: "Postgres".into(),
                            description: None,
                            selected: false,
                        },
                    ],
                    multi_select: false,
                    recommended: Some(1),
                },
                QuestionItem {
                    id: Some("opts".into()),
                    header: Some("Extras".into()),
                    question: "Which extras?".into(),
                    options: vec![
                        QuestionOption {
                            id: "1".into(),
                            label: "Auth".into(),
                            description: None,
                            selected: false,
                        },
                        QuestionOption {
                            id: "2".into(),
                            label: "Metrics".into(),
                            description: None,
                            selected: false,
                        },
                    ],
                    multi_select: true,
                    recommended: None,
                },
            ],
            current_index: 0,
            answered: Vec::new(),
            raw_html: None,
            created_at: "2026-12-25T00:00:00Z".into(),
        }),
        last_turn_source: None,
        last_cursor: None,
        created_at: "2026-12-25T00:00:00Z".into(),
        updated_at: "2026-12-25T00:00:00Z".into(),
    };
    store.upsert_agent(&agent).unwrap();

    // list_agents exposes question_number, total_questions, and remaining_questions.
    let listed = registry
        .execute("list_agents", json!({}), ToolContext::default())
        .await;
    let pq = &listed["agents"][0]["pending_question"];
    assert_eq!(pq["question_number"], 1);
    assert_eq!(pq["total_questions"], 2);
    assert_eq!(pq["remaining_questions"].as_array().unwrap().len(), 2);
    assert_eq!(pq["options"][1], "2. Postgres (Recommended)");

    // Step 1: answer Q1 -> Q2 stays pending.
    let r1 = registry
        .execute(
            "dispatch_to_agent",
            json!({ "agent": "MultiAgent", "option": 2 }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(r1["ok"], true, "{r1}");
    assert_eq!(r1["agent"]["status"], "needs_input");
    assert_eq!(r1["delivery"]["remaining_count"], 1);
    assert_eq!(r1["agent"]["pending_question"]["question_number"], 2);
    assert_eq!(r1["agent"]["pending_question"]["multi_select"], true);

    // Step 2: answer Q2 with options array -> finishes cleanly.
    let r2 = registry
        .execute(
            "dispatch_to_agent",
            json!({ "agent": "MultiAgent", "options": [1, 2] }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(r2["ok"], true, "{r2}");
    assert_eq!(r2["agent"]["status"], "running");
    assert_eq!(r2["delivery"]["remaining_count"], 0);

    // Batch call submits both questions in one shot.
    agent.status = AgentStatus::NeedsInput;
    store.upsert_agent(&agent).unwrap();
    let rb = registry
        .execute(
            "dispatch_to_agent",
            json!({
                "agent": "MultiAgent",
                "answers": [
                    { "option": 1 },
                    { "options": [1, 2] }
                ]
            }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(rb["ok"], true, "{rb}");
    assert_eq!(rb["agent"]["status"], "running");
    assert_eq!(rb["delivery"]["answered_count"], 2);
    assert_eq!(rb["delivery"]["remaining_count"], 0);
}

#[tokio::test]
async fn single_agent_tools_auto_focus_and_present_explicit_target() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("tools-autofocus.db");
    let sock = dir.path().join("tools-autofocus.sock");
    let repo = dir.path().join("repo-autofocus");
    init_git_repo(&repo);

    let mut env = HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open(&db).unwrap());
    let backend = Arc::new(FakeAgentBackend::with_defaults());
    *backend.skills.lock().unwrap() = vec![SkillEntry {
        name: "code-review".into(),
        slash_command: "/code-review".into(),
        kind: SkillKind::Skill,
        source: SkillSource::Global,
        path: repo.join("SKILL.md"),
    }];
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));
    let registry = builtin_tool_registry(runtime.clone());

    let alpha = Agent {
        id: "agent-alpha".into(),
        name: "Alpha".into(),
        cli: AgentCli::Omp,
        pid: 6101,
        proc_start_time: Some(100),
        kitty_socket: Some("unix:/tmp/fake-kitty".into()),
        kitty_window_id: Some(11),
        adopted: false,
        session_id: Some("sess-alpha".into()),
        session_name: None,
        transcript_path: None,
        repo_path: repo.clone(),
        worktree_path: Some(repo.clone()),
        branch_name: Some("main".into()),
        model: Some("anthropic/claude-sonnet-live".into()),
        status: AgentStatus::Completed,
        previous_status: None,
        attention_since: None,
        last_summary: Some("Alpha done".into()),
        needs_from_user: None,
        pending_question: None,
        last_turn_source: None,
        last_cursor: None,
        created_at: "2026-12-25T10:00:00Z".into(),
        updated_at: "2026-12-25T10:00:00Z".into(),
    };
    let mut beta = alpha.clone();
    beta.id = "agent-beta".into();
    beta.name = "Beta".into();
    beta.pid = 6102;
    beta.kitty_window_id = Some(12);
    beta.session_id = Some("sess-beta".into());
    beta.last_summary = Some("Beta done".into());

    store.upsert_agent(&alpha).unwrap();
    store.upsert_agent(&beta).unwrap();
    store.set_focus(Some("agent-alpha")).unwrap();

    // 1. read_agent_context targeting Beta shifts Focus + presents Beta, keeps Beta queued.
    let res = registry
        .execute(
            "read_agent_context",
            json!({ "agent": "Beta" }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(res["ok"], true, "{res}");
    assert_eq!(store.get_focus().unwrap().as_deref(), Some("agent-beta"));
    assert_eq!(
        *backend.presented.lock().unwrap(),
        vec!["agent-beta".to_string()]
    );
    assert!(
        store
            .list_attention()
            .unwrap()
            .iter()
            .any(|i| i.agent_id == "agent-beta")
    );

    // Targeting current Focus (explicitly or omitted) does not call present_agent again.
    let res = registry
        .execute(
            "read_agent_context",
            json!({ "agent": "Beta" }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(res["ok"], true, "{res}");
    let res = registry
        .execute("read_agent_context", json!({}), ToolContext::default())
        .await;
    assert_eq!(res["ok"], true, "{res}");
    assert_eq!(
        *backend.presented.lock().unwrap(),
        vec!["agent-beta".to_string()]
    );

    // 2. cancel_agent targeting Alpha shifts Focus + presents Alpha, keeps Alpha queued.
    backend.presented.lock().unwrap().clear();
    let res = registry
        .execute(
            "cancel_agent",
            json!({ "agent": "Alpha" }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(res["ok"], true, "{res}");
    assert_eq!(store.get_focus().unwrap().as_deref(), Some("agent-alpha"));
    assert_eq!(
        *backend.presented.lock().unwrap(),
        vec!["agent-alpha".to_string()]
    );
    assert!(
        store
            .list_attention()
            .unwrap()
            .iter()
            .any(|i| i.agent_id == "agent-alpha")
    );

    // 3. control_agent_cli targeting Beta shifts Focus + presents Beta, keeps Beta queued.
    backend.presented.lock().unwrap().clear();
    let res = registry
        .execute(
            "control_agent_cli",
            json!({ "agent": "Beta", "action": "compact" }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(res["ok"], true, "{res}");
    assert_eq!(store.get_focus().unwrap().as_deref(), Some("agent-beta"));
    assert_eq!(
        *backend.presented.lock().unwrap(),
        vec!["agent-beta".to_string()]
    );
    assert!(
        store
            .list_attention()
            .unwrap()
            .iter()
            .any(|i| i.agent_id == "agent-beta")
    );

    // 4. reset_agent_branch targeting Alpha shifts Focus + presents Alpha once, keeps Alpha queued.
    backend.presented.lock().unwrap().clear();
    let res = registry
        .execute(
            "reset_agent_branch",
            json!({ "agent": "Alpha", "baseBranch": "main", "branchName": "agent/alpha-reset" }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(res["ok"], true, "{res}");
    assert_eq!(store.get_focus().unwrap().as_deref(), Some("agent-alpha"));
    assert_eq!(
        *backend.presented.lock().unwrap(),
        vec!["agent-alpha".to_string()]
    );
    assert!(
        store
            .list_attention()
            .unwrap()
            .iter()
            .any(|i| i.agent_id == "agent-alpha")
    );

    // 5. dispatch_to_agent targeting Beta shifts Focus + presents Beta, removes Beta from queue (now Running).
    backend.presented.lock().unwrap().clear();
    let res = registry
        .execute(
            "dispatch_to_agent",
            json!({ "agent": "Beta", "message": "Check tests" }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(res["ok"], true, "{res}");
    assert_eq!(store.get_focus().unwrap().as_deref(), Some("agent-beta"));
    assert_eq!(
        *backend.presented.lock().unwrap(),
        vec!["agent-beta".to_string()]
    );
    assert!(
        !store
            .list_attention()
            .unwrap()
            .iter()
            .any(|i| i.agent_id == "agent-beta")
    );

    // 6. call_skill targeting Alpha shifts Focus + presents Alpha, removes Alpha from queue (now Running).
    backend.presented.lock().unwrap().clear();
    let res = registry
        .execute(
            "call_skill",
            json!({ "agent": "Alpha", "skill": "code-review" }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(res["ok"], true, "{res}");
    assert_eq!(store.get_focus().unwrap().as_deref(), Some("agent-alpha"));
    assert_eq!(
        *backend.presented.lock().unwrap(),
        vec!["agent-alpha".to_string()]
    );
    assert!(
        !store
            .list_attention()
            .unwrap()
            .iter()
            .any(|i| i.agent_id == "agent-alpha")
    );
}

#[tokio::test]
async fn list_agents_includes_previous_status_for_interrupted_agents() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let db = dir.path().join("hs.db");
    let sock = dir.path().join("hs.sock");
    let mut env = HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open(&db).unwrap());
    let backend = Arc::new(FakeAgentBackend::with_defaults());
    let runtime = Arc::new(DaemonRuntime::with_backend(&cfg, store.clone(), backend));
    let registry = builtin_tool_registry(runtime);

    let interrupted = Agent {
        id: "agent-int".into(),
        cli: AgentCli::Omp,
        name: "Stopped".into(),
        adopted: false,
        pid: 1001,
        proc_start_time: Some(11),
        kitty_socket: None,
        kitty_window_id: None,
        session_id: Some("sess-1".into()),
        session_name: None,
        transcript_path: None,
        repo_path: repo.clone(),
        worktree_path: None,
        branch_name: Some("agent/stopped".into()),
        model: None,
        status: AgentStatus::Interrupted,
        previous_status: Some(AgentStatus::Running),
        attention_since: None,
        last_summary: Some("Working on auth".into()),
        needs_from_user: None,
        pending_question: None,
        last_turn_source: None,
        last_cursor: None,
        created_at: "2026-01-01T00:00:00Z".into(),
        updated_at: "2026-01-01T00:00:00Z".into(),
    };
    let live = Agent {
        id: "agent-live".into(),
        cli: AgentCli::Agy,
        name: "Active".into(),
        adopted: false,
        pid: 1002,
        proc_start_time: Some(12),
        kitty_socket: Some("unix:/tmp/fake".into()),
        kitty_window_id: Some(2),
        session_id: None,
        session_name: None,
        transcript_path: None,
        repo_path: repo,
        worktree_path: None,
        branch_name: None,
        model: None,
        status: AgentStatus::Idle,
        previous_status: None,
        attention_since: None,
        last_summary: None,
        needs_from_user: None,
        pending_question: None,
        last_turn_source: None,
        last_cursor: None,
        created_at: "2026-01-01T00:00:00Z".into(),
        updated_at: "2026-01-01T00:00:00Z".into(),
    };
    store.upsert_agent(&interrupted).unwrap();
    store.upsert_agent(&live).unwrap();

    let res = registry
        .execute("list_agents", json!({}), ToolContext::default())
        .await;
    assert_eq!(res["ok"], true, "{res}");
    let agents = res["agents"].as_array().unwrap();
    let stopped_json = agents.iter().find(|a| a["id"] == "agent-int").unwrap();
    assert_eq!(stopped_json["status"], "interrupted");
    assert_eq!(stopped_json["previous_status"], "running");
    let live_json = agents.iter().find(|a| a["id"] == "agent-live").unwrap();
    assert_eq!(live_json["status"], "idle");
    assert!(live_json.get("previous_status").is_none());
}

#[tokio::test]
async fn restore_agent_tool_supports_single_batch_overrides_and_validation() {
    let dir = tempfile::tempdir().unwrap();
    let repo_ok = dir.path().join("repo-ok");
    std::fs::create_dir_all(&repo_ok).unwrap();
    let repo_missing = dir.path().join("repo-missing");

    let db = dir.path().join("hs.db");
    let sock = dir.path().join("hs.sock");
    let mut env = HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open(&db).unwrap());
    let backend = Arc::new(FakeAgentBackend::with_defaults());
    let runtime = Arc::new(DaemonRuntime::with_backend(&cfg, store.clone(), backend.clone()));
    let registry = builtin_tool_registry(runtime);

    // Registered in agents.lifecycle group.
    let spec = registry
        .active_specs()
        .into_iter()
        .find(|s| s.name == "restore_agent")
        .expect("restore_agent tool should be registered");
    assert_eq!(spec.group, GROUP_AGENTS_LIFECYCLE);

    let make_interrupted = |id: &str, name: &str, cli: AgentCli, prev: AgentStatus, repo: &Path| {
        Agent {
            id: id.into(),
            cli,
            name: name.into(),
            adopted: false,
            pid: 2000,
            proc_start_time: Some(20),
            kitty_socket: None,
            kitty_window_id: None,
            session_id: Some(format!("sess-{id}")),
            session_name: None,
            transcript_path: None,
            repo_path: repo.to_path_buf(),
            worktree_path: None,
            branch_name: None,
            model: None,
            status: AgentStatus::Interrupted,
            previous_status: Some(prev),
            attention_since: None,
            last_summary: None,
            needs_from_user: None,
            pending_question: None,
            last_turn_source: None,
            last_cursor: None,
            created_at: "2026-01-01T00:00:00Z".into(),
            updated_at: "2026-01-01T00:00:00Z".into(),
        }
    };

    store
        .upsert_agent(&make_interrupted(
            "a-one",
            "One",
            AgentCli::Omp,
            AgentStatus::Running,
            &repo_ok,
        ))
        .unwrap();
    store
        .upsert_agent(&make_interrupted(
            "a-two",
            "Two",
            AgentCli::Agy,
            AgentStatus::Idle,
            &repo_ok,
        ))
        .unwrap();
    store
        .upsert_agent(&make_interrupted(
            "a-bad",
            "Missing",
            AgentCli::Omp,
            AgentStatus::Running,
            &repo_missing,
        ))
        .unwrap();
    store.set_focus(Some("a-two")).unwrap();

    // Validation: neither agent nor all.
    let err_missing = registry
        .execute("restore_agent", json!({}), ToolContext::default())
        .await;
    assert_eq!(err_missing["ok"], false, "{err_missing}");

    // Validation: mutually exclusive agent and all: true.
    let err_both = registry
        .execute(
            "restore_agent",
            json!({ "agent": "One", "all": true }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(err_both["ok"], false, "{err_both}");

    // Single restore by name with explicit resumeTurn, prompt, and focus: false overrides.
    let single = registry
        .execute(
            "restore_agent",
            json!({
                "agent": "One",
                "resumeTurn": true,
                "prompt": "Continue auth refactor",
                "focus": false
            }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(single["ok"], true, "{single}");
    assert_eq!(single["agent"]["id"], "a-one");
    assert_eq!(single["agent"]["status"], "running");
    assert!(single["agent"].get("previous_status").is_none());
    // Focus preserved because focus: false.
    assert_eq!(store.get_focus().unwrap().as_deref(), Some("a-two"));
    {
        let reqs = backend.restores.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert!(reqs[0].resume_turn);
        assert_eq!(reqs[0].prompt.as_deref(), Some("Continue auth refactor"));
    }

    // Batch restore restores valid remaining interrupted agent, reports missing worktree failure, preserves focus.
    let batch = registry
        .execute(
            "restore_agent",
            json!({ "all": true, "resumeTurn": false }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(batch["ok"], true, "{batch}");
    let restored = batch["restored"].as_array().unwrap();
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0]["id"], "a-two");
    assert_eq!(restored[0]["status"], "idle");
    let failed = batch["failed"].as_array().unwrap();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["agent_id"], "a-bad");
    assert_eq!(store.get_focus().unwrap().as_deref(), Some("a-two"));
    {
        let reqs = backend.restores.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert!(!reqs[1].resume_turn);
        assert!(reqs[1].prompt.is_none());
    }
}

#[tokio::test]
async fn control_agent_cli_set_effort_encodes_role_and_rejects_invalid_role() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let db = dir.path().join("hs.db");
    let sock = dir.path().join("hs.sock");
    let mut env = HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open(&db).unwrap());
    let backend = Arc::new(FakeAgentBackend::with_defaults());
    let runtime = Arc::new(DaemonRuntime::with_backend(&cfg, store.clone(), backend.clone()));
    let registry = builtin_tool_registry(runtime.clone());

    let agent = Agent {
        id: "a-eff".into(),
        cli: AgentCli::Agy,
        name: "Eff".into(),
        adopted: false,
        pid: 2001,
        proc_start_time: Some(21),
        kitty_socket: None,
        kitty_window_id: None,
        session_id: Some("sess-a-eff".into()),
        session_name: None,
        transcript_path: None,
        repo_path: repo,
        worktree_path: None,
        branch_name: None,
        model: Some("gemini-pro-orchestrator-neon".into()),
        status: AgentStatus::Idle,
        previous_status: None,
        attention_since: None,
        last_summary: None,
        needs_from_user: None,
        pending_question: None,
        last_turn_source: None,
        last_cursor: None,
        created_at: "2026-01-01T00:00:00Z".into(),
        updated_at: "2026-01-01T00:00:00Z".into(),
    };
    store.upsert_agent(&agent).unwrap();
    runtime.switch_focus(&agent.id).await.unwrap();

    let ok = registry
        .execute(
            "control_agent_cli",
            json!({
                "agent": "Eff",
                "action": "set_effort",
                "value": "low",
                "role": "executor"
            }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(ok["ok"], true, "{ok}");
    assert_eq!(
        *backend.controls.lock().unwrap(),
        vec![(
            "a-eff".to_string(),
            CliControlAction::SetEffort("executor:low".to_string())
        )]
    );

    let bad = registry
        .execute(
            "control_agent_cli",
            json!({
                "agent": "Eff",
                "action": "set_effort",
                "value": "low",
                "role": "reviewer"
            }),
            ToolContext::default(),
        )
        .await;
    assert_eq!(bad["ok"], false, "{bad}");
    assert!(
        bad["error"]
            .as_str()
            .unwrap_or_default()
            .contains("invalid 'role' 'reviewer'"),
        "unexpected error: {bad}"
    );
}

#[test]
fn builtin_tool_policies_match_contract() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("hs.db");
    let sock = dir.path().join("hs.sock");
    let mut env = HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open(&db).unwrap());
    let backend = Arc::new(FakeAgentBackend::with_defaults());
    let runtime = Arc::new(DaemonRuntime::with_backend(&cfg, store, backend));
    let registry = builtin_tool_registry(runtime);

    // Focus-change policy: restore_agent shifts Focus unless all == true or focus == false.
    assert!(registry.changes_focus("restore_agent", &json!({ "agent": "alpha" })));
    assert!(!registry.changes_focus("restore_agent", &json!({ "agent": "alpha", "focus": false })));
    assert!(!registry.changes_focus("restore_agent", &json!({ "all": true })));
    assert!(!registry.changes_focus("restore_agent", &json!({ "all": true, "focus": true })));

    // Always Focus-changing tools.
    assert!(registry.changes_focus("switch_focus", &json!({ "agent": "alpha" })));
    assert!(registry.changes_focus("drain_attention_queue", &json!({})));
    assert!(registry.changes_focus("create_agent", &json!({ "project": "p" })));
    assert!(!registry.changes_focus("create_agent", &json!({ "project": "p", "focus": false })));

    // Wait-on-focus and dispatch dedup policies.
    assert!(registry.waits_for_focus_changes("dispatch_to_agent"));
    assert!(registry.waits_for_focus_changes("call_skill"));
    assert!(!registry.waits_for_focus_changes("list_agents"));
    assert!(registry.deduplicates_dispatch("dispatch_to_agent"));
    assert!(!registry.deduplicates_dispatch("call_skill"));

    // Argument normalization: call_skill removes empty or whitespace-only prompt.
    let mut skill_args = json!({ "skill": "code-review", "prompt": "   " });
    registry.normalize_args("call_skill", &mut skill_args);
    assert!(skill_args.get("prompt").is_none());
    let mut skill_args_with_prompt = json!({ "skill": "code-review", "prompt": "review auth" });
    registry.normalize_args("call_skill", &mut skill_args_with_prompt);
    assert_eq!(skill_args_with_prompt["prompt"], "review auth");

    // Transcript policies.
    assert_eq!(
        registry.transcript_policy("dispatch_to_agent", &json!({ "message": "go" })),
        ToolTranscriptPolicy::DeferredDispatch
    );
    assert_eq!(
        registry.transcript_policy("dispatch_to_agent", &json!({ "option": 1 })),
        ToolTranscriptPolicy::ClearOnly {
            clear_on_error: false
        }
    );
    assert_eq!(
        registry.transcript_policy(
            "dispatch_to_agent",
            &json!({ "mode": "interrupt", "message": "stop" })
        ),
        ToolTranscriptPolicy::Refine {
            mode: PromptRefinementMode::Dispatch,
            target_field: "message",
        }
    );
    assert_eq!(
        registry.transcript_policy("create_agent", &json!({ "project": "p", "prompt": "init" })),
        ToolTranscriptPolicy::Refine {
            mode: PromptRefinementMode::InlineAgentCreate,
            target_field: "prompt",
        }
    );
    assert_eq!(
        registry.transcript_policy("create_agent", &json!({ "project": "p" })),
        ToolTranscriptPolicy::None
    );
    assert_eq!(
        registry.transcript_policy("call_skill", &json!({ "skill": "merge", "prompt": "now" })),
        ToolTranscriptPolicy::Refine {
            mode: PromptRefinementMode::Skill {
                skill_name: "merge".to_string()
            },
            target_field: "prompt",
        }
    );
    assert_eq!(
        registry.transcript_policy("call_skill", &json!({ "skill": "merge" })),
        ToolTranscriptPolicy::ClearOnly {
            clear_on_error: false
        }
    );
    assert_eq!(
        registry.transcript_policy("list_agents", &json!({})),
        ToolTranscriptPolicy::ClearOnly {
            clear_on_error: true
        }
    );
    assert_eq!(
        registry.transcript_policy("drain_attention_queue", &json!({})),
        ToolTranscriptPolicy::ClearOnly {
            clear_on_error: true
        }
    );
    // Dead tool names are gone and fall back to default None policy.
    assert_eq!(
        registry.transcript_policy("answer_agent_question", &json!({})),
        ToolTranscriptPolicy::None
    );
    assert_eq!(
        registry.transcript_policy("get_agent_diff", &json!({})),
        ToolTranscriptPolicy::None
    );

    // Structured log formatting policies.
    assert_eq!(
        registry.format_log(
            "call_skill",
            &json!({ "agent": "alpha", "skill": "merge" }),
            &json!({ "ok": false, "status": "ambiguous" })
        ),
        (false, "call_skill(alpha, merge): ambiguous".to_string())
    );
    assert_eq!(
        registry.format_log(
            "control_agent_cli",
            &json!({ "agent": "alpha", "action": "compact" }),
            &json!({ "ok": true })
        ),
        (true, "control_agent_cli(alpha, compact): ok".to_string())
    );
    assert_eq!(
        registry.format_log(
            "reset_agent_branch",
            &json!({ "agent": "alpha", "baseBranch": "main" }),
            &json!({ "ok": true })
        ),
        (true, "reset_agent_branch(alpha, main): ok".to_string())
    );
}
