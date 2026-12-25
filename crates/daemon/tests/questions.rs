use std::path::Path;
use std::sync::Arc;

use hypersession_core::{
    AppConfig, DispatchMode, PendingQuestion, QuestionOption, Store, TurnSource, Agent, AgentCli,
    AgentStatus,
};
use hypersession_daemon::DaemonRuntime;
use hypersession_terminal::AnswerDeliveryMethod;
use hypersession_terminal::test_support::FakeAgentBackend;

fn sample_question() -> PendingQuestion {
    PendingQuestion {
        request_id: "q-1".to_string(),
        question: "Proceed with schema migration?".to_string(),
        options: vec![
            QuestionOption {
                id: "yes".to_string(),
                label: "Yes, run migration".to_string(),
                description: None,
                selected: false,
            },
            QuestionOption {
                id: "no".to_string(),
                label: "No, keep current schema".to_string(),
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
    }
}

fn make_agent(id: &str, cli: AgentCli, pid: u32, pending: Option<PendingQuestion>) -> Agent {
    let mut w = hypersession_core::test_support::sample_agent(id, cli, pid);
    if let Some(q) = pending {
        w.status = AgentStatus::NeedsInput;
        w.needs_from_user = Some(q.question.clone());
        w.pending_question = Some(q);
    } else {
        w.status = AgentStatus::Running;
    }
    w.last_turn_source = Some(TurnSource::Keyboard);
    w
}

fn make_runtime(dir: &Path, backend: Arc<FakeAgentBackend>) -> (DaemonRuntime, Arc<Store>) {
    let config = AppConfig::from_map(&std::collections::HashMap::new()).expect("config");
    let store = Arc::new(Store::open(dir.join("daemon.db")).expect("store"));
    let rt = DaemonRuntime::with_backend(&config, Arc::clone(&store), backend);
    (rt, store)
}

#[tokio::test]
async fn answers_question_clears_state_acknowledges_attention_and_notifies_subscribers() {
    let dir = tempfile::tempdir().expect("tempdir");
    let backend = Arc::new(FakeAgentBackend::default());
    let (rt, store) = make_runtime(dir.path(), Arc::clone(&backend));
    let mut rev_rx = rt.subscribe();
    let rev_before = *rev_rx.borrow();

    let focused = make_agent("w-focused", AgentCli::Omp, 100, None);
    let mut blocked = make_agent("w-blocked", AgentCli::Agy, 200, Some(sample_question()));
    blocked.last_summary = Some("Needs confirmation".to_string());
    store.upsert_agent(&focused).unwrap();
    store.upsert_agent(&blocked).unwrap();
    store.set_focus(Some("w-focused")).unwrap();

    // Answering a pending question via dispatch_to_agent_detailed clears pending state.
    let dispatch = rt
        .dispatch_to_agent_detailed(Some("w-blocked"), "yes", DispatchMode::Steer, None)
        .await
        .expect("should answer pending question");
    let updated = dispatch.agent;
    let result = dispatch
        .answer_delivery
        .expect("should include answer delivery result");

    assert_eq!(updated.id, "w-blocked");
    assert_eq!(updated.status, AgentStatus::Running);
    assert!(updated.pending_question.is_none());
    assert!(updated.needs_from_user.is_none());
    assert_eq!(updated.last_turn_source, Some(TurnSource::Voice));
    assert_eq!(result.delivery_method, AnswerDeliveryMethod::OptionKeypress);
    assert_eq!(result.matched_option.unwrap().index, 1);
    assert_eq!(backend.answers.lock().unwrap().len(), 1);

    // Persisted in SQLite and removed from Attention Queue.
    let reloaded = store.get_agent("w-blocked").unwrap().unwrap();
    assert_eq!(reloaded.status, AgentStatus::Running);
    assert!(reloaded.pending_question.is_none());
    assert!(reloaded.needs_from_user.is_none());
    assert_eq!(reloaded.last_turn_source, Some(TurnSource::Voice));
    assert!(store.list_attention().unwrap().is_empty());

    // Subscriber notified.
    rev_rx.changed().await.expect("revision should advance");
    assert!(*rev_rx.borrow() > rev_before);
}

#[tokio::test]
async fn rejects_when_agent_not_awaiting_input_and_records_fallback() {
    let backend = Arc::new(FakeAgentBackend::default());
    *backend.fallback_answer_mode.lock().unwrap() = true;
    let dir = tempfile::tempdir().expect("tempdir");
    let (rt, store) = make_runtime(dir.path(), Arc::clone(&backend));

    let running = make_agent("w-running", AgentCli::Omp, 100, None);
    store.upsert_agent(&running).unwrap();
    store.set_focus(Some("w-running")).unwrap();

    let blocked = make_agent("w-omp", AgentCli::Omp, 300, Some(sample_question()));
    store.upsert_agent(&blocked).unwrap();
    let dispatch = rt
        .dispatch_to_agent_detailed(
            Some("w-omp"),
            "Skip migration and log warning",
            DispatchMode::Steer,
            None,
        )
        .await
        .expect("fallback should still succeed and acknowledge");
    let updated = dispatch.agent;
    let result = dispatch
        .answer_delivery
        .expect("should include answer delivery result");

    assert!(result.used_fallback);
    assert_eq!(
        result.delivery_method,
        AnswerDeliveryMethod::EscapeDispatchFallback
    );
    assert_eq!(updated.status, AgentStatus::Running);
    assert!(updated.pending_question.is_none());
    assert_eq!(updated.last_turn_source, Some(TurnSource::Voice));
    assert_eq!(backend.answers.lock().unwrap().len(), 1);
}
