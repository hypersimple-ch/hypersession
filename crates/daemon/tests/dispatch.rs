#[path = "support/mod.rs"]
mod support;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use hypersession_core::{
    AppConfig, DispatchMode, Store, TurnSource, Worker, WorkerCli, WorkerStatus,
};
use hypersession_daemon::{DaemonRuntime, WorkerContext};
use hypersession_terminal::{CliControlAction, TranscriptRole};
use support::{ControlCall, DispatchCall, FakeWorkerBackend};

fn make_worker(
    id: &str,
    cli: WorkerCli,
    pid: u32,
    transcript_path: Option<PathBuf>,
) -> Worker {
    let mut w = support::sample_worker(id, cli, pid);
    w.transcript_path = transcript_path;
    w
}

fn setup_runtime(
    dir: &Path,
    backend: Arc<FakeWorkerBackend>,
) -> (DaemonRuntime, Arc<Store>) {
    let store = Arc::new(Store::open(dir.join("daemon.db")).unwrap());
    let cfg = AppConfig::from_map(&std::collections::HashMap::new()).unwrap();
    let runtime = DaemonRuntime::with_backend(&cfg, Arc::clone(&store), backend);
    (runtime, store)
}

#[tokio::test]
async fn dispatch_cancel_and_control_default_to_focused_worker_and_persist_state() {
    let dir = tempfile::tempdir().unwrap();
    let backend = Arc::new(FakeWorkerBackend::with_screen_text("screen fallback text"));
    let (runtime, store) = setup_runtime(dir.path(), Arc::clone(&backend));

    let omp = make_worker("omp-1", WorkerCli::Omp, 501, None);
    let agy = make_worker("agy-1", WorkerCli::Agy, 502, None);
    store.upsert_worker(&omp).unwrap();
    store.upsert_worker(&agy).unwrap();
    store.set_focus(Some("omp-1")).unwrap();

    let updated = runtime
        .dispatch_to_worker(None, "run tests", DispatchMode::Steer)
        .await
        .unwrap();
    assert_eq!(updated.id, "omp-1");
    assert_eq!(updated.last_turn_source, Some(TurnSource::Voice));
    assert_eq!(updated.status, WorkerStatus::Running);

    let canceled = runtime.cancel_worker(None).await.unwrap();
    assert_eq!(canceled.id, "omp-1");
    assert_eq!(*backend.cancels.lock().unwrap(), vec!["omp-1".to_string()]);

    let controlled = runtime
        .control_worker_cli(None, CliControlAction::SetModel("claude-opus".into()))
        .await
        .unwrap();
    assert_eq!(controlled.model.as_deref(), Some("claude-opus"));
    assert_eq!(
        store.get_worker("omp-1").unwrap().unwrap().model.as_deref(),
        Some("claude-opus")
    );
    assert_eq!(
        *backend.controls.lock().unwrap(),
        vec![ControlCall {
            worker_id: "omp-1".into(),
            action: CliControlAction::SetModel("claude-opus".into()),
        }]
    );

    let agy_updated = runtime
        .dispatch_to_worker(Some("agy-1"), "fix bug", DispatchMode::Queue)
        .await
        .unwrap();
    assert_eq!(agy_updated.last_turn_source, Some(TurnSource::Voice));
    assert_eq!(agy_updated.status, WorkerStatus::Running);
    assert_eq!(
        *backend.dispatches.lock().unwrap(),
        vec![
            DispatchCall {
                worker_id: "omp-1".into(),
                message: "run tests".into(),
                mode: DispatchMode::Steer,
            },
            DispatchCall {
                worker_id: "agy-1".into(),
                message: "fix bug".into(),
                mode: DispatchMode::Queue,
            },
        ]
    );
}

#[tokio::test]
async fn read_worker_context_reads_transcript_and_falls_back_to_screen_text() {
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

    let backend = Arc::new(FakeWorkerBackend::with_screen_text("fallback terminal output"));
    let (runtime, store) = setup_runtime(dir.path(), Arc::clone(&backend));

    let agy_with_transcript =
        make_worker("agy-t", WorkerCli::Agy, 601, Some(transcript.clone()));
    let agy_without_transcript = make_worker("agy-s", WorkerCli::Agy, 602, None);
    store.upsert_worker(&agy_with_transcript).unwrap();
    store.upsert_worker(&agy_without_transcript).unwrap();
    store.set_focus(Some("agy-t")).unwrap();

    match runtime.read_worker_context(None, 5).await.unwrap() {
        WorkerContext::Transcript { path, entries } => {
            assert_eq!(path, transcript);
            assert_eq!(entries.len(), 2);
            assert_eq!(entries[0].role, TranscriptRole::User);
            assert_eq!(entries[0].text, "status?");
            assert_eq!(entries[1].role, TranscriptRole::Assistant);
            assert_eq!(entries[1].text, "All good.");
        }
        other => panic!("expected Transcript context, got {other:?}"),
    }

    match runtime.read_worker_context(Some("agy-s"), 10).await.unwrap() {
        WorkerContext::ScreenText { text } => assert_eq!(text, "fallback terminal output"),
        other => panic!("expected ScreenText context, got {other:?}"),
    }
}
