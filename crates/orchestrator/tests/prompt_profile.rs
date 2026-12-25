use std::path::PathBuf;

use hypersession_core::{
    AttentionItem, AttentionReason, OrchestratorMessage, OrchestratorRole, Store, ToolSpec,
    VoiceProvider, Worker, WorkerCli, WorkerStatus,
};
use hypersession_orchestrator::{
    PromptContext, PromptProfile, UltraBriefBilingualProfile, build_session_config,
    format_conversation_history,
};
use serde_json::json;

fn sample_worker(id: &str, name: &str, status: WorkerStatus, summary: Option<&str>) -> Worker {
    Worker {
        id: id.to_string(),
        cli: WorkerCli::Omp,
        name: name.to_string(),
        adopted: false,
        pid: 1234,
        proc_start_time: Some(10),
        kitty_socket: None,
        kitty_window_id: None,
        session_id: None,
        transcript_path: None,
        repo_path: PathBuf::from("/tmp/repo"),
        worktree_path: None,
        branch_name: Some("feat/test".to_string()),
        model: None,
        status,
        last_summary: summary.map(str::to_string),
        needs_from_user: None,
        pending_question: None,
        last_turn_source: None,
        last_cursor: None,
        created_at: "2026-01-01T00:00:00Z".to_string(),
        updated_at: "2026-01-01T00:00:00Z".to_string(),
    }
}

fn sample_attention(worker_id: &str, worker_name: &str) -> AttentionItem {
    AttentionItem {
        id: "att-1".to_string(),
        worker_id: worker_id.to_string(),
        worker_name: worker_name.to_string(),
        reason: AttentionReason::NeedsInput,
        summary: "Schema migration ready".to_string(),
        needs_from_user: Some("Approve column rename?".to_string()),
        created_at: "2026-01-01T00:01:00Z".to_string(),
        updated_at: "2026-01-01T00:01:00Z".to_string(),
    }
}

#[test]
fn ultra_brief_profile_emits_required_rules_and_dynamic_state() {
    let w1 = sample_worker("w1", "Auth", WorkerStatus::Running, Some("Refactoring JWT"));
    let mut w2 = sample_worker("w2", "Billing", WorkerStatus::NeedsInput, None);
    w2.needs_from_user = Some("Approve rename?".to_string());
    let w_archived = sample_worker("w3", "Old", WorkerStatus::Archived, Some("Done"));
    let attention = vec![sample_attention("w2", "Billing")];

    let profile = UltraBriefBilingualProfile;

    let messages = vec![
        OrchestratorMessage {
            id: "m-1".into(),
            role: OrchestratorRole::User,
            text: "Check auth".into(),
            tool_name: None,
            tool_ok: None,
            provider: Some(VoiceProvider::Openai),
            created_at: "2026-01-01T00:00:01Z".into(),
            updated_at: "2026-01-01T00:00:01Z".into(),
        },
        OrchestratorMessage {
            id: "m-2".into(),
            role: OrchestratorRole::Assistant,
            text: "Dispatched.".into(),
            tool_name: None,
            tool_ok: None,
            provider: Some(VoiceProvider::Openai),
            created_at: "2026-01-01T00:00:02Z".into(),
            updated_at: "2026-01-01T00:00:02Z".into(),
        },
    ];
    let history = format_conversation_history(&messages, 4000).unwrap();
    assert!(history.contains("[User] Check auth"));
    assert!(history.contains("[Orchestrator] Dispatched."));

    let ctx = PromptContext {
        workers: vec![w1, w2, w_archived],
        focused_worker_id: Some("w1".to_string()),
        attention_queue: attention,
        history_text: Some(history),
        resumed_from_sleep: true,
    };

    let instructions = profile.build_instructions(&ctx);
    assert!(instructions.contains("Voice & Brevity (STRICT):"));
    assert!(instructions.contains("NEVER to prompts or messages sent to Workers"));
    assert!(instructions.contains("quick back-and-forth coordination turns brief aloud (~10–15 words"));
    assert!(instructions.contains("summarizing a Worker's conversation state or progress"));
    assert!(instructions.contains("explain something in depth or clear up confusion"));
    assert!(instructions.contains("Do NOT dispatch or launch prematurely"));
    assert!(instructions.contains("high-level clarifying question"));
    assert!(instructions.contains("Early read-only head-start"));
    assert!(instructions.contains("without editing code yet"));
    assert!(instructions.contains("NO Over-Summarizing"));
    assert!(instructions.contains("NEVER compress"));
    assert!(instructions.contains("do NOT wait until the Worker finishes"));
    assert!(instructions.contains("agy` ingests dispatched messages mid-turn"));
    assert!(instructions.contains("[TURN_BOUNDARY:AUTO_FOCUS]"));
    assert!(instructions.contains("[TURN_BOUNDARY:BRIEFING]"));
    assert!(instructions.contains("Current Focus: Auth (w1)"));
    assert!(instructions.contains("Auth [FOCUS]"));
    assert!(instructions.contains("Billing (id=w2"));
    assert!(!instructions.contains("Old (id=w3"));
    assert!(instructions.contains("Pending Attention Queue:"));
    assert!(instructions.contains("Session resumed from idle standby"));
    assert!(instructions.contains("[User] Check auth"));
    assert!(instructions.contains("never ask for a model first"));
    assert!(instructions.contains("reset_worker_branch"));
    assert!(instructions.contains("branchName"));
    assert!(instructions.contains("baseBranch"));
    assert!(instructions.contains("call_skill"));
}

#[test]
fn build_session_config_reads_live_store_state_and_history() {
    let store = Store::open_in_memory().expect("in-memory store");
    let w = sample_worker("w1", "Nav", WorkerStatus::Running, Some("Fixing sidebar"));
    store.upsert_worker(&w).unwrap();
    store.set_focus(Some("w1")).unwrap();
    store
        .upsert_attention(&sample_attention("w1", "Nav"))
        .unwrap();
    store
        .append_orchestrator_message(&OrchestratorMessage {
            id: "m1".to_string(),
            role: OrchestratorRole::User,
            text: "How is Nav doing?".to_string(),
            tool_name: None,
            tool_ok: None,
            provider: Some(VoiceProvider::Openai),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        })
        .unwrap();

    let tools = vec![ToolSpec {
        name: "list_workers".to_string(),
        description: "List workers".to_string(),
        parameters: json!({ "type": "object", "properties": {}, "required": [] }),
        group: "workers_read".to_string(),
    }];

    let cfg = build_session_config(&UltraBriefBilingualProfile, &store, tools.clone(), true);
    assert_eq!(cfg.tools, tools);
    assert!(cfg.instructions.contains("Current Focus: Nav (w1)"));
    assert!(cfg.instructions.contains("Pending Attention Queue:"));
    assert!(cfg.instructions.contains("How is Nav doing?"));
    assert!(cfg.instructions.contains("Session resumed from idle standby"));
}

struct CustomTestProfile;

impl PromptProfile for CustomTestProfile {
    fn build_instructions(&self, ctx: &PromptContext) -> String {
        format!(
            "CUSTOM: workers={}, focus={:?}",
            ctx.workers.len(),
            ctx.focused_worker_id
        )
    }
}

#[test]
fn custom_prompt_profile_replaces_instructions() {
    let store = Store::open_in_memory().expect("in-memory store");
    let cfg = build_session_config(&CustomTestProfile, &store, vec![], false);
    assert_eq!(cfg.instructions, "CUSTOM: workers=0, focus=None");
}
