use hypersession_core::{
    AttentionItem, AttentionReason, Store, TurnBoundaryDecision, Agent, AgentCli, AgentStatus,
    evaluate_turn_boundary, format_silent_context_sync, format_turn_boundary_prompt,
};
use std::path::PathBuf;

fn seed_agent(store: &Store, id: &str, name: &str, pid: u32) {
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
            session_name: None,
            transcript_path: None,
            repo_path: PathBuf::from("/tmp/repo"),
            worktree_path: None,
            branch_name: None,
            model: None,
            status: AgentStatus::Completed,
            last_summary: None,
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
    seed_agent(&store, "w1", "Auth", 101);
    seed_agent(&store, "w2", "Nav", 102);
    store.set_focus(Some("w2")).unwrap();

    // 0 waiting -> None
    let d0 = evaluate_turn_boundary(&store).unwrap();
    assert_eq!(d0, TurnBoundaryDecision::None);
    assert_eq!(format_turn_boundary_prompt(&d0), None);
    assert_eq!(store.get_focus().unwrap().as_deref(), Some("w2"));

    // 1 waiting -> ConfirmNext, keeps focus unchanged, keeps item queued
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
        TurnBoundaryDecision::ConfirmNext { item } => assert_eq!(item.agent_id, "w1"),
        other => panic!("expected ConfirmNext, got {other:?}"),
    }
    assert_eq!(store.get_focus().unwrap().as_deref(), Some("w2"));
    assert_eq!(store.list_attention().unwrap().len(), 1);
    let prompt1 = format_turn_boundary_prompt(&d1).unwrap();
    assert!(prompt1.starts_with("[TURN_BOUNDARY:CONFIRM_NEXT]"));
    assert!(prompt1.contains("Auth"));
    assert!(prompt1.contains("needs_input"));
    assert!(prompt1.contains("Pick PKCE or implicit"));

    // >1 waiting -> Briefing, keeps focus unchanged, preserves queue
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
        TurnBoundaryDecision::Briefing { items } => {
            assert_eq!(items.len(), 2);
            // Urgency ordering: Failed (w2) before Completed (w1).
            assert_eq!(items[0].agent_id, "w2");
            assert_eq!(items[1].agent_id, "w1");
        }
        other => panic!("expected Briefing, got {other:?}"),
    }
    assert_eq!(store.get_focus().unwrap().as_deref(), Some("w2"));
    assert_eq!(store.list_attention().unwrap().len(), 2);
    let prompt2 = format_turn_boundary_prompt(&d2).unwrap();
    assert!(prompt2.starts_with("[TURN_BOUNDARY:BRIEFING]"));
    assert!(prompt2.contains("- Auth [completed]: OAuth flow done"));
    assert!(prompt2.contains("- Nav [failed]: CSS build failed — besoin : Retry build?"));

    let sync = format_silent_context_sync("Nav", "Fixed padding", None);
    assert!(sync.contains("Nav"));
    assert!(sync.contains("Fixed padding"));
}
