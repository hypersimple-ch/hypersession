use hypersession_core::{
    Agent, AgentCli, AgentStatus, AttentionReason, PendingQuestion, QuestionOption, Store,
    TurnBoundaryDecision, agent_priority_rank, cmp_agents_by_attention_priority,
    evaluate_turn_boundary, format_silent_context_sync, format_turn_boundary_prompt,
};
use std::path::PathBuf;

fn seed_agent(store: &Store, id: &str, name: &str, pid: u32, status: AgentStatus) {
    let now = "2026-12-24T00:00:00Z".to_string();
    store
        .upsert_agent(&Agent {
            id: id.into(),
            cli: AgentCli::Agy,
            name: name.into(),
            adopted: true,
            pid,
            proc_start_time: Some(pid as u64),
            kitty_socket: Some("unix:/tmp/kitty-1".into()),
            kitty_window_id: Some(pid as u64),
            session_id: None,
            session_name: Some(format!("{name} session")),
            transcript_path: None,
            repo_path: PathBuf::from(format!("/tmp/projects/{name}")),
            worktree_path: None,
            branch_name: Some(format!("agent/{id}")),
            model: None,
            status,
            previous_status: None,
            attention_since: None,
            last_summary: Some(format!("{name} latest summary")),
            needs_from_user: None,
            pending_question: None,
            last_turn_source: None,
            last_cursor: None,
            created_at: now.clone(),
            updated_at: now,
        })
        .unwrap();
}

fn make_test_agent(
    id: &str,
    status: AgentStatus,
    attention_since: Option<&str>,
    created_at: &str,
) -> Agent {
    Agent {
        id: id.into(),
        cli: AgentCli::Agy,
        name: id.into(),
        adopted: true,
        pid: 100,
        proc_start_time: None,
        kitty_socket: None,
        kitty_window_id: None,
        session_id: None,
        session_name: None,
        transcript_path: None,
        repo_path: PathBuf::from("/tmp/repo"),
        worktree_path: None,
        branch_name: None,
        model: None,
        status,
        previous_status: None,
        attention_since: attention_since.map(Into::into),
        last_summary: None,
        needs_from_user: None,
        pending_question: None,
        last_turn_source: None,
        last_cursor: None,
        created_at: created_at.into(),
        updated_at: created_at.into(),
    }
}

#[test]
fn evaluate_turn_boundary_handles_zero_one_and_many_waiting_agents() {
    let store = Store::open_in_memory().unwrap();
    seed_agent(&store, "w1", "Auth", 101, AgentStatus::Running);
    seed_agent(&store, "w2", "Nav", 102, AgentStatus::Completed);
    seed_agent(&store, "w3", "Worker", 103, AgentStatus::Running);
    let mut w2 = store.get_agent("w2").unwrap().unwrap();
    w2.last_summary = Some("Nav finished earlier".into());
    w2.needs_from_user = Some("Review Nav".into());
    w2.updated_at = "2026-12-24T00:00:00Z".into();
    store.upsert_agent(&w2).unwrap();
    store.set_focus(Some("w2")).unwrap();

    // Focused Agent (w2) is queued, w1 and w3 are Running -> 0 other candidates.
    let d0 = evaluate_turn_boundary(&store).unwrap();
    match &d0 {
        TurnBoundaryDecision::None {
            running_agents,
            focused_agent_waiting,
            focused_agent,
        } => {
            assert!(focused_agent_waiting);
            assert_eq!(
                focused_agent.as_ref().map(|c| c.agent_id.as_str()),
                Some("w2")
            );
            assert_eq!(running_agents.len(), 2);
            let worker = running_agents.iter().find(|r| r.agent_id == "w3").unwrap();
            assert_eq!(worker.project_name, "Worker");
            assert_eq!(worker.session_name.as_deref(), Some("Worker session"));
            assert_eq!(worker.branch_name.as_deref(), Some("agent/w3"));
        }
        other => panic!("expected None, got {other:?}"),
    }
    let prompt0 = format_turn_boundary_prompt(&d0).unwrap();
    assert!(prompt0.contains("Worker"));
    assert!(prompt0.contains("Nav"));
    // Focused agent remains in the Attention Queue.
    assert_eq!(store.list_attention().unwrap().len(), 1);
    assert_eq!(store.get_focus().unwrap().as_deref(), Some("w2"));

    // Transition w1 to NeedsInput with a structured pending question -> 1 other candidate (w2 excluded).
    let mut w1 = store.get_agent("w1").unwrap().unwrap();
    w1.status = AgentStatus::NeedsInput;
    w1.last_summary = Some("Waiting for OAuth mode".into());
    w1.needs_from_user = Some("Pick PKCE or implicit".into());
    w1.updated_at = "2026-12-24T00:00:01Z".into();
    w1.pending_question = Some(PendingQuestion {
        request_id: "q1".into(),
        question: "Pick OAuth mode".into(),
        options: vec![
            QuestionOption {
                id: "pkce".into(),
                label: "PKCE".into(),
                description: None,
                selected: false,
            },
            QuestionOption {
                id: "implicit".into(),
                label: "Implicit".into(),
                description: None,
                selected: false,
            },
        ],
        multi_select: false,
        questions: Vec::new(),
        current_index: 0,
        answered: Vec::new(),
        raw_html: None,
        created_at: "2026-12-24T00:00:01Z".into(),
    });
    store.upsert_agent(&w1).unwrap();
    let d1 = evaluate_turn_boundary(&store).unwrap();
    match &d1 {
        TurnBoundaryDecision::FocusNext { candidate } => {
            assert_eq!(candidate.agent_id, "w1");
            assert_eq!(candidate.agent_name, "Auth");
            assert_eq!(candidate.session_name.as_deref(), Some("Auth session"));
            assert_eq!(candidate.project_name, "Auth");
            assert_eq!(candidate.branch_name.as_deref(), Some("agent/w1"));
            assert_eq!(candidate.reason, AttentionReason::NeedsInput);
            assert_eq!(candidate.summary, "Waiting for OAuth mode");
            assert_eq!(
                candidate.needs_from_user.as_deref(),
                Some("Pick PKCE or implicit")
            );
            let pq = candidate.pending_question.as_ref().unwrap();
            assert_eq!(pq.text, "Pick OAuth mode");
            assert_eq!(pq.options, vec!["PKCE", "Implicit"]);
            assert!(!pq.multi_select);
            assert_eq!(pq.remaining_count, 1);
            assert_eq!(pq.total_questions, 1);
        }
        other => panic!("expected FocusNext, got {other:?}"),
    }
    assert_eq!(store.list_attention().unwrap().len(), 2);
    let prompt1 = format_turn_boundary_prompt(&d1).unwrap();
    assert!(prompt1.contains("Auth"));
    assert!(prompt1.contains("needs_input"));
    assert!(prompt1.contains("Pick PKCE or implicit"));
    assert!(prompt1.contains("Pick OAuth mode"));

    // Clear Focus -> now both w1 (Completed) and w2 (Failed) are candidates -> FocusNext picks highest-priority (Failed).
    store.set_focus(None).unwrap();
    w1.status = AgentStatus::Completed;
    w1.last_summary = Some("OAuth flow done".into());
    w1.needs_from_user = None;
    w1.pending_question = None;
    w1.updated_at = "2026-12-24T00:00:02Z".into();
    store.upsert_agent(&w1).unwrap();
    w2.status = AgentStatus::Failed;
    w2.last_summary = Some("CSS build failed".into());
    w2.needs_from_user = Some("Retry build?".into());
    w2.updated_at = "2026-12-24T00:00:03Z".into();
    store.upsert_agent(&w2).unwrap();
    let d2 = evaluate_turn_boundary(&store).unwrap();
    match &d2 {
        TurnBoundaryDecision::FocusNext { candidate } => {
            // Urgency ordering: Failed (w2) before Completed (w1).
            assert_eq!(candidate.agent_id, "w2");
            assert_eq!(candidate.reason, AttentionReason::Failed);
        }
        other => panic!("expected FocusNext, got {other:?}"),
    }
    assert_eq!(store.list_attention().unwrap().len(), 2);
    let prompt2 = format_turn_boundary_prompt(&d2).unwrap();
    assert!(prompt2.contains("[PULL_FOCUS_NEXT]"));
    assert!(!prompt2.contains("[PULL_BRIEFING]"));
    assert!(prompt2.contains("Nav"));
    assert!(prompt2.contains("CSS build failed"));
    assert!(prompt2.contains("Retry build?"));

    let sync = format_silent_context_sync("Nav", "Fixed padding", None);
    assert!(sync.contains("Nav"));
    assert!(sync.contains("Fixed padding"));
}

#[test]
fn cmp_agents_by_attention_priority_orders_tiers_and_breaks_ties_deterministically() {
    assert_eq!(agent_priority_rank(AgentStatus::NeedsInput), 0);
    assert_eq!(agent_priority_rank(AgentStatus::Failed), 1);
    assert_eq!(agent_priority_rank(AgentStatus::Interrupted), 2);
    assert_eq!(agent_priority_rank(AgentStatus::Completed), 3);
    assert_eq!(agent_priority_rank(AgentStatus::Running), 4);
    assert_eq!(agent_priority_rank(AgentStatus::Idle), 5);
    assert_eq!(agent_priority_rank(AgentStatus::Archived), 6);

    let mut agents = vec![
        make_test_agent("idle-b", AgentStatus::Idle, Some("2026-12-25T00:00:05Z"), "2026-12-25T00:00:01Z"),
        make_test_agent("idle-a", AgentStatus::Idle, Some("2026-12-25T00:00:02Z"), "2026-12-25T00:00:09Z"),
        make_test_agent("run-b", AgentStatus::Running, None, "2026-12-25T00:00:02Z"),
        make_test_agent("run-a", AgentStatus::Running, None, "2026-12-25T00:00:01Z"),
        make_test_agent("comp-2", AgentStatus::Completed, Some("2026-12-25T00:00:04Z"), "2026-12-25T00:00:01Z"),
        make_test_agent("comp-1", AgentStatus::Completed, Some("2026-12-25T00:00:03Z"), "2026-12-25T00:00:01Z"),
        make_test_agent("int-1", AgentStatus::Interrupted, Some("2026-12-25T00:00:01Z"), "2026-12-25T00:00:01Z"),
        make_test_agent("fail-1", AgentStatus::Failed, Some("2026-12-25T00:00:01Z"), "2026-12-25T00:00:01Z"),
        make_test_agent("in-b", AgentStatus::NeedsInput, Some("2026-12-25T00:00:05Z"), "2026-12-25T00:00:01Z"),
        make_test_agent("in-a", AgentStatus::NeedsInput, Some("2026-12-25T00:00:05Z"), "2026-12-25T00:00:01Z"),
    ];
    agents.sort_by(cmp_agents_by_attention_priority);
    let ids: Vec<&str> = agents.iter().map(|a| a.id.as_str()).collect();
    assert_eq!(
        ids,
        vec![
            "in-a", "in-b", "fail-1", "int-1", "comp-1", "comp-2", "run-a", "run-b", "idle-a",
            "idle-b",
        ]
    );
}
