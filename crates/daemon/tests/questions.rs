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

fn sample_multi_question(created_at: &str) -> PendingQuestion {
    use hypersession_core::QuestionItem;
    PendingQuestion {
        request_id: "q-multi".to_string(),
        question: "Which DB?".to_string(),
        options: vec![
            QuestionOption {
                id: "1".into(),
                label: "Postgres".into(),
                description: None,
                selected: false,
            },
            QuestionOption {
                id: "2".into(),
                label: "SQLite".into(),
                description: None,
                selected: false,
            },
        ],
        multi_select: false,
        questions: vec![
            QuestionItem {
                id: None,
                header: None,
                question: "Which DB?".into(),
                options: vec![
                    QuestionOption {
                        id: "1".into(),
                        label: "Postgres".into(),
                        description: None,
                        selected: false,
                    },
                    QuestionOption {
                        id: "2".into(),
                        label: "SQLite".into(),
                        description: None,
                        selected: false,
                    },
                ],
                multi_select: false,
                recommended: None,
            },
            QuestionItem {
                id: None,
                header: None,
                question: "Enable cache?".into(),
                options: vec![
                    QuestionOption {
                        id: "1".into(),
                        label: "Yes".into(),
                        description: None,
                        selected: false,
                    },
                    QuestionOption {
                        id: "2".into(),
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
        created_at: created_at.to_string(),
    }
}

#[tokio::test]
async fn question_answered_event_with_manual_answer_updates_summary() {
    use hypersession_core::AgentEvent;

    let dir = tempfile::tempdir().expect("tempdir");
    let backend = Arc::new(FakeAgentBackend::default());
    let (rt, store) = make_runtime(dir.path(), Arc::clone(&backend));
    let mut rev_rx = rt.subscribe();
    let rev_before = *rev_rx.borrow();

    let blocked = make_agent("w-manual", AgentCli::Agy, 777, Some(sample_question()));
    store.upsert_agent(&blocked).unwrap();

    rt.process_agent_event(AgentEvent::QuestionAnswered {
        cli: AgentCli::Agy,
        pid: 777,
        answer: Some("A1: Yes, run migration".to_string()),
    })
    .await
    .unwrap();

    let reloaded = store.get_agent("w-manual").unwrap().unwrap();
    assert_eq!(reloaded.status, AgentStatus::Running);
    assert!(reloaded.pending_question.is_none());
    assert_eq!(
        reloaded.last_summary.as_deref(),
        Some("User answered manually (A1: Yes, run migration); Agent resumed.")
    );
    rev_rx.changed().await.expect("revision should advance");
    assert!(*rev_rx.borrow() > rev_before);
}

#[tokio::test]
async fn reconcile_syncs_manual_advance_and_dismissal_with_grace_period() {
    use hypersession_terminal::ScreenQuestionState;

    let dir = tempfile::tempdir().expect("tempdir");
    let backend = Arc::new(FakeAgentBackend::default());
    let (rt, store) = make_runtime(dir.path(), Arc::clone(&backend));

    // Fresh question within grace period must NOT be cleared on Dismissed.
    let now_rfc3339 = chrono::Utc::now().to_rfc3339();
    let fresh = make_agent("w-fresh", AgentCli::Agy, 801, Some(sample_multi_question(&now_rfc3339)));
    store.upsert_agent(&fresh).unwrap();
    backend
        .screen_question_states
        .lock()
        .unwrap()
        .insert("w-fresh".into(), ScreenQuestionState::Dismissed);

    rt.reconcile_agents().await.unwrap();
    let fresh_after = store.get_agent("w-fresh").unwrap().unwrap();
    assert_eq!(fresh_after.status, AgentStatus::NeedsInput);
    assert!(fresh_after.pending_question.is_some());

    // Screen advanced to Q2 -> reconcile updates current_index without changing last_turn_source.
    let old_ts = (chrono::Utc::now() - chrono::Duration::seconds(10)).to_rfc3339();
    let mut adv = make_agent("w-adv", AgentCli::Agy, 802, Some(sample_multi_question(&old_ts)));
    adv.last_turn_source = Some(TurnSource::Keyboard);
    store.upsert_agent(&adv).unwrap();
    backend
        .screen_question_states
        .lock()
        .unwrap()
        .insert("w-adv".into(), ScreenQuestionState::ShowingItem(1));

    let report = rt.reconcile_agents().await.unwrap();
    assert!(report.updated.contains(&"w-adv".to_string()));
    let adv_after = store.get_agent("w-adv").unwrap().unwrap();
    assert_eq!(adv_after.status, AgentStatus::NeedsInput);
    assert_eq!(adv_after.last_turn_source, Some(TurnSource::Keyboard));
    let pq = adv_after.pending_question.unwrap();
    assert_eq!(pq.current_index, 1);
    assert_eq!(pq.question, "Enable cache?");

    // Question past grace period showing Dismissed -> reconcile transitions to Running.
    let dismissed = make_agent("w-dis", AgentCli::Agy, 803, Some(sample_multi_question(&old_ts)));
    store.upsert_agent(&dismissed).unwrap();
    backend
        .screen_question_states
        .lock()
        .unwrap()
        .insert("w-dis".into(), ScreenQuestionState::Dismissed);

    let report2 = rt.reconcile_agents().await.unwrap();
    assert!(report2.updated.contains(&"w-dis".to_string()));
    let dis_after = store.get_agent("w-dis").unwrap().unwrap();
    assert_eq!(dis_after.status, AgentStatus::Running);
    assert!(dis_after.pending_question.is_none());
}

#[tokio::test]
async fn dispatch_syncs_question_index_and_handles_manually_dismissed_screen() {
    use hypersession_terminal::ScreenQuestionState;

    let dir = tempfile::tempdir().expect("tempdir");
    let backend = Arc::new(FakeAgentBackend::default());
    let (rt, store) = make_runtime(dir.path(), Arc::clone(&backend));

    // Case 1: Screen is already on Q2 when answering with option=1 -> syncs first, then answers Q2.
    let old_ts = (chrono::Utc::now() - chrono::Duration::seconds(10)).to_rfc3339();
    let adv = make_agent("w-sync-disp", AgentCli::Agy, 901, Some(sample_multi_question(&old_ts)));
    store.upsert_agent(&adv).unwrap();
    backend
        .screen_question_states
        .lock()
        .unwrap()
        .insert("w-sync-disp".into(), ScreenQuestionState::ShowingItem(1));

    let res = rt
        .dispatch_to_agent_with_answers(Some("w-sync-disp"), None, DispatchMode::Steer, Some(1), None, None)
        .await
        .expect("should sync to Q2 and answer Q2");
    let delivery = res.answer_delivery.unwrap();
    assert_eq!(delivery.remaining_count, 0);
    assert_eq!(res.agent.status, AgentStatus::Running);
    assert_eq!(backend.answers.lock().unwrap().len(), 1);

    // Case 2: Screen is Dismissed with option-only call -> returns error, clears state, sends no keys.
    let dis_opt = make_agent("w-dis-opt", AgentCli::Agy, 902, Some(sample_question()));
    store.upsert_agent(&dis_opt).unwrap();
    backend
        .screen_question_states
        .lock()
        .unwrap()
        .insert("w-dis-opt".into(), ScreenQuestionState::Dismissed);

    let err = rt
        .dispatch_to_agent_with_answers(Some("w-dis-opt"), None, DispatchMode::Steer, Some(1), None, None)
        .await
        .expect_err("option-only call on dismissed question should error");
    assert!(err.to_string().contains("dismissed manually"));
    assert_eq!(backend.answers.lock().unwrap().len(), 1);
    assert_eq!(store.get_agent("w-dis-opt").unwrap().unwrap().status, AgentStatus::Running);

    // Case 3: Screen is Dismissed with free-text message -> clears state and dispatches normally.
    let dis_msg = make_agent("w-dis-msg", AgentCli::Agy, 903, Some(sample_question()));
    store.upsert_agent(&dis_msg).unwrap();
    backend
        .screen_question_states
        .lock()
        .unwrap()
        .insert("w-dis-msg".into(), ScreenQuestionState::Dismissed);

    let res3 = rt
        .dispatch_to_agent_with_answers(
            Some("w-dis-msg"),
            Some("Proceed with tests"),
            DispatchMode::Steer,
            None,
            None,
            None,
        )
        .await
        .expect("message should fall through to normal dispatch");
    assert!(res3.answer_delivery.is_none());
    assert_eq!(res3.agent.status, AgentStatus::Running);
    assert_eq!(backend.dispatches.lock().unwrap().len(), 1);
    assert_eq!(backend.dispatches.lock().unwrap()[0].message, "Proceed with tests");
}
