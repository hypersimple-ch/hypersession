use std::path::{Path, PathBuf};
use std::sync::Arc;

use hypersession_core::{
    AppConfig, AttentionReason, PendingQuestion, Store, TurnBoundaryDecision, TurnSource,
    AgentCli, AgentEvent, AgentStatus,
};
use hypersession_daemon::{DaemonRuntime, RuntimeEvent};
use hypersession_terminal::test_support::FakeAgentBackend;

fn make_runtime() -> (Arc<DaemonRuntime>, Arc<FakeAgentBackend>, Arc<Store>) {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = AppConfig::from_map(&Default::default()).unwrap();
    cfg.socket_path = tmp.path().join("hs.sock");
    cfg.summarizer_api_key = None; // Use deterministic fallback in tests.
    let store = Arc::new(Store::open_in_memory().unwrap());
    let backend = Arc::new(FakeAgentBackend::default());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));
    (runtime, backend, store)
}

#[tokio::test]
async fn keyboard_vs_voice_routing_enforces_adr_0003() {
    let (runtime, _transport, store) = make_runtime();
    let mut rx = runtime.subscribe_events();

    runtime
        .process_agent_event(AgentEvent::Registered {
            cli: AgentCli::Omp,
            pid: 1001,
            proc_start_time: Some(555),
            cwd: PathBuf::from("/tmp/repo-a"),
            kitty_socket: Some("unix:/tmp/kitty-1".into()),
            kitty_window_id: Some(11),
            session_id: Some("sess-a".into()),
            title: Some("Alpha".into()),
            transcript_path: None,
        })
        .await
        .unwrap();

    // Newly registered Idle Agent is immediately present in the Attention Queue.
    let after_reg = store.list_attention().unwrap();
    assert_eq!(after_reg.len(), 1);
    assert_eq!(after_reg[0].reason, AttentionReason::Idle);

    // 1. Keyboard normal completion in focused Kitty window -> unified AttentionEnqueued (Completed)
    // and NO synthetic [CONTEXT_SYNC] system message written to SQLite.
    runtime
        .process_agent_event(AgentEvent::TurnStarted {
            cli: AgentCli::Omp,
            pid: 1001,
            source: Some(TurnSource::Keyboard),
        })
        .await
        .unwrap();
    // Transitioning to Running via TurnStarted clears the Attention Queue item.
    assert!(store.list_attention().unwrap().is_empty());

    let ev1 = runtime
        .process_agent_event(AgentEvent::TurnCompleted {
            cli: AgentCli::Omp,
            pid: 1001,
            kitty_focused: Some(true),
            error: None,
            canceled: false,
            session_id: None,
        })
        .await
        .unwrap();

    assert!(matches!(ev1, Some(RuntimeEvent::AttentionEnqueued { .. })));
    assert!(matches!(rx.try_recv(), Ok(RuntimeEvent::AttentionEnqueued { .. })));
    assert!(store.list_orchestrator_messages(10).unwrap().is_empty());
    let after_focused_kb = store.list_attention().unwrap();
    assert_eq!(after_focused_kb.len(), 1);
    assert_eq!(after_focused_kb[0].reason, AttentionReason::Completed);

    // 2. Keyboard completion in UNFOCUSED window -> enqueue Attention Queue
    runtime
        .process_agent_event(AgentEvent::TurnStarted {
            cli: AgentCli::Omp,
            pid: 1001,
            source: Some(TurnSource::Keyboard),
        })
        .await
        .unwrap();
    let ev2 = runtime
        .process_agent_event(AgentEvent::TurnCompleted {
            cli: AgentCli::Omp,
            pid: 1001,
            kitty_focused: Some(false),
            error: None,
            canceled: false,
            session_id: None,
        })
        .await
        .unwrap();
    assert!(matches!(ev2, Some(RuntimeEvent::AttentionEnqueued { .. })));
    assert_eq!(store.list_attention().unwrap().len(), 1);

    // 3. Voice-dispatched completion even in FOCUSED window -> enqueue Attention Queue
    runtime
        .process_agent_event(AgentEvent::TurnStarted {
            cli: AgentCli::Omp,
            pid: 1001,
            source: Some(TurnSource::Voice),
        })
        .await
        .unwrap();
    let ev3 = runtime
        .process_agent_event(AgentEvent::TurnCompleted {
            cli: AgentCli::Omp,
            pid: 1001,
            kitty_focused: Some(true),
            error: None,
            canceled: false,
            session_id: None,
        })
        .await
        .unwrap();
    assert!(matches!(ev3, Some(RuntimeEvent::AttentionEnqueued { .. })));
    assert_eq!(store.list_attention().unwrap().len(), 1);

    // 4. Failed keyboard completion in focused window -> enqueue Attention Queue
    runtime
        .process_agent_event(AgentEvent::TurnStarted {
            cli: AgentCli::Omp,
            pid: 1001,
            source: Some(TurnSource::Keyboard),
        })
        .await
        .unwrap();
    let ev4 = runtime
        .process_agent_event(AgentEvent::TurnCompleted {
            cli: AgentCli::Omp,
            pid: 1001,
            kitty_focused: Some(true),
            error: Some("compile failed".into()),
            canceled: false,
            session_id: None,
        })
        .await
        .unwrap();
    match ev4 {
        Some(RuntimeEvent::AttentionEnqueued { item }) => {
            assert_eq!(item.reason, AttentionReason::Failed);
            assert!(item.summary.contains("compile failed"));
        }
        other => panic!("expected AttentionEnqueued(Failed), got {other:?}"),
    }
    assert_eq!(
        store.list_agents(false).unwrap()[0].status,
        AgentStatus::Failed
    );

    // 5. NeedsInput -> enqueue Attention Queue, then QuestionAnswered clears it
    let ev5 = runtime
        .process_agent_event(AgentEvent::NeedsInput {
            cli: AgentCli::Omp,
            pid: 1001,
            question: PendingQuestion {
                request_id: "q1".into(),
                question: "Pick option?".into(),
                options: Vec::new(),
                multi_select: false,
                questions: Vec::new(),
                current_index: 0,
                answered: Vec::new(),
                raw_html: None,
                created_at: "2026-12-24T00:00:00Z".into(),
            },
        })
        .await
        .unwrap();
    assert!(matches!(ev5, Some(RuntimeEvent::AttentionEnqueued { .. })));
    runtime
        .process_agent_event(AgentEvent::QuestionAnswered {
            cli: AgentCli::Omp,
            pid: 1001,
            answer: None,
        })
        .await
        .unwrap();
    assert!(store.list_attention().unwrap().is_empty());
}

#[tokio::test]
async fn drain_attention_queue_handles_zero_one_and_many_autofocus() {
    let (runtime, transport, store) = make_runtime();

    // Register two agents
    runtime
        .process_agent_event(AgentEvent::Registered {
            cli: AgentCli::Agy,
            pid: 2001,
            proc_start_time: Some(11),
            cwd: PathBuf::from("/tmp/w1"),
            kitty_socket: Some("unix:/tmp/kitty-1".into()),
            kitty_window_id: Some(21),
            session_id: Some("s1".into()),
            title: Some("AgentOne".into()),
            transcript_path: None,
        })
        .await
        .unwrap();
    runtime
        .process_agent_event(AgentEvent::Registered {
            cli: AgentCli::Omp,
            pid: 2002,
            proc_start_time: Some(22),
            cwd: PathBuf::from("/tmp/w2"),
            kitty_socket: Some("unix:/tmp/kitty-1".into()),
            kitty_window_id: Some(22),
            session_id: Some("s2".into()),
            title: Some("AgentTwo".into()),
            transcript_path: None,
        })
        .await
        .unwrap();

    let agents = store.list_agents(false).unwrap();
    let w1_id = agents.iter().find(|w| w.pid == 2001).unwrap().id.clone();
    let w2_id = agents.iter().find(|w| w.pid == 2002).unwrap().id.clone();
    store.set_focus(Some(&w2_id)).unwrap();

    // Newly registered Idle Agents are both queued until they transition to Running.
    assert_eq!(store.list_attention().unwrap().len(), 2);
    runtime
        .process_agent_event(AgentEvent::TurnStarted {
            cli: AgentCli::Agy,
            pid: 2001,
            source: Some(TurnSource::Voice),
        })
        .await
        .unwrap();
    runtime
        .process_agent_event(AgentEvent::TurnStarted {
            cli: AgentCli::Omp,
            pid: 2002,
            source: Some(TurnSource::Voice),
        })
        .await
        .unwrap();

    // 0 other waiting (both Running) -> None with running_agents, Focus unchanged, no Kitty focus_window
    let (d0, p0) = runtime.drain_attention_queue().await.unwrap();
    match &d0 {
        TurnBoundaryDecision::None {
            running_agents,
            focused_agent_waiting,
            ..
        } => {
            assert!(!focused_agent_waiting);
            assert_eq!(running_agents.len(), 2);
        }
        other => panic!("expected None, got {other:?}"),
    }
    assert!(p0.unwrap().contains("[PULL_NONE]"));
    assert_eq!(store.get_focus().unwrap().as_deref(), Some(w2_id.as_str()));
    assert!(transport.presented_agent_ids.lock().unwrap().is_empty());

    // 1 other waiting (w1 NeedsInput, w2 Focused & Running) -> FocusNext shifts logical Focus AND presents w1
    runtime
        .process_agent_event(AgentEvent::NeedsInput {
            cli: AgentCli::Agy,
            pid: 2001,
            question: PendingQuestion {
                request_id: "q1".into(),
                question: "Confirm deploy?".into(),
                options: Vec::new(),
                multi_select: false,
                questions: Vec::new(),
                current_index: 0,
                answered: Vec::new(),
                raw_html: None,
                created_at: "2026-12-24T00:00:00Z".into(),
            },
        })
        .await
        .unwrap();
    let (d1, p1) = runtime.drain_attention_queue().await.unwrap();
    assert!(matches!(d1, TurnBoundaryDecision::FocusNext { ref candidate } if candidate.agent_id == w1_id));
    let p1_text = p1.unwrap();
    assert!(p1_text.starts_with("[PULL_FOCUS_NEXT]"), "{p1_text}");
    assert!(p1_text.contains("Confirm deploy?"), "{p1_text}");
    assert_eq!(store.get_focus().unwrap().as_deref(), Some(w1_id.as_str()));
    assert_eq!(store.list_attention().unwrap().len(), 1);
    assert_eq!(
        *transport.presented_agent_ids.lock().unwrap(),
        vec![w1_id.clone()]
    );

    // >1 other waiting (Focus cleared to none first, both w1 and w2 queued) -> FocusNext picks highest-priority (Failed: w2).
    transport.presented_agent_ids.lock().unwrap().clear();
    store.set_focus(None).unwrap();
    runtime
        .process_agent_event(AgentEvent::TurnCompleted {
            cli: AgentCli::Agy,
            pid: 2001,
            kitty_focused: Some(false),
            error: None,
            canceled: false,
            session_id: None,
        })
        .await
        .unwrap();
    runtime
        .process_agent_event(AgentEvent::TurnCompleted {
            cli: AgentCli::Omp,
            pid: 2002,
            kitty_focused: Some(false),
            error: Some("tests red".into()),
            canceled: false,
            session_id: None,
        })
        .await
        .unwrap();
    let (d2, p2) = runtime.drain_attention_queue().await.unwrap();
    match d2 {
        TurnBoundaryDecision::FocusNext { candidate } => {
            // Urgency ordering: Failed (w2) before Completed (w1).
            assert_eq!(candidate.agent_id, w2_id);
        }
        other => panic!("expected FocusNext, got {other:?}"),
    }
    assert!(p2.unwrap().starts_with("[PULL_FOCUS_NEXT]"));
    assert_eq!(store.get_focus().unwrap().as_deref(), Some(w2_id.as_str()));
    assert_eq!(store.list_attention().unwrap().len(), 2);
    assert_eq!(
        *transport.presented_agent_ids.lock().unwrap(),
        vec![w2_id.clone()]
    );

    // Register a 3rd waiting agent (Idle) while w2 is focused -> 2 other candidates (w1 Completed, w3 Idle) -> FocusNext picks w1!
    transport.presented_agent_ids.lock().unwrap().clear();
    runtime
        .process_agent_event(AgentEvent::Registered {
            cli: AgentCli::Omp,
            pid: 2003,
            proc_start_time: Some(33),
            cwd: PathBuf::from("/tmp/w3"),
            kitty_socket: Some("unix:/tmp/kitty-1".into()),
            kitty_window_id: Some(23),
            session_id: Some("s3".into()),
            title: Some("AgentThree".into()),
            transcript_path: None,
        })
        .await
        .unwrap();
    store.set_focus(Some(&w2_id)).unwrap();
    let rev_rx = runtime.subscribe();
    let rev_before = *rev_rx.borrow();
    let (d3, p3) = runtime.drain_attention_queue().await.unwrap();
    match d3 {
        TurnBoundaryDecision::FocusNext { candidate } => {
            assert_eq!(candidate.agent_id, w1_id);
        }
        other => panic!("expected FocusNext, got {other:?}"),
    }
    assert!(p3.unwrap().starts_with("[PULL_FOCUS_NEXT]"));
    assert_eq!(store.get_focus().unwrap().as_deref(), Some(w1_id.as_str()));
    assert!(
        *rev_rx.borrow() > rev_before,
        "FocusNext shifting Focus must notify subscribe() watchers"
    );
    assert_eq!(store.list_attention().unwrap().len(), 3);
    assert_eq!(
        *transport.presented_agent_ids.lock().unwrap(),
        vec![w1_id.clone()]
    );
}

#[tokio::test]
async fn turn_completed_feeds_real_transcript_tail_to_summarizer() {
    let (runtime, _transport, store) = make_runtime();
    let dir = tempfile::tempdir().unwrap();
    let transcript_path = dir.path().join("omp-session.jsonl");
    std::fs::write(
        &transcript_path,
        concat!(
            "{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"Fix the auth bug\"}]}}\n",
            "{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"Patched JWT expiry check and all auth tests pass.\"}]}}\n"
        ),
    )
    .unwrap();

    runtime
        .process_agent_event(AgentEvent::Registered {
            cli: AgentCli::Omp,
            pid: 3001,
            proc_start_time: Some(77),
            cwd: dir.path().to_path_buf(),
            kitty_socket: Some("unix:/tmp/kitty-1".into()),
            kitty_window_id: Some(31),
            session_id: Some("sess-transcript".into()),
            title: Some("AuthAgent".into()),
            transcript_path: Some(transcript_path),
        })
        .await
        .unwrap();

    runtime
        .process_agent_event(AgentEvent::TurnStarted {
            cli: AgentCli::Omp,
            pid: 3001,
            source: Some(TurnSource::Voice),
        })
        .await
        .unwrap();

    let ev = runtime
        .process_agent_event(AgentEvent::TurnCompleted {
            cli: AgentCli::Omp,
            pid: 3001,
            kitty_focused: Some(false),
            error: None,
            canceled: false,
            session_id: None,
        })
        .await
        .unwrap();

    match ev {
        Some(RuntimeEvent::AttentionEnqueued { item }) => {
            assert!(
                item.summary.contains("Patched JWT expiry check"),
                "expected transcript text in summary, got: {}",
                item.summary
            );
        }
        other => panic!("expected AttentionEnqueued, got {other:?}"),
    }
    let agent = store.list_agents(false).unwrap().into_iter().next().unwrap();
    assert!(
        agent
            .last_summary
            .as_deref()
            .is_some_and(|s| s.contains("Patched JWT expiry check"))
    );
}

#[tokio::test]
async fn omp_turn_completed_with_unknown_focus_queries_kitty_windows() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = AppConfig::from_map(&Default::default()).unwrap();
    cfg.socket_path = tmp.path().join("hs.sock");
    cfg.summarizer_api_key = None;
    let store = Arc::new(Store::open_in_memory().unwrap());
    let backend = Arc::new(FakeAgentBackend::default());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));

    runtime
        .process_agent_event(AgentEvent::Registered {
            cli: AgentCli::Omp,
            pid: 4001,
            proc_start_time: Some(88),
            cwd: PathBuf::from("/tmp/repo-omp"),
            kitty_socket: Some("unix:/tmp/kitty-omp".into()),
            kitty_window_id: Some(42),
            session_id: Some("sess-omp".into()),
            title: Some("OmpAgent".into()),
            transcript_path: None,
        })
        .await
        .unwrap();
    let agent_id = store.list_agents(false).unwrap()[0].id.clone();
    backend.set_agent_focused(&agent_id, true);

    // Focused window with kitty_focused: None -> unified AttentionEnqueued (no is_agent_focused IPC)
    runtime
        .process_agent_event(AgentEvent::TurnStarted {
            cli: AgentCli::Omp,
            pid: 4001,
            source: Some(TurnSource::Keyboard),
        })
        .await
        .unwrap();
    let ev_focused = runtime
        .process_agent_event(AgentEvent::TurnCompleted {
            cli: AgentCli::Omp,
            pid: 4001,
            kitty_focused: None,
            error: None,
            canceled: false,
            session_id: None,
        })
        .await
        .unwrap();
    assert!(
        matches!(ev_focused, Some(RuntimeEvent::AttentionEnqueued { .. })),
        "expected AttentionEnqueued for focused omp window, got {ev_focused:?}"
    );
    assert!(store.list_orchestrator_messages(10).unwrap().is_empty());
    let att_after_focused = store.list_attention().unwrap();
    assert_eq!(att_after_focused.len(), 1);
    assert_eq!(att_after_focused[0].reason, AttentionReason::Completed);

    // Unfocused window with kitty_focused: None -> AttentionEnqueued
    backend.set_agent_focused(&agent_id, false);
    runtime
        .process_agent_event(AgentEvent::TurnStarted {
            cli: AgentCli::Omp,
            pid: 4001,
            source: Some(TurnSource::Keyboard),
        })
        .await
        .unwrap();
    let ev_unfocused = runtime
        .process_agent_event(AgentEvent::TurnCompleted {
            cli: AgentCli::Omp,
            pid: 4001,
            kitty_focused: None,
            error: None,
            canceled: false,
            session_id: None,
        })
        .await
        .unwrap();
    assert!(
        matches!(ev_unfocused, Some(RuntimeEvent::AttentionEnqueued { .. })),
        "expected AttentionEnqueued for unfocused omp window, got {ev_unfocused:?}"
    );
    assert_eq!(store.list_attention().unwrap().len(), 1);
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
async fn registered_event_resolves_git_metadata_and_preserves_canonical_repo_path() {
    let (runtime, _transport, store) = make_runtime();
    let dir = tempfile::tempdir().unwrap();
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
    run_git(&main_repo, &["worktree", "add", "-b", "agent/reg-1", &wt_str]);

    let canonical_main = std::fs::canonicalize(&main_repo).unwrap();
    let canonical_wt = std::fs::canonicalize(&linked_wt).unwrap();

    // 1. Registering a new agent inside a linked worktree resolves main repo_path, worktree_path, and branch.
    runtime
        .process_agent_event(AgentEvent::Registered {
            cli: AgentCli::Omp,
            pid: 5001,
            proc_start_time: Some(101),
            cwd: linked_wt.clone(),
            kitty_socket: Some("unix:/tmp/kitty-1".into()),
            kitty_window_id: Some(51),
            session_id: Some("sess-reg-1".into()),
            title: Some("RegWt".into()),
            transcript_path: None,
        })
        .await
        .unwrap();

    let w1 = store
        .list_agents(false)
        .unwrap()
        .into_iter()
        .find(|w| w.pid == 5001)
        .unwrap();
    assert_eq!(w1.repo_path, canonical_main);
    assert_eq!(w1.worktree_path, Some(canonical_wt.clone()));
    assert_eq!(w1.branch_name.as_deref(), Some("agent/reg-1"));

    // 2. Updating an existing agent (e.g. spawned with canonical repo_path) from its linked worktree
    // MUST preserve canonical main repo_path and update worktree_path/branch_name.
    runtime
        .process_agent_event(AgentEvent::Registered {
            cli: AgentCli::Omp,
            pid: 5001,
            proc_start_time: Some(101),
            cwd: linked_wt.join("subdir_that_does_not_exist_falls_back_or_wt"),
            kitty_socket: Some("unix:/tmp/kitty-1".into()),
            kitty_window_id: Some(51),
            session_id: Some("sess-reg-1b".into()),
            title: Some("RegWt".into()),
            transcript_path: None,
        })
        .await
        .unwrap();

    let w1_after_nonexistent = store.get_agent(&w1.id).unwrap().unwrap();
    assert_eq!(w1_after_nonexistent.repo_path, canonical_main);
    assert_eq!(w1_after_nonexistent.worktree_path, Some(canonical_wt.clone()));
    assert_eq!(
        w1_after_nonexistent.branch_name.as_deref(),
        Some("agent/reg-1")
    );

    // 3. Re-registering with the actual linked worktree cwd still keeps canonical repo_path.
    runtime
        .process_agent_event(AgentEvent::Registered {
            cli: AgentCli::Omp,
            pid: 5001,
            proc_start_time: Some(101),
            cwd: linked_wt,
            kitty_socket: Some("unix:/tmp/kitty-1".into()),
            kitty_window_id: Some(51),
            session_id: Some("sess-reg-1c".into()),
            title: Some("RegWt".into()),
            transcript_path: None,
        })
        .await
        .unwrap();

    let w1_after_wt = store.get_agent(&w1.id).unwrap().unwrap();
    assert_eq!(w1_after_wt.repo_path, canonical_main);
    assert_eq!(w1_after_wt.worktree_path, Some(canonical_wt));
    assert_eq!(w1_after_wt.branch_name.as_deref(), Some("agent/reg-1"));

    // 4. Registering a new agent inside main checkout sets worktree_path = None and branch_name = Some("main").
    runtime
        .process_agent_event(AgentEvent::Registered {
            cli: AgentCli::Agy,
            pid: 5002,
            proc_start_time: Some(202),
            cwd: main_repo,
            kitty_socket: Some("unix:/tmp/kitty-1".into()),
            kitty_window_id: Some(52),
            session_id: Some("sess-reg-2".into()),
            title: Some("RegMain".into()),
            transcript_path: None,
        })
        .await
        .unwrap();

    let w2 = store
        .list_agents(false)
        .unwrap()
        .into_iter()
        .find(|w| w.pid == 5002)
        .unwrap();
    assert_eq!(w2.repo_path, canonical_main);
    assert_eq!(w2.worktree_path, None);
    assert_eq!(w2.branch_name.as_deref(), Some("main"));
}

#[tokio::test]
async fn drain_attention_queue_embeds_all_questions_in_confirm_next_prompt() {
    use hypersession_core::{QuestionItem, QuestionOption};

    let (runtime, _transport, store) = make_runtime();
    runtime
        .process_agent_event(AgentEvent::Registered {
            cli: AgentCli::Agy,
            pid: 9001,
            proc_start_time: Some(99),
            cwd: PathBuf::from("/tmp/mq"),
            kitty_socket: Some("unix:/tmp/kitty-1".into()),
            kitty_window_id: Some(91),
            session_id: Some("sess-mq".into()),
            title: Some("MultiQ".into()),
            transcript_path: None,
        })
        .await
        .unwrap();

    let pq = PendingQuestion {
        request_id: "mq-att".into(),
        question: "First?".into(),
        options: vec![
            QuestionOption {
                id: "a".into(),
                label: "Alpha".into(),
                description: None,
                selected: false,
            },
            QuestionOption {
                id: "b".into(),
                label: "Beta".into(),
                description: None,
                selected: false,
            },
        ],
        multi_select: false,
        questions: vec![
            QuestionItem {
                id: None,
                header: Some("H1".into()),
                question: "First?".into(),
                options: vec![
                    QuestionOption {
                        id: "a".into(),
                        label: "Alpha".into(),
                        description: None,
                        selected: false,
                    },
                    QuestionOption {
                        id: "b".into(),
                        label: "Beta".into(),
                        description: None,
                        selected: false,
                    },
                ],
                multi_select: false,
                recommended: Some(0),
            },
            QuestionItem {
                id: None,
                header: Some("H2".into()),
                question: "Second?".into(),
                options: vec![
                    QuestionOption {
                        id: "x".into(),
                        label: "Xray".into(),
                        description: None,
                        selected: false,
                    },
                    QuestionOption {
                        id: "y".into(),
                        label: "Yankee".into(),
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
    };

    runtime
        .process_agent_event(AgentEvent::NeedsInput {
            cli: AgentCli::Agy,
            pid: 9001,
            question: pq,
        })
        .await
        .unwrap();

    let (_decision, prompt) = runtime.drain_attention_queue().await.unwrap();
    let prompt = prompt.expect("expected focus_next prompt");
    assert!(prompt.contains("[PULL_FOCUS_NEXT]"), "{prompt}");
    assert!(prompt.contains("Q1/2 [active]: [H1] First?"), "{prompt}");
    assert!(prompt.contains("1. Alpha (Recommended)"), "{prompt}");
    assert!(prompt.contains("Q2/2 [multi-select]: [H2] Second?"), "{prompt}");
    assert!(prompt.contains("2. Yankee"), "{prompt}");
    assert!(!store.list_attention().unwrap().is_empty());
}

#[test]
fn runtime_status_and_snapshot_derive_counts_atomically_from_agents() {
    let (runtime, _backend, store) = make_runtime();

    let mut waiting = hypersession_core::test_support::sample_agent("w-wait", AgentCli::Omp, 4001);
    waiting.status = AgentStatus::NeedsInput;
    waiting.last_summary = Some("Need input".into());
    let mut running = hypersession_core::test_support::sample_agent("w-run", AgentCli::Agy, 4002);
    running.status = AgentStatus::Running;
    let mut archived = hypersession_core::test_support::sample_agent("w-arch", AgentCli::Omp, 4003);
    archived.status = AgentStatus::Archived;

    store.upsert_agent(&waiting).unwrap();
    store.upsert_agent(&running).unwrap();
    store.upsert_agent(&archived).unwrap();
    store.set_focus(Some("w-wait")).unwrap();

    let status = runtime.status();
    let snap = runtime.snapshot();
    assert_eq!(status.focused_agent_id.as_deref(), Some("w-wait"));
    assert_eq!(status.agent_count, 2);
    assert_eq!(status.attention_count, 1);
    assert_eq!(snap.status.agent_count, snap.agents.len());
    assert_eq!(snap.status.attention_count, snap.attention.len());
    assert_eq!(snap.attention[0].agent_id, "w-wait");
}

async fn spawn_mock_summarizer(
    status: &'static str,
    summary: &'static str,
    needs_from_user: Option<&'static str>,
) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let body = serde_json::json!({
        "choices": [{
            "message": {
                "content": serde_json::json!({
                    "status": status,
                    "summary": summary,
                    "needs_from_user": needs_from_user,
                }).to_string()
            }
        }]
    })
    .to_string();

    tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                match stream.read(&mut tmp).await {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&tmp[..n]);
                        let s = String::from_utf8_lossy(&buf);
                        if let Some(header_end) = s.find("\r\n\r\n") {
                            let content_len = s[..header_end]
                                .lines()
                                .find_map(|line| {
                                    let (k, v) = line.split_once(':')?;
                                    if k.eq_ignore_ascii_case("content-length") {
                                        v.trim().parse::<usize>().ok()
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(0);
                            if buf.len() >= header_end + 4 + content_len {
                                break;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });

    format!("http://{addr}/v1/chat/completions")
}

fn make_runtime_with_summarizer(api_url: String) -> (Arc<DaemonRuntime>, Arc<FakeAgentBackend>, Arc<Store>) {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = AppConfig::from_map(&Default::default()).unwrap();
    cfg.socket_path = tmp.path().join("hs.sock");
    cfg.summarizer_api_url = api_url;
    cfg.summarizer_api_key = Some("sk-test-t61".into());
    cfg.summarizer_model = "test-model".into();
    let store = Arc::new(Store::open_in_memory().unwrap());
    let backend = Arc::new(FakeAgentBackend::default());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));
    (runtime, backend, store)
}

#[tokio::test]
async fn turn_completed_aligns_agent_status_with_summarizer_classification() {
    // 1. Summarizer classifies clean TurnCompleted as needs_input
    let url = spawn_mock_summarizer(
        "needs_input",
        "Waiting for DB migration confirmation.",
        Some("Confirm migration target?"),
    )
    .await;
    let (runtime, _backend, store) = make_runtime_with_summarizer(url);

    let mut agent = hypersession_core::test_support::sample_agent("a-needs", AgentCli::Omp, 5001);
    agent.status = AgentStatus::Running;
    store.upsert_agent(&agent).unwrap();

    let ev = runtime
        .process_agent_event(AgentEvent::TurnCompleted {
            cli: AgentCli::Omp,
            pid: 5001,
            kitty_focused: Some(true),
            error: None,
            canceled: false,
            session_id: None,
        })
        .await
        .unwrap();

    let persisted = store.get_agent("a-needs").unwrap().unwrap();
    assert_eq!(persisted.status, AgentStatus::NeedsInput);
    assert_eq!(
        persisted.last_summary.as_deref(),
        Some("Waiting for DB migration confirmation.")
    );
    assert_eq!(
        persisted.needs_from_user.as_deref(),
        Some("Confirm migration target?")
    );
    match ev {
        Some(RuntimeEvent::AttentionEnqueued { item }) => {
            assert_eq!(item.agent_id, "a-needs");
            assert_eq!(item.reason, AttentionReason::NeedsInput);
            assert_eq!(item.summary, "Waiting for DB migration confirmation.");
            assert_eq!(
                item.needs_from_user.as_deref(),
                Some("Confirm migration target?")
            );
            assert_eq!(
                Some(item.created_at.as_str()),
                persisted.attention_since.as_deref()
            );
            assert_eq!(item.updated_at, persisted.updated_at);
        }
        other => panic!("expected AttentionEnqueued(NeedsInput), got {other:?}"),
    }

    // 2. Summarizer classifies clean TurnCompleted as failed
    let url = spawn_mock_summarizer(
        "failed",
        "Test suite exited with 3 failures.",
        Some("Check failing assertions."),
    )
    .await;
    let (runtime, _backend, store) = make_runtime_with_summarizer(url);

    let mut agent = hypersession_core::test_support::sample_agent("a-fail", AgentCli::Omp, 5002);
    agent.status = AgentStatus::Running;
    store.upsert_agent(&agent).unwrap();

    let ev = runtime
        .process_agent_event(AgentEvent::TurnCompleted {
            cli: AgentCli::Omp,
            pid: 5002,
            kitty_focused: Some(false),
            error: None,
            canceled: false,
            session_id: None,
        })
        .await
        .unwrap();

    let persisted = store.get_agent("a-fail").unwrap().unwrap();
    assert_eq!(persisted.status, AgentStatus::Failed);
    match ev {
        Some(RuntimeEvent::AttentionEnqueued { item }) => {
            assert_eq!(item.reason, AttentionReason::Failed);
            assert_eq!(
                Some(item.created_at.as_str()),
                persisted.attention_since.as_deref()
            );
        }
        other => panic!("expected AttentionEnqueued(Failed), got {other:?}"),
    }
}

async fn spawn_gated_mock_summarizer(
    status: &'static str,
    summary: &'static str,
    needs_from_user: Option<&'static str>,
) -> (
    String,
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let body = serde_json::json!({
        "choices": [{
            "message": {
                "content": serde_json::json!({
                    "status": status,
                    "summary": summary,
                    "needs_from_user": needs_from_user,
                }).to_string()
            }
        }]
    })
    .to_string();

    tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                match stream.read(&mut tmp).await {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&tmp[..n]);
                        let s = String::from_utf8_lossy(&buf);
                        if let Some(header_end) = s.find("\r\n\r\n") {
                            let content_len = s[..header_end]
                                .lines()
                                .find_map(|line| {
                                    let (k, v) = line.split_once(':')?;
                                    if k.eq_ignore_ascii_case("content-length") {
                                        v.trim().parse::<usize>().ok()
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(0);
                            if buf.len() >= header_end + 4 + content_len {
                                break;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            let _ = started_tx.send(());
            let _ = release_rx.await;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });

    (format!("http://{addr}/v1/chat/completions"), started_rx, release_tx)
}

#[tokio::test]
async fn turn_completed_stale_summary_discarded_after_turn_started() {
    let (url, started_rx, release_tx) = spawn_gated_mock_summarizer(
        "needs_input",
        "Stale summary from previous turn.",
        Some("Stale question?"),
    )
    .await;
    let (runtime, _backend, store) = make_runtime_with_summarizer(url);
    let mut rx = runtime.subscribe_events();

    let mut agent = hypersession_core::test_support::sample_agent("race-turn", AgentCli::Omp, 6001);
    agent.status = AgentStatus::Running;
    agent.last_summary = Some("Current summary.".into());
    store.upsert_agent(&agent).unwrap();

    let rt = runtime.clone();
    let task = tokio::spawn(async move {
        rt.process_agent_event(AgentEvent::TurnCompleted {
            cli: AgentCli::Omp,
            pid: 6001,
            kitty_focused: Some(false),
            error: None,
            canceled: false,
            session_id: None,
        })
        .await
    });

    // Wait until the summarizer HTTP call is in flight.
    started_rx.await.unwrap();

    // Start a new turn while summarization is still running.
    runtime
        .process_agent_event(AgentEvent::TurnStarted {
            cli: AgentCli::Omp,
            pid: 6001,
            source: Some(TurnSource::Keyboard),
        })
        .await
        .unwrap();

    // Now let the stale summarizer response complete.
    let _ = release_tx.send(());
    let ev = task.await.unwrap().unwrap();

    assert_eq!(ev, None, "stale summarization must not emit any event");
    assert!(
        rx.try_recv().is_err(),
        "stale summarization must not broadcast AttentionEnqueued"
    );
    let persisted = store.get_agent("race-turn").unwrap().unwrap();
    assert_eq!(persisted.status, AgentStatus::Running);
    assert_eq!(persisted.last_summary.as_deref(), Some("Current summary."));
    assert!(persisted.needs_from_user.is_none());
    assert!(store.list_attention().unwrap().is_empty());
}

#[tokio::test]
async fn turn_completed_explicit_error_cannot_be_downgraded_by_summarizer() {
    let url = spawn_mock_summarizer("completed", "Everything looked fine.", None).await;
    let (runtime, _backend, store) = make_runtime_with_summarizer(url);

    let mut agent = hypersession_core::test_support::sample_agent("a-err", AgentCli::Omp, 5003);
    agent.status = AgentStatus::Running;
    store.upsert_agent(&agent).unwrap();

    let ev = runtime
        .process_agent_event(AgentEvent::TurnCompleted {
            cli: AgentCli::Omp,
            pid: 5003,
            kitty_focused: Some(true),
            error: Some("process crashed with SIGSEGV".into()),
            canceled: false,
            session_id: None,
        })
        .await
        .unwrap();

    let persisted = store.get_agent("a-err").unwrap().unwrap();
    assert_eq!(persisted.status, AgentStatus::Failed);
    match ev {
        Some(RuntimeEvent::AttentionEnqueued { item }) => {
            assert_eq!(item.reason, AttentionReason::Failed);
            assert_eq!(
                Some(item.created_at.as_str()),
                persisted.attention_since.as_deref()
            );
        }
        other => panic!("expected AttentionEnqueued(Failed), got {other:?}"),
    }
}

#[tokio::test]
async fn turn_completed_stale_summary_discarded_after_dispatch_to_agent() {
    let (url, started_rx, release_tx) = spawn_gated_mock_summarizer(
        "failed",
        "Stale failure summary.",
        Some("Stale error action."),
    )
    .await;
    let (runtime, _backend, store) = make_runtime_with_summarizer(url);
    let mut rx = runtime.subscribe_events();

    let mut agent = hypersession_core::test_support::sample_agent("race-dispatch", AgentCli::Omp, 6002);
    agent.status = AgentStatus::Running;
    agent.last_summary = Some("Previous summary.".into());
    store.upsert_agent(&agent).unwrap();

    let rt = runtime.clone();
    let task = tokio::spawn(async move {
        rt.process_agent_event(AgentEvent::TurnCompleted {
            cli: AgentCli::Omp,
            pid: 6002,
            kitty_focused: Some(false),
            error: None,
            canceled: false,
            session_id: None,
        })
        .await
    });

    started_rx.await.unwrap();

    runtime
        .dispatch_to_agent(
            Some("race-dispatch"),
            "Run cargo test again",
            hypersession_core::DispatchMode::Steer,
        )
        .await
        .unwrap();

    let _ = release_tx.send(());
    let ev = task.await.unwrap().unwrap();

    assert_eq!(ev, None);
    assert!(rx.try_recv().is_err());
    let persisted = store.get_agent("race-dispatch").unwrap().unwrap();
    assert_eq!(persisted.status, AgentStatus::Running);
    assert_eq!(
        persisted.last_summary.as_deref(),
        Some("Previous summary.")
    );
    assert!(persisted.needs_from_user.is_none());
    assert!(store.list_attention().unwrap().is_empty());
}

#[tokio::test]
async fn needs_input_stale_summary_discarded_after_question_answered() {
    let (url, started_rx, release_tx) = spawn_gated_mock_summarizer(
        "needs_input",
        "Stale question summary.",
        Some("Stale question?"),
    )
    .await;
    let (runtime, _backend, store) = make_runtime_with_summarizer(url);
    let mut rx = runtime.subscribe_events();

    let mut agent = hypersession_core::test_support::sample_agent("race-needs", AgentCli::Omp, 6003);
    agent.status = AgentStatus::Running;
    agent.last_summary = Some("Working on auth.".into());
    store.upsert_agent(&agent).unwrap();

    let rt = runtime.clone();
    let task = tokio::spawn(async move {
        rt.process_agent_event(AgentEvent::NeedsInput {
            cli: AgentCli::Omp,
            pid: 6003,
            question: PendingQuestion {
                request_id: "q-race".into(),
                question: "Use JWT?".into(),
                options: Vec::new(),
                multi_select: false,
                questions: Vec::new(),
                current_index: 0,
                answered: Vec::new(),
                raw_html: None,
                created_at: "2026-12-25T00:00:00Z".into(),
            },
        })
        .await
    });

    started_rx.await.unwrap();

    runtime
        .process_agent_event(AgentEvent::QuestionAnswered {
            cli: AgentCli::Omp,
            pid: 6003,
            answer: None,
        })
        .await
        .unwrap();

    let _ = release_tx.send(());
    let ev = task.await.unwrap().unwrap();

    assert_eq!(ev, None);
    assert!(rx.try_recv().is_err());
    let persisted = store.get_agent("race-needs").unwrap().unwrap();
    assert_eq!(persisted.status, AgentStatus::Running);
    assert_eq!(persisted.last_summary.as_deref(), Some("Working on auth."));
    assert!(persisted.needs_from_user.is_none());
    assert!(persisted.pending_question.is_none());
    assert!(store.list_attention().unwrap().is_empty());
}

#[tokio::test]
async fn in_flight_summary_discarded_when_agent_archived_or_interrupted() {
    for (id, pid, clean, expected_status) in [
        ("race-arch", 6004, true, AgentStatus::Archived),
        ("race-intr", 6005, false, AgentStatus::Interrupted),
    ] {
        let (url, started_rx, release_tx) = spawn_gated_mock_summarizer(
            "completed",
            "Stale completion after shutdown.",
            None,
        )
        .await;
        let (runtime, _backend, store) = make_runtime_with_summarizer(url);
        let mut rx = runtime.subscribe_events();

        let mut agent = hypersession_core::test_support::sample_agent(id, AgentCli::Omp, pid);
        agent.status = AgentStatus::Running;
        agent.last_summary = Some("Before shutdown.".into());
        store.upsert_agent(&agent).unwrap();

        let rt = runtime.clone();
        let task = tokio::spawn(async move {
            rt.process_agent_event(AgentEvent::TurnCompleted {
                cli: AgentCli::Omp,
                pid,
                kitty_focused: Some(false),
                error: None,
                canceled: false,
                session_id: None,
            })
            .await
        });

        started_rx.await.unwrap();

        runtime
            .process_agent_event(AgentEvent::Shutdown {
                cli: AgentCli::Omp,
                pid,
                clean,
            })
            .await
            .unwrap();

        let _ = release_tx.send(());
        let ev = task.await.unwrap().unwrap();

        assert_eq!(ev, None);
        assert!(rx.try_recv().is_err());
        let persisted = store.get_agent(id).unwrap().unwrap();
        assert_eq!(persisted.status, expected_status);
        assert_eq!(persisted.last_summary.as_deref(), Some("Before shutdown."));
    }
}
