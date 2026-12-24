use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use hypersession_core::{
    AppConfig, DispatchMode, Store, TurnSource, Worker, WorkerCli, WorkerStatus,
};
use hypersession_daemon::{DaemonRuntime, WorkerContext};
use hypersession_terminal::{
    CliControlAction, DiscoveryPaths, KittyWindowInfo, OmpIpcRequest, OmpIpcResponse,
    TerminalTransport, TranscriptRole, TransportError,
};

struct MockTransport {
    ipc_calls: Mutex<Vec<(u32, OmpIpcRequest)>>,
    fail_ipc: bool,
    sent_texts: Mutex<Vec<(String, u64, String, bool)>>,
    sent_keys: Mutex<Vec<(String, u64, Vec<String>)>>,
    screen_text: String,
}

impl MockTransport {
    fn new(fail_ipc: bool, screen_text: &str) -> Self {
        Self {
            ipc_calls: Mutex::new(Vec::new()),
            fail_ipc,
            sent_texts: Mutex::new(Vec::new()),
            sent_keys: Mutex::new(Vec::new()),
            screen_text: screen_text.to_string(),
        }
    }
}

#[async_trait::async_trait]
impl TerminalTransport for MockTransport {
    async fn discover_sockets(&self) -> Result<Vec<String>, TransportError> {
        Ok(Vec::new())
    }

    async fn list_windows(&self, _socket: &str) -> Result<Vec<KittyWindowInfo>, TransportError> {
        Ok(Vec::new())
    }

    async fn focus_window(&self, _socket: &str, _window_id: u64) -> Result<(), TransportError> {
        Ok(())
    }

    async fn get_text(
        &self,
        _socket: &str,
        _window_id: u64,
        _lines: usize,
    ) -> Result<String, TransportError> {
        Ok(self.screen_text.clone())
    }

    async fn send_text(
        &self,
        socket: &str,
        window_id: u64,
        text: &str,
        bracketed_paste: bool,
    ) -> Result<(), TransportError> {
        self.sent_texts.lock().unwrap().push((
            socket.to_string(),
            window_id,
            text.to_string(),
            bracketed_paste,
        ));
        Ok(())
    }

    async fn send_key(
        &self,
        socket: &str,
        window_id: u64,
        keys: &[&str],
    ) -> Result<(), TransportError> {
        self.sent_keys.lock().unwrap().push((
            socket.to_string(),
            window_id,
            keys.iter().map(|k| (*k).to_string()).collect(),
        ));
        Ok(())
    }

    async fn launch_tab(
        &self,
        _socket: &str,
        _cwd: &Path,
        _title: Option<&str>,
        _cmd: &[String],
    ) -> Result<u64, TransportError> {
        Ok(1)
    }

    async fn omp_ipc_request(
        &self,
        pid: u32,
        request: &OmpIpcRequest,
    ) -> Result<OmpIpcResponse, TransportError> {
        self.ipc_calls.lock().unwrap().push((pid, request.clone()));
        if self.fail_ipc {
            return Err(TransportError::OmpIpcUnavailable(pid));
        }
        Ok(OmpIpcResponse {
            ok: true,
            message: Some("ok".into()),
            models: None,
            error: None,
        })
    }
}

fn make_worker(
    id: &str,
    cli: WorkerCli,
    pid: u32,
    transcript_path: Option<PathBuf>,
) -> Worker {
    Worker {
        id: id.into(),
        cli,
        name: id.into(),
        adopted: false,
        pid,
        proc_start_time: None,
        kitty_socket: Some("unix:/tmp/kitty-1".into()),
        kitty_window_id: Some(42),
        session_id: None,
        transcript_path,
        repo_path: PathBuf::from("/tmp/repo"),
        worktree_path: None,
        branch_name: None,
        model: None,
        status: WorkerStatus::Idle,
        last_summary: None,
        needs_from_user: None,
        pending_question: None,
        last_turn_source: None,
        last_cursor: None,
        created_at: "2026-12-24T00:00:00Z".into(),
        updated_at: "2026-12-24T00:00:00Z".into(),
    }
}

fn setup_runtime(
    dir: &Path,
    transport: Arc<MockTransport>,
) -> (DaemonRuntime, Arc<Store>) {
    let store = Arc::new(Store::open(dir.join("daemon.db")).unwrap());
    let cfg = AppConfig::from_map(&std::collections::HashMap::new()).unwrap();
    let runtime = DaemonRuntime::with_transport(
        &cfg,
        Arc::clone(&store),
        transport,
        DiscoveryPaths {
            hypersession_workers_dir: dir.join("hs"),
            session_bridge_dir: dir.join("sb"),
            proc_root: dir.join("proc"),
        },
    );
    (runtime, store)
}

#[tokio::test]
async fn dispatch_cancel_and_control_default_to_focused_worker_and_persist_state() {
    let dir = tempfile::tempdir().unwrap();
    let transport = Arc::new(MockTransport::new(false, "screen fallback text"));
    let (runtime, store) = setup_runtime(dir.path(), Arc::clone(&transport));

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
    assert_eq!(transport.ipc_calls.lock().unwrap().len(), 1);

    let canceled = runtime.cancel_worker(None).await.unwrap();
    assert_eq!(canceled.id, "omp-1");
    assert_eq!(
        transport.ipc_calls.lock().unwrap()[1].1,
        OmpIpcRequest::Cancel
    );

    let controlled = runtime
        .control_worker_cli(None, CliControlAction::SetModel("claude-opus".into()))
        .await
        .unwrap();
    assert_eq!(controlled.model.as_deref(), Some("claude-opus"));
    assert_eq!(
        store.get_worker("omp-1").unwrap().unwrap().model.as_deref(),
        Some("claude-opus")
    );

    // Explicit agy dispatch uses bracketed paste + Enter without Escape.
    let agy_updated = runtime
        .dispatch_to_worker(Some("agy-1"), "fix bug", DispatchMode::Queue)
        .await
        .unwrap();
    assert_eq!(agy_updated.last_turn_source, Some(TurnSource::Voice));
    assert_eq!(agy_updated.status, WorkerStatus::Running);
    assert_eq!(
        *transport.sent_texts.lock().unwrap(),
        vec![("unix:/tmp/kitty-1".into(), 42, "fix bug".into(), true)]
    );
    assert_eq!(
        *transport.sent_keys.lock().unwrap(),
        vec![("unix:/tmp/kitty-1".into(), 42, vec!["Enter".into()])]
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

    let transport = Arc::new(MockTransport::new(true, "fallback terminal output"));
    let (runtime, store) = setup_runtime(dir.path(), Arc::clone(&transport));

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
