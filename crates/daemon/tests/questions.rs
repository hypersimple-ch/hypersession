#[path = "support/mod.rs"]
mod support;

use std::path::Path;
use std::sync::Arc;

use hypersession_core::{
    AppConfig, AttentionItem, AttentionReason, PendingQuestion, QuestionOption, Store, TurnSource,
    Agent, AgentCli, AgentStatus,
};
use hypersession_daemon::DaemonRuntime;
use hypersession_terminal::AnswerDeliveryMethod;
use support::FakeAgentBackend;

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
    let mut w = support::sample_agent(id, cli, pid);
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
    let blocked = make_agent("w-blocked", AgentCli::Agy, 200, Some(sample_question()));
    store.upsert_agent(&focused).unwrap();
    store.upsert_agent(&blocked).unwrap();
    store.set_focus(Some("w-focused")).unwrap();
    store
        .upsert_attention(&AttentionItem {
            id: "att-1".to_string(),
            agent_id: "w-blocked".to_string(),
            agent_name: "w-blocked".to_string(),
            reason: AttentionReason::NeedsInput,
            summary: "Needs confirmation".to_string(),
            needs_from_user: Some("Proceed with schema migration?".to_string()),
            created_at: "2026-12-24T00:00:00Z".to_string(),
            updated_at: "2026-12-24T00:00:00Z".to_string(),
        })
        .unwrap();

    // Passing None defaults to the sole needs_input Agent when focused Agent is not waiting.
    let (updated, result) = rt
        .answer_agent_question(None, "yes")
        .await
        .expect("should resolve sole needs_input agent");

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

    let err = rt
        .answer_agent_question(Some("w-running"), "yes")
        .await
        .expect_err("running agent without pending question must error");
    assert!(err.to_string().contains("not awaiting input"));

    let blocked = make_agent("w-omp", AgentCli::Omp, 300, Some(sample_question()));
    store.upsert_agent(&blocked).unwrap();
    let (updated, result) = rt
        .answer_agent_question(Some("w-omp"), "Skip migration and log warning")
        .await
        .expect("fallback should still succeed and acknowledge");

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
