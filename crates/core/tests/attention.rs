use hypersession_core::{
    AttentionItem, AttentionReason, PendingQuestion, QuestionOption, Store, TurnBoundaryDecision,
    Agent, AgentCli, AgentStatus, evaluate_turn_boundary, format_silent_context_sync,
    format_turn_boundary_prompt,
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

fn attention_item(id: &str, agent_id: &str, name: &str, reason: AttentionReason, summary: &str, needs: Option<&str>, ts: &str) -> AttentionItem {
    AttentionItem {
        id: id.into(),
        agent_id: agent_id.into(),
        agent_name: name.into(),
        reason,
        summary: summary.into(),
        needs_from_user: needs.map(Into::into),
        created_at: ts.into(),
        updated_at: ts.into(),
    }
}

#[test]
fn evaluate_turn_boundary_handles_zero_one_and_many_waiting_agents() {
    let store = Store::open_in_memory().unwrap();
    seed_agent(&store, "w1", "Auth", 101, AgentStatus::NeedsInput);
    seed_agent(&store, "w2", "Nav", 102, AgentStatus::Completed);
    seed_agent(&store, "w3", "Worker", 103, AgentStatus::Running);
    store.set_focus(Some("w2")).unwrap();

    // Focused Agent (w2) is queued, w1 is NOT queued, w3 is Running -> 0 other candidates.
    store
        .upsert_attention(&attention_item(
            "a0",
            "w2",
            "Nav",
            AttentionReason::Completed,
            "Nav finished earlier",
            Some("Review Nav"),
            "2026-12-24T00:00:00Z",
        ))
        .unwrap();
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
            assert_eq!(running_agents.len(), 1);
            assert_eq!(running_agents[0].agent_id, "w3");
            assert_eq!(running_agents[0].project_name, "Worker");
            assert_eq!(running_agents[0].session_name.as_deref(), Some("Worker session"));
            assert_eq!(running_agents[0].branch_name.as_deref(), Some("agent/w3"));
        }
        other => panic!("expected None, got {other:?}"),
    }
    let prompt0 = format_turn_boundary_prompt(&d0).unwrap();
    assert!(prompt0.contains("Worker"));
    assert!(prompt0.contains("Nav"));
    // Focused agent remains in the Attention Queue.
    assert_eq!(store.list_attention().unwrap().len(), 1);
    assert_eq!(store.get_focus().unwrap().as_deref(), Some("w2"));

    // Add w1 with a structured pending question -> 1 other candidate (w2 excluded).
    let mut w1 = store.get_agent("w1").unwrap().unwrap();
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
    store
        .upsert_attention(&attention_item(
            "a1",
            "w1",
            "Auth",
            AttentionReason::NeedsInput,
            "Waiting for OAuth mode",
            Some("Pick PKCE or implicit"),
            "2026-12-24T00:00:01Z",
        ))
        .unwrap();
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

    // Clear Focus -> now both w1 (NeedsInput) and w2 (Completed) are candidates -> Briefing ordered by urgency.
    store.set_focus(None).unwrap();
    store
        .upsert_attention(&attention_item(
            "a2",
            "w1",
            "Auth",
            AttentionReason::Completed,
            "OAuth flow done",
            None,
            "2026-12-24T00:00:02Z",
        ))
        .unwrap();
    store
        .upsert_attention(&attention_item(
            "a3",
            "w2",
            "Nav",
            AttentionReason::Failed,
            "CSS build failed",
            Some("Retry build?"),
            "2026-12-24T00:00:03Z",
        ))
        .unwrap();
    let d2 = evaluate_turn_boundary(&store).unwrap();
    match &d2 {
        TurnBoundaryDecision::Briefing { candidates } => {
            assert_eq!(candidates.len(), 2);
            // Urgency ordering: Failed (w2) before Completed (w1).
            assert_eq!(candidates[0].agent_id, "w2");
            assert_eq!(candidates[1].agent_id, "w1");
        }
        other => panic!("expected Briefing, got {other:?}"),
    }
    assert_eq!(store.list_attention().unwrap().len(), 2);
    let prompt2 = format_turn_boundary_prompt(&d2).unwrap();
    assert!(prompt2.contains("[PULL_BRIEFING]"));
    assert!(prompt2.contains("Nav"));
    assert!(prompt2.contains("CSS build failed"));
    assert!(prompt2.contains("Retry build?"));
    assert!(prompt2.contains("Auth"));
    assert!(prompt2.contains("OAuth flow done"));

    let sync = format_silent_context_sync("Nav", "Fixed padding", None);
    assert!(sync.contains("Nav"));
    assert!(sync.contains("Fixed padding"));
}
