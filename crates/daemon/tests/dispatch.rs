use std::path::{Path, PathBuf};
use std::sync::Arc;

use hypersession_core::{
    AppConfig, DispatchMode, Store, TurnSource, Agent, AgentCli, AgentStatus,
};
use hypersession_daemon::{CallSkillResult, DaemonRuntime, AgentContext};
use hypersession_terminal::{
    CliControlAction, KittyWindowInfo, OmpIpcRequest, OmpIpcResponse, SkillSearchPaths,
    TerminalTransport, TransportError, TranscriptRole,
};
use hypersession_terminal::test_support::{ControlCall, DispatchCall, FakeAgentBackend};

fn make_agent(
    id: &str,
    cli: AgentCli,
    pid: u32,
    transcript_path: Option<PathBuf>,
) -> Agent {
    let mut w = hypersession_core::test_support::sample_agent(id, cli, pid);
    w.transcript_path = transcript_path;
    w
}

fn setup_runtime(
    dir: &Path,
    backend: Arc<FakeAgentBackend>,
) -> (DaemonRuntime, Arc<Store>) {
    let store = Arc::new(Store::open(dir.join("daemon.db")).unwrap());
    let cfg = AppConfig::from_map(&std::collections::HashMap::new()).unwrap();
    let runtime = DaemonRuntime::with_backend(&cfg, Arc::clone(&store), backend);
    (runtime, store)
}

#[tokio::test]
async fn dispatch_cancel_and_control_default_to_focused_agent_and_persist_state() {
    let dir = tempfile::tempdir().unwrap();
    let backend = Arc::new(FakeAgentBackend::with_screen_text("screen fallback text"));
    let (runtime, store) = setup_runtime(dir.path(), Arc::clone(&backend));

    let omp = make_agent("omp-1", AgentCli::Omp, 501, None);
    let agy = make_agent("agy-1", AgentCli::Agy, 502, None);
    store.upsert_agent(&omp).unwrap();
    store.upsert_agent(&agy).unwrap();
    store.set_focus(Some("omp-1")).unwrap();

    let updated = runtime
        .dispatch_to_agent(None, "run tests", DispatchMode::Steer)
        .await
        .unwrap();
    assert_eq!(updated.id, "omp-1");
    assert_eq!(updated.last_turn_source, Some(TurnSource::Voice));
    assert_eq!(updated.status, AgentStatus::Running);

    let canceled = runtime.cancel_agent(None).await.unwrap();
    assert_eq!(canceled.id, "omp-1");
    assert_eq!(*backend.cancels.lock().unwrap(), vec!["omp-1".to_string()]);

    let controlled = runtime
        .control_agent_cli(None, CliControlAction::SetModel("claude-opus".into()))
        .await
        .unwrap();
    assert_eq!(controlled.model.as_deref(), Some("claude-opus"));
    assert_eq!(
        store.get_agent("omp-1").unwrap().unwrap().model.as_deref(),
        Some("claude-opus")
    );
    assert_eq!(
        *backend.controls.lock().unwrap(),
        vec![ControlCall {
            agent_id: "omp-1".into(),
            action: CliControlAction::SetModel("claude-opus".into()),
        }]
    );

    let agy_updated = runtime
        .dispatch_to_agent(Some("agy-1"), "fix bug", DispatchMode::Queue)
        .await
        .unwrap();
    assert_eq!(agy_updated.last_turn_source, Some(TurnSource::Voice));
    assert_eq!(agy_updated.status, AgentStatus::Running);
    assert_eq!(
        *backend.dispatches.lock().unwrap(),
        vec![
            DispatchCall {
                agent_id: "omp-1".into(),
                message: "run tests".into(),
                mode: DispatchMode::Steer,
            },
            DispatchCall {
                agent_id: "agy-1".into(),
                message: "fix bug".into(),
                mode: DispatchMode::Queue,
            },
        ]
    );
}

#[tokio::test]
async fn read_agent_context_reads_transcript_and_falls_back_to_screen_text() {
    let dir = tempfile::tempdir().unwrap();
    let transcript = dir.path().join("agy-transcript.jsonl");
    std::fs::write(
        &transcript,
        concat!(
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"<USER_REQUEST>status?</USER_REQUEST>"}"#,
            "\n",
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"All good."}"#,
        ),
    )
    .unwrap();

    let backend = Arc::new(FakeAgentBackend::with_screen_text("fallback terminal output"));
    let (runtime, store) = setup_runtime(dir.path(), Arc::clone(&backend));

    let agy_with_transcript =
        make_agent("agy-t", AgentCli::Agy, 601, Some(transcript.clone()));
    let agy_without_transcript = make_agent("agy-s", AgentCli::Agy, 602, None);
    store.upsert_agent(&agy_with_transcript).unwrap();
    store.upsert_agent(&agy_without_transcript).unwrap();
    store.set_focus(Some("agy-t")).unwrap();

    match runtime.read_agent_context(None, 5).await.unwrap() {
        AgentContext::Transcript { path, entries } => {
            assert_eq!(path, transcript);
            assert_eq!(entries.len(), 2);
            assert_eq!(entries[0].role, TranscriptRole::User);
            assert_eq!(entries[0].text, "status?");
            assert_eq!(entries[1].role, TranscriptRole::Assistant);
            assert_eq!(entries[1].text, "All good.");
        }
        other => panic!("expected Transcript context, got {other:?}"),
    }

    match runtime.read_agent_context(Some("agy-s"), 10).await.unwrap() {
        AgentContext::ScreenText { text } => assert_eq!(text, "fallback terminal output"),
        other => panic!("expected ScreenText context, got {other:?}"),
    }
}

#[derive(Default)]
struct RecordingTerminalTransport {
    sent_texts: std::sync::Mutex<Vec<(String, u64, String, bool)>>,
    sent_keys: std::sync::Mutex<Vec<(String, u64, Vec<String>)>>,
    ipc_calls: std::sync::Mutex<Vec<(u32, OmpIpcRequest)>>,
}

#[async_trait::async_trait]
impl TerminalTransport for RecordingTerminalTransport {
    async fn discover_sockets(&self) -> Result<Vec<String>, TransportError> {
        Ok(vec![])
    }
    async fn list_windows(&self, _socket: &str) -> Result<Vec<KittyWindowInfo>, TransportError> {
        Ok(vec![])
    }
    async fn focus_window(&self, _socket: &str, _window_id: u64) -> Result<(), TransportError> {
        Ok(())
    }
    async fn close_window(&self, _socket: &str, _window_id: u64) -> Result<(), TransportError> {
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
        _socket: &str,
        _cwd: &Path,
        _title: Option<&str>,
        _cmd: &[String],
    ) -> Result<u64, TransportError> {
        Ok(1)
    }
    async fn omp_ipc_request(
        &self,
        pid: u32,
        request: &OmpIpcRequest,
    ) -> Result<OmpIpcResponse, TransportError> {
        self.ipc_calls.lock().unwrap().push((pid, request.clone()));
        Ok(OmpIpcResponse {
            ok: true,
            message: None,
            models: None,
            error: None,
        })
    }
}

#[tokio::test]
async fn call_skill_dispatches_via_kitty_for_agy_and_omp_and_skips_on_ambiguous_or_missing() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();

    let skill_paths = SkillSearchPaths {
        agy_global_config_dir: dir.path().join("agy-config"),
        agy_builtin_dir: dir.path().join("agy-builtin"),
        omp_agent_dir: dir.path().join("omp-agent"),
        omp_plugins_dir: dir.path().join("omp-plugins"),
        omp_skillshare_dir: dir.path().join("omp-skillshare"),
        user_home_dir: dir.path().join("home"),
    };
    for (p, body) in [
        (
            skill_paths.agy_global_config_dir.join("skills/grill-me/SKILL.md"),
            "---\nname: grill-me\ndisable-model-invocation: true\n---\nok",
        ),
        (
            skill_paths.agy_global_config_dir.join("skills/grilling/SKILL.md"),
            "---\nname: grilling\n---\nok",
        ),
        (
            skill_paths.omp_agent_dir.join("skills/grill-me/SKILL.md"),
            "---\nname: grill-me\n---\nok",
        ),
        (
            skill_paths.omp_agent_dir.join("commands/mergeit.md"),
            "---\ndescription: merge\n---\nmerge",
        ),
    ] {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }

    let transport = Arc::new(RecordingTerminalTransport::default());
    let backend = Arc::new(
        hypersession_terminal::KittyAgentBackend::new(
            Arc::clone(&transport) as Arc<dyn TerminalTransport>,
            hypersession_terminal::DiscoveryPaths::default_paths(),
        )
        .with_skill_paths(skill_paths),
    );
    let store = Arc::new(Store::open(dir.path().join("daemon.db")).unwrap());
    let cfg = AppConfig::from_map(&std::collections::HashMap::new()).unwrap();
    let runtime = DaemonRuntime::with_backend(&cfg, Arc::clone(&store), backend);

    let mut agy = make_agent("agy-1", AgentCli::Agy, 701, None);
    agy.repo_path = repo.clone();
    agy.kitty_socket = Some("unix:/tmp/k".into());
    agy.kitty_window_id = Some(1);
    agy.status = AgentStatus::Idle;

    let mut omp = make_agent("omp-1", AgentCli::Omp, 702, None);
    omp.repo_path = repo;
    omp.kitty_socket = Some("unix:/tmp/k".into());
    omp.kitty_window_id = Some(2);
    omp.status = AgentStatus::Idle;

    store.upsert_agent(&agy).unwrap();
    store.upsert_agent(&omp).unwrap();
    store.set_focus(Some("agy-1")).unwrap();

    // Ambiguous query must NOT dispatch or change Agent status.
    match runtime
        .call_skill(None, "grill", None, DispatchMode::Steer)
        .await
        .unwrap()
    {
        CallSkillResult::Ambiguous { suggestions, .. } => {
            let names: Vec<&str> = suggestions.iter().map(|s| s.name.as_str()).collect();
            assert!(names.contains(&"grill-me"), "suggestions: {names:?}");
            assert!(names.contains(&"grilling"), "suggestions: {names:?}");
        }
        other => panic!("expected Ambiguous, got {other:?}"),
    }
    assert!(transport.sent_texts.lock().unwrap().is_empty());
    assert_eq!(
        store.get_agent("agy-1").unwrap().unwrap().status,
        AgentStatus::Idle
    );

    // Exact normalized match on agy dispatches /grill-me <prompt>.
    match runtime
        .call_skill(None, "Grill Me", Some("expose idea"), DispatchMode::Queue)
        .await
        .unwrap()
    {
        CallSkillResult::Dispatched {
            slash_command,
            dispatched_text,
            agent,
            ..
        } => {
            assert_eq!(slash_command, "/grill-me");
            assert_eq!(dispatched_text, "/grill-me expose idea");
            assert_eq!(agent.status, AgentStatus::Running);
            assert_eq!(agent.last_turn_source, Some(TurnSource::Voice));
        }
        other => panic!("expected Dispatched, got {other:?}"),
    }

    // Exact match on omp skill dispatches /skill:grill-me via Kitty (NOT IPC).
    match runtime
        .call_skill(Some("omp-1"), "grill-me", None, DispatchMode::Steer)
        .await
        .unwrap()
    {
        CallSkillResult::Dispatched {
            slash_command,
            dispatched_text,
            ..
        } => {
            assert_eq!(slash_command, "/skill:grill-me");
            assert_eq!(dispatched_text, "/skill:grill-me");
        }
        other => panic!("expected Dispatched, got {other:?}"),
    }
    assert!(
        transport.ipc_calls.lock().unwrap().is_empty(),
        "omp slash invocation must bypass IPC sendUserMessage"
    );

    // Exact match on omp custom command dispatches /mergeit.
    match runtime
        .call_skill(Some("omp-1"), "mergeit", None, DispatchMode::Steer)
        .await
        .unwrap()
    {
        CallSkillResult::Dispatched {
            slash_command,
            dispatched_text,
            ..
        } => {
            assert_eq!(slash_command, "/mergeit");
            assert_eq!(dispatched_text, "/mergeit");
        }
        other => panic!("expected Dispatched, got {other:?}"),
    }

    // Missing query returns NotFound with empty suggestions.
    match runtime
        .call_skill(Some("omp-1"), "nonexistent-xyz", None, DispatchMode::Steer)
        .await
        .unwrap()
    {
        CallSkillResult::NotFound { suggestions, .. } => assert!(suggestions.is_empty()),
        other => panic!("expected NotFound, got {other:?}"),
    }
}

#[tokio::test]
async fn call_skill_handles_native_commands_enter_submit_and_status_preservation() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();

    let skill_paths = SkillSearchPaths {
        agy_global_config_dir: dir.path().join("agy-config"),
        agy_builtin_dir: dir.path().join("agy-builtin"),
        omp_agent_dir: dir.path().join("omp-agent"),
        omp_plugins_dir: dir.path().join("omp-plugins"),
        omp_skillshare_dir: dir.path().join("omp-skillshare"),
        user_home_dir: dir.path().join("home"),
    };

    let transport = Arc::new(RecordingTerminalTransport::default());
    let backend = Arc::new(
        hypersession_terminal::KittyAgentBackend::new(
            Arc::clone(&transport) as Arc<dyn TerminalTransport>,
            hypersession_terminal::DiscoveryPaths::default_paths(),
        )
        .with_skill_paths(skill_paths),
    );
    let store = Arc::new(Store::open(dir.path().join("daemon.db")).unwrap());
    let cfg = AppConfig::from_map(&std::collections::HashMap::new()).unwrap();
    let runtime = DaemonRuntime::with_backend(&cfg, Arc::clone(&store), backend);

    let mut agy = make_agent("agy-1", AgentCli::Agy, 701, None);
    agy.repo_path = repo.clone();
    agy.kitty_socket = Some("unix:/tmp/k".into());
    agy.kitty_window_id = Some(1);
    agy.status = AgentStatus::Idle;

    let mut omp = make_agent("omp-1", AgentCli::Omp, 702, None);
    omp.repo_path = repo;
    omp.kitty_socket = Some("unix:/tmp/k".into());
    omp.kitty_window_id = Some(2);
    omp.status = AgentStatus::Idle;

    store.upsert_agent(&agy).unwrap();
    store.upsert_agent(&omp).unwrap();
    store.set_focus(Some("agy-1")).unwrap();

    // 1. /btw on Idle agy sends literal Enter (NOT alt+m) and keeps Idle.
    let res = runtime
        .call_skill(None, "/btw", Some("where is api"), DispatchMode::Steer)
        .await
        .unwrap();
    match res {
        CallSkillResult::Dispatched {
            slash_command,
            dispatched_text,
            agent,
            ..
        } => {
            assert_eq!(slash_command, "/btw");
            assert_eq!(dispatched_text, "/btw where is api");
            assert_eq!(agent.status, AgentStatus::Idle);
        }
        other => panic!("expected Dispatched, got {other:?}"),
    }
    assert_eq!(
        transport.sent_keys.lock().unwrap().last().unwrap().2,
        vec!["Enter".to_string()]
    );
    assert_eq!(
        store.get_agent("agy-1").unwrap().unwrap().status,
        AgentStatus::Idle
    );

    // 2. "by-the-way" alias on Running agy sends literal Enter (NO Escape, NO alt+m) and keeps Running.
    let mut agy_running = store.get_agent("agy-1").unwrap().unwrap();
    agy_running.status = AgentStatus::Running;
    store.upsert_agent(&agy_running).unwrap();
    transport.sent_keys.lock().unwrap().clear();

    let res = runtime
        .call_skill(None, "by-the-way", Some("quick check"), DispatchMode::Steer)
        .await
        .unwrap();
    match res {
        CallSkillResult::Dispatched {
            slash_command,
            dispatched_text,
            agent,
            ..
        } => {
            assert_eq!(slash_command, "/btw");
            assert_eq!(dispatched_text, "/btw quick check");
            assert_eq!(agent.status, AgentStatus::Running);
        }
        other => panic!("expected Dispatched, got {other:?}"),
    }
    assert_eq!(
        *transport.sent_keys.lock().unwrap(),
        vec![("unix:/tmp/k".into(), 1, vec!["Enter".to_string()])]
    );

    // 3. /usage on Idle agy sends literal Enter and keeps Idle.
    let mut agy_idle = store.get_agent("agy-1").unwrap().unwrap();
    agy_idle.status = AgentStatus::Idle;
    store.upsert_agent(&agy_idle).unwrap();
    transport.sent_keys.lock().unwrap().clear();

    match runtime
        .call_skill(None, "/usage", None, DispatchMode::Steer)
        .await
        .unwrap()
    {
        CallSkillResult::Dispatched { agent, .. } => assert_eq!(agent.status, AgentStatus::Idle),
        other => panic!("expected Dispatched, got {other:?}"),
    }
    assert_eq!(
        transport.sent_keys.lock().unwrap().last().unwrap().2,
        vec!["Enter".to_string()]
    );

    // 4. /browser with Steer sends alt+m and transitions to Running.
    transport.sent_keys.lock().unwrap().clear();
    match runtime
        .call_skill(None, "/browser", Some("inspect ui"), DispatchMode::Steer)
        .await
        .unwrap()
    {
        CallSkillResult::Dispatched { agent, .. } => {
            assert_eq!(agent.status, AgentStatus::Running)
        }
        other => panic!("expected Dispatched, got {other:?}"),
    }
    assert_eq!(
        transport.sent_keys.lock().unwrap().last().unwrap().2,
        vec!["alt+m".to_string()]
    );

    // 5. Bare /compact sends Enter and leaves Idle; prompted /compact transitions to Running.
    let mut agy_idle = store.get_agent("agy-1").unwrap().unwrap();
    agy_idle.status = AgentStatus::Idle;
    store.upsert_agent(&agy_idle).unwrap();
    transport.sent_keys.lock().unwrap().clear();

    match runtime
        .call_skill(None, "/compact", None, DispatchMode::Steer)
        .await
        .unwrap()
    {
        CallSkillResult::Dispatched { agent, .. } => assert_eq!(agent.status, AgentStatus::Idle),
        other => panic!("expected Dispatched, got {other:?}"),
    }
    assert_eq!(
        transport.sent_keys.lock().unwrap().last().unwrap().2,
        vec!["Enter".to_string()]
    );

    match runtime
        .call_skill(None, "/compact", Some("keep going"), DispatchMode::Steer)
        .await
        .unwrap()
    {
        CallSkillResult::Dispatched { agent, .. } => {
            assert_eq!(agent.status, AgentStatus::Running)
        }
        other => panic!("expected Dispatched, got {other:?}"),
    }

    // 6. /btw on omp bypasses IPC, sends via Kitty with Enter, and leaves Idle.
    transport.ipc_calls.lock().unwrap().clear();
    transport.sent_keys.lock().unwrap().clear();
    match runtime
        .call_skill(Some("omp-1"), "/btw", Some("quick question"), DispatchMode::Steer)
        .await
        .unwrap()
    {
        CallSkillResult::Dispatched {
            dispatched_text,
            agent,
            ..
        } => {
            assert_eq!(dispatched_text, "/btw quick question");
            assert_eq!(agent.status, AgentStatus::Idle);
        }
        other => panic!("expected Dispatched, got {other:?}"),
    }
    assert!(transport.ipc_calls.lock().unwrap().is_empty());
    assert_eq!(
        transport.sent_keys.lock().unwrap().last().unwrap().2,
        vec!["Enter".to_string()]
    );
}

#[tokio::test]
async fn dispatch_to_agent_answers_pending_question_by_option_index_or_free_text_and_handles_interrupt()
{
    use hypersession_core::{PendingQuestion, QuestionOption};
    use hypersession_terminal::AnswerDeliveryMethod;

    let dir = tempfile::tempdir().unwrap();
    let backend = Arc::new(FakeAgentBackend::default());
    let (runtime, store) = setup_runtime(dir.path(), Arc::clone(&backend));

    let sample_q = || PendingQuestion {
        request_id: "q-db".to_string(),
        question: "Which database?".to_string(),
        options: vec![
            QuestionOption {
                id: "sqlite".to_string(),
                label: "SQLite".to_string(),
                description: None,
                selected: false,
            },
            QuestionOption {
                id: "postgres".to_string(),
                label: "Postgres".to_string(),
                description: None,
                selected: false,
            },
            QuestionOption {
                id: "duckdb".to_string(),
                label: "DuckDB".to_string(),
                description: None,
                selected: false,
            },
            QuestionOption {
                id: "other".to_string(),
                label: "Other".to_string(),
                description: None,
                selected: false,
            },
        ],
        multi_select: false,
        questions: Vec::new(),
        current_index: 0,
        answered: Vec::new(),
        raw_html: None,
        created_at: "2026-12-24T00:00:00Z".to_string(),
    };

    let set_needs_input = |store: &Store, id: &str| {
        let mut w = store.get_agent(id).unwrap().unwrap();
        w.status = AgentStatus::NeedsInput;
        w.last_summary = Some("Needs DB choice".to_string());
        w.needs_from_user = Some("Which database?".to_string());
        w.pending_question = Some(sample_q());
        store.upsert_agent(&w).unwrap();
    };

    let agent = make_agent("agy-q", AgentCli::Agy, 701, None);
    store.upsert_agent(&agent).unwrap();
    store.set_focus(Some("agy-q")).unwrap();

    // 1. Clean option selection via 1-based option index.
    set_needs_input(&store, "agy-q");
    let res = runtime
        .dispatch_to_agent_detailed(Some("agy-q"), "Postgres", DispatchMode::Steer, Some(2))
        .await
        .unwrap();
    let delivery = res.answer_delivery.expect("expected answer_delivery");
    assert_eq!(delivery.delivery_method, AnswerDeliveryMethod::OptionKeypress);
    assert_eq!(delivery.matched_option.unwrap().index, 2);
    assert_eq!(res.agent.status, AgentStatus::Running);
    assert!(res.agent.pending_question.is_none());
    assert!(res.agent.needs_from_user.is_none());
    assert!(store.list_attention().unwrap().is_empty());

    // 2. Free-text reply with extra constraints omits option -> routes to "Other".
    set_needs_input(&store, "agy-q");
    let res = runtime
        .dispatch_to_agent_detailed(
            Some("agy-q"),
            "Use Postgres with pgvector",
            DispatchMode::Steer,
            None,
        )
        .await
        .unwrap();
    let delivery = res.answer_delivery.expect("expected answer_delivery");
    assert_eq!(
        delivery.delivery_method,
        AnswerDeliveryMethod::OtherBracketedPaste
    );
    assert!(delivery.used_other);

    // 3. Matching label in message with option=None still selects option 1.
    set_needs_input(&store, "agy-q");
    let res = runtime
        .dispatch_to_agent_detailed(Some("agy-q"), "SQLite", DispatchMode::Steer, None)
        .await
        .unwrap();
    let delivery = res.answer_delivery.expect("expected answer_delivery");
    assert_eq!(delivery.delivery_method, AnswerDeliveryMethod::OptionKeypress);
    assert_eq!(delivery.matched_option.unwrap().index, 1);

    // 4. Interrupt bypasses answer_question and clears pending_question.
    set_needs_input(&store, "agy-q");
    let res = runtime
        .dispatch_to_agent_detailed(
            Some("agy-q"),
            "stop and pivot",
            DispatchMode::Interrupt,
            None,
        )
        .await
        .unwrap();
    assert!(res.answer_delivery.is_none());
    assert!(res.agent.pending_question.is_none());
    assert!(res.agent.needs_from_user.is_none());
    assert!(store.list_attention().unwrap().is_empty());
    assert_eq!(
        backend.dispatches.lock().unwrap().last().unwrap().mode,
        DispatchMode::Interrupt
    );

    // 5. Running agent (not NeedsInput) dispatches normally even if option is passed.
    let res = runtime
        .dispatch_to_agent_detailed(Some("agy-q"), "continue", DispatchMode::Steer, Some(1))
        .await
        .unwrap();
    assert!(res.answer_delivery.is_none());
    assert_eq!(
        backend.dispatches.lock().unwrap().last().unwrap().message,
        "continue"
    );
}

#[tokio::test]
async fn dispatch_to_agent_progresses_multi_question_step_by_step_and_batch() {
    use hypersession_core::{PendingQuestion, QuestionItem, QuestionOption};
    use hypersession_terminal::QuestionAnswerInput;

    let dir = tempfile::tempdir().unwrap();
    let backend = Arc::new(FakeAgentBackend::default());
    let (runtime, store) = setup_runtime(dir.path(), Arc::clone(&backend));

    let make_mq = || PendingQuestion {
        request_id: "mq-1".into(),
        question: "DB?".into(),
        options: vec![
            QuestionOption {
                id: "sqlite".into(),
                label: "SQLite".into(),
                description: None,
                selected: false,
            },
            QuestionOption {
                id: "pg".into(),
                label: "Postgres".into(),
                description: None,
                selected: false,
            },
        ],
        multi_select: false,
        questions: vec![
            QuestionItem {
                id: Some("db".into()),
                header: None,
                question: "DB?".into(),
                options: vec![
                    QuestionOption {
                        id: "sqlite".into(),
                        label: "SQLite".into(),
                        description: None,
                        selected: false,
                    },
                    QuestionOption {
                        id: "pg".into(),
                        label: "Postgres".into(),
                        description: None,
                        selected: false,
                    },
                ],
                multi_select: false,
                recommended: None,
            },
            QuestionItem {
                id: Some("features".into()),
                header: None,
                question: "Features?".into(),
                options: vec![
                    QuestionOption {
                        id: "auth".into(),
                        label: "Auth".into(),
                        description: None,
                        selected: false,
                    },
                    QuestionOption {
                        id: "cache".into(),
                        label: "Cache".into(),
                        description: None,
                        selected: false,
                    },
                    QuestionOption {
                        id: "logs".into(),
                        label: "Logs".into(),
                        description: None,
                        selected: false,
                    },
                ],
                multi_select: true,
                recommended: None,
            },
            QuestionItem {
                id: Some("ship".into()),
                header: None,
                question: "Ship?".into(),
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
                recommended: None,
            },
        ],
        current_index: 0,
        answered: Vec::new(),
        raw_html: None,
        created_at: "2026-12-25T00:00:00Z".into(),
    };

    let mut agent = make_agent("agy-mq", AgentCli::Agy, 801, None);
    agent.status = AgentStatus::NeedsInput;
    agent.last_summary = Some("DB?".into());
    agent.needs_from_user = Some("DB?".into());
    agent.pending_question = Some(make_mq());
    agent.updated_at = "2026-12-25T00:00:00Z".into();
    store.upsert_agent(&agent).unwrap();
    store.set_focus(Some("agy-mq")).unwrap();

    // 1. Answer Q1 -> stays NeedsInput, advances to Q2, KEEPS Attention Queue item with original created_at.
    let r1 = runtime
        .dispatch_to_agent_with_answers(None, Some("Postgres"), DispatchMode::Steer, Some(2), None, None)
        .await
        .unwrap();
    assert_eq!(r1.agent.status, AgentStatus::NeedsInput);
    assert_eq!(r1.answer_delivery.unwrap().remaining_count, 2);
    let att1 = store.list_attention().unwrap();
    assert_eq!(att1.len(), 1);
    assert_eq!(att1[0].agent_id, "agy-mq");
    assert_eq!(att1[0].reason, hypersession_core::AttentionReason::NeedsInput);
    assert_eq!(att1[0].created_at, "2026-12-25T00:00:00Z");
    let pq1 = r1.agent.pending_question.unwrap();
    assert_eq!(pq1.current_index, 1);
    assert_eq!(pq1.question, "Features?");
    assert_eq!(pq1.answered, vec!["Postgres"]);

    // 2. Answer Q2 (multi-select) -> stays NeedsInput, advances to Q3, still queued.
    let r2 = runtime
        .dispatch_to_agent_with_answers(None, None, DispatchMode::Steer, None, Some(vec![1, 3]), None)
        .await
        .unwrap();
    assert_eq!(r2.agent.status, AgentStatus::NeedsInput);
    assert_eq!(r2.answer_delivery.unwrap().remaining_count, 1);
    assert_eq!(store.list_attention().unwrap().len(), 1);
    let pq2 = r2.agent.pending_question.unwrap();
    assert_eq!(pq2.current_index, 2);
    assert_eq!(pq2.question, "Ship?");
    assert_eq!(pq2.answered, vec!["Postgres", "Auth, Logs"]);

    // 3. Answer Q3 -> clears pending_question, transitions to Running, and removes Attention Queue item.
    let r3 = runtime
        .dispatch_to_agent_with_answers(None, Some("Yes"), DispatchMode::Steer, Some(1), None, None)
        .await
        .unwrap();
    assert_eq!(r3.agent.status, AgentStatus::Running);
    assert!(r3.agent.pending_question.is_none());
    assert_eq!(r3.answer_delivery.unwrap().remaining_count, 0);
    assert!(store.list_attention().unwrap().is_empty());

    // 4. Partial batch (2 of 3) leaves Q3 active.
    let mut agent = store.get_agent("agy-mq").unwrap().unwrap();
    agent.status = AgentStatus::NeedsInput;
    agent.pending_question = Some(make_mq());
    store.upsert_agent(&agent).unwrap();
    let rp = runtime
        .dispatch_to_agent_with_answers(
            None,
            None,
            DispatchMode::Steer,
            None,
            None,
            Some(vec![
                QuestionAnswerInput::single_option(1, ""),
                QuestionAnswerInput::multi_options(vec![1, 2], ""),
            ]),
        )
        .await
        .unwrap();
    assert_eq!(rp.agent.status, AgentStatus::NeedsInput);
    assert_eq!(rp.answer_delivery.unwrap().remaining_count, 1);
    assert_eq!(rp.agent.pending_question.unwrap().current_index, 2);

    // 5. Full batch finishes cleanly.
    let mut agent = store.get_agent("agy-mq").unwrap().unwrap();
    agent.status = AgentStatus::NeedsInput;
    agent.pending_question = Some(make_mq());
    store.upsert_agent(&agent).unwrap();
    let rb = runtime
        .dispatch_to_agent_with_answers(
            None,
            None,
            DispatchMode::Steer,
            None,
            None,
            Some(vec![
                QuestionAnswerInput::single_option(2, ""),
                QuestionAnswerInput::multi_options(vec![2, 3], ""),
                QuestionAnswerInput::single_option(1, ""),
            ]),
        )
        .await
        .unwrap();
    assert_eq!(rb.agent.status, AgentStatus::Running);
    assert!(rb.agent.pending_question.is_none());
    assert_eq!(rb.answer_delivery.unwrap().answered_count, 3);
}
