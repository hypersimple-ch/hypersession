use std::path::PathBuf;

use hypersession_core::{
    AttentionItem, AttentionReason, OrchestratorMessage, OrchestratorRole, PendingQuestion,
    QuestionOption, Store, StoreError, TurnSource, VoiceProvider, Worker, WorkerCli, WorkerStatus,
};

fn sample_worker(id: &str, cli: WorkerCli, pid: u32, start_time: Option<u64>) -> Worker {
    Worker {
        id: id.into(),
        cli,
        name: format!("worker-{id}"),
        adopted: false,
        pid,
        proc_start_time: start_time,
        kitty_socket: Some("unix:/tmp/kitty-1".into()),
        kitty_window_id: Some(7),
        session_id: Some(format!("sess-{id}")),
        transcript_path: Some(PathBuf::from(format!("/tmp/{id}.jsonl"))),
        repo_path: PathBuf::from("/tmp/repo"),
        worktree_path: None,
        branch_name: Some("main".into()),
        model: Some("gpt-5".into()),
        status: WorkerStatus::Running,
        last_summary: Some("Working on auth".into()),
        needs_from_user: None,
        pending_question: None,
        last_turn_source: Some(TurnSource::Voice),
        last_cursor: Some("cursor-1".into()),
        created_at: "2026-12-24T00:00:00Z".into(),
        updated_at: "2026-12-24T00:00:00Z".into(),
    }
}

#[test]
fn store_enables_wal_and_persists_workers_with_live_uniqueness() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("nested").join("hypersession.db");
    let store = Store::open(&db_path).unwrap();

    assert_eq!(store.journal_mode().unwrap().to_ascii_lowercase(), "wal");

    let mut w1 = sample_worker("w1", WorkerCli::Agy, 1001, Some(555_000));
    w1.pending_question = Some(PendingQuestion {
        request_id: "q1".into(),
        question: "Continue?".into(),
        options: vec![QuestionOption {
            id: "y".into(),
            label: "Yes".into(),
            description: None,
            selected: false,
        }],
        multi_select: false,
        raw_html: None,
        created_at: "2026-12-24T00:00:01Z".into(),
    });
    store.upsert_worker(&w1).unwrap();

    let fetched = store.get_worker("w1").unwrap().unwrap();
    assert_eq!(fetched, w1);
    assert_eq!(store.list_workers(false).unwrap().len(), 1);

    // Duplicate live (cli, pid, proc_start_time) under a different ID must be rejected.
    let dup = sample_worker("w2", WorkerCli::Agy, 1001, Some(555_000));
    let err = store.upsert_worker(&dup).unwrap_err();
    assert!(matches!(err, StoreError::DuplicateLiveWorker));

    // Once archived, a new live worker can reuse (cli, pid, proc_start_time) while preserving history.
    w1.status = WorkerStatus::Archived;
    store.upsert_worker(&w1).unwrap();
    assert_eq!(store.list_workers(false).unwrap().len(), 0);
    assert_eq!(store.list_workers(true).unwrap().len(), 1);

    store.upsert_worker(&dup).unwrap();
    assert_eq!(store.list_workers(false).unwrap().len(), 1);
    assert_eq!(store.list_workers(true).unwrap().len(), 2);

    // Re-open from disk verifies persistence.
    drop(store);
    let reopened = Store::open(&db_path).unwrap();
    assert_eq!(reopened.list_workers(false).unwrap().len(), 1);
    assert_eq!(reopened.get_worker("w2").unwrap().unwrap().pid, 1001);
}

#[test]
fn store_persists_focus_attention_queue_ordering_and_orchestrator_history() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("state.db")).unwrap();

    assert_eq!(store.get_focus().unwrap(), None);
    let w1 = sample_worker("w1", WorkerCli::Omp, 2001, Some(100));
    let w2 = sample_worker("w2", WorkerCli::Agy, 2002, Some(200));
    store.upsert_worker(&w1).unwrap();
    store.upsert_worker(&w2).unwrap();

    store.set_focus(Some("w1")).unwrap();
    assert_eq!(store.get_focus().unwrap().as_deref(), Some("w1"));
    store.set_focus(None).unwrap();
    assert_eq!(store.get_focus().unwrap(), None);

    // Attention queue keeps insertion order (created_at, rowid) and upserts by worker_id.
    store
        .upsert_attention(&AttentionItem {
            id: "a1".into(),
            worker_id: "w1".into(),
            worker_name: "worker-w1".into(),
            reason: AttentionReason::Completed,
            summary: "Done first".into(),
            needs_from_user: None,
            created_at: "2026-12-24T00:00:01Z".into(),
            updated_at: "2026-12-24T00:00:01Z".into(),
        })
        .unwrap();
    store
        .upsert_attention(&AttentionItem {
            id: "a2".into(),
            worker_id: "w2".into(),
            worker_name: "worker-w2".into(),
            reason: AttentionReason::NeedsInput,
            summary: "Needs answer".into(),
            needs_from_user: Some("Pick env".into()),
            created_at: "2026-12-24T00:00:02Z".into(),
            updated_at: "2026-12-24T00:00:02Z".into(),
        })
        .unwrap();
    // Upserting w1 updates its item instead of duplicating.
    store
        .upsert_attention(&AttentionItem {
            id: "a1-new".into(),
            worker_id: "w1".into(),
            worker_name: "worker-w1".into(),
            reason: AttentionReason::Failed,
            summary: "Failed after retry".into(),
            needs_from_user: Some("Retry?".into()),
            created_at: "2026-12-24T00:00:03Z".into(),
            updated_at: "2026-12-24T00:00:03Z".into(),
        })
        .unwrap();

    let items = store.list_attention().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].worker_id, "w2");
    assert_eq!(items[1].worker_id, "w1");
    assert_eq!(items[1].reason, AttentionReason::Failed);
    assert_eq!(items[1].summary, "Failed after retry");

    assert!(store.remove_attention_for_worker("w2").unwrap());
    assert!(!store.remove_attention_for_worker("w2").unwrap());
    assert_eq!(store.list_attention().unwrap().len(), 1);

    // Orchestrator message history keeps chronological order and respects limit.
    let m1 = OrchestratorMessage {
        id: "m1".into(),
        role: OrchestratorRole::User,
        text: "Status?".into(),
        tool_name: None,
        tool_ok: None,
        provider: Some(VoiceProvider::Elevenlabs),
        created_at: "2026-12-24T00:00:01Z".into(),
        updated_at: "2026-12-24T00:00:01Z".into(),
    };
    let m2 = OrchestratorMessage {
        id: "m2".into(),
        role: OrchestratorRole::Tool,
        text: "list_workers".into(),
        tool_name: Some("list_workers".into()),
        tool_ok: Some(true),
        provider: Some(VoiceProvider::Elevenlabs),
        created_at: "2026-12-24T00:00:02Z".into(),
        updated_at: "2026-12-24T00:00:02Z".into(),
    };
    let m3 = OrchestratorMessage {
        id: "m3".into(),
        role: OrchestratorRole::Assistant,
        text: "Two workers running.".into(),
        tool_name: None,
        tool_ok: None,
        provider: Some(VoiceProvider::Elevenlabs),
        created_at: "2026-12-24T00:00:03Z".into(),
        updated_at: "2026-12-24T00:00:03Z".into(),
    };
    store.append_orchestrator_message(&m1).unwrap();
    store.append_orchestrator_message(&m2).unwrap();
    store.append_orchestrator_message(&m3).unwrap();

    let all = store.list_orchestrator_messages(10).unwrap();
    assert_eq!(all, vec![m1, m2.clone(), m3.clone()]);

    let recent = store.list_orchestrator_messages(2).unwrap();
    assert_eq!(recent, vec![m2, m3]);
}
