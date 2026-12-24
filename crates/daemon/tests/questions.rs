use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use hypersession_core::{
    AppConfig, AttentionItem, AttentionReason, PendingQuestion, QuestionOption, Store, TurnSource,
    Worker, WorkerCli, WorkerStatus,
};
use hypersession_daemon::DaemonRuntime;
use hypersession_terminal::{
    AnswerDeliveryMethod, DiscoveryPaths, KittyWindowInfo, OmpIpcRequest, OmpIpcResponse,
    TerminalTransport, TransportError,
};

#[derive(Default)]
struct MockTransport {
    ipc_calls: Mutex<Vec<(u32, OmpIpcRequest)>>,
    sent_texts: Mutex<Vec<(String, u64, String, bool)>>,
    sent_keys: Mutex<Vec<(String, u64, Vec<String>)>>,
    screens: Mutex<VecDeque<String>>,
}

impl MockTransport {
    fn with_screens(screens: &[&str]) -> Self {
        Self {
            screens: Mutex::new(screens.iter().map(|s| (*s).to_string()).collect()),
            ..Default::default()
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
        Ok(self.screens.lock().unwrap().pop_front().unwrap_or_default())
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
        Ok(OmpIpcResponse {
            ok: true,
            message: Some("ok".to_string()),
            models: None,
            error: None,
        })
    }
}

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
        raw_html: None,
        created_at: "2026-12-24T00:00:00Z".to_string(),
    }
}

fn make_worker(id: &str, cli: WorkerCli, pid: u32, pending: Option<PendingQuestion>) -> Worker {
    let status = if pending.is_some() {
        WorkerStatus::NeedsInput
    } else {
        WorkerStatus::Running
    };
    let needs = pending.as_ref().map(|q| q.question.clone());
    Worker {
        id: id.to_string(),
        cli,
        name: id.to_string(),
        adopted: false,
        pid,
        proc_start_time: None,
        kitty_socket: Some("unix:/tmp/kitty-1".to_string()),
        kitty_window_id: Some(12),
        session_id: None,
        transcript_path: None,
        repo_path: PathBuf::from("/tmp/repo"),
        worktree_path: None,
        branch_name: None,
        model: None,
        status,
        last_summary: None,
        needs_from_user: needs,
        pending_question: pending,
        last_turn_source: Some(TurnSource::Keyboard),
        last_cursor: None,
        created_at: "2026-12-24T00:00:00Z".to_string(),
        updated_at: "2026-12-24T00:00:00Z".to_string(),
    }
}

fn make_runtime(dir: &Path, transport: Arc<MockTransport>) -> (DaemonRuntime, Arc<Store>) {
    let config = AppConfig::from_map(&std::collections::HashMap::new()).expect("config");
    let store = Arc::new(Store::open(dir.join("daemon.db")).expect("store"));
    let rt = DaemonRuntime::with_transport(
        &config,
        Arc::clone(&store),
        transport,
        DiscoveryPaths {
            hypersession_workers_dir: dir.join("hs"),
            session_bridge_dir: dir.join("sb"),
            proc_root: dir.join("proc"),
        },
    );
    (rt, store)
}

#[tokio::test]
async fn answers_question_clears_state_acknowledges_attention_and_notifies_subscribers() {
    let dir = tempfile::tempdir().expect("tempdir");
    let transport = Arc::new(MockTransport::with_screens(&["Running migration..."]));
    let (rt, store) = make_runtime(dir.path(), Arc::clone(&transport));
    let mut rev_rx = rt.subscribe();
    let rev_before = *rev_rx.borrow();

    let focused = make_worker("w-focused", WorkerCli::Omp, 100, None);
    let blocked = make_worker("w-blocked", WorkerCli::Agy, 200, Some(sample_question()));
    store.upsert_worker(&focused).unwrap();
    store.upsert_worker(&blocked).unwrap();
    store.set_focus(Some("w-focused")).unwrap();
    store
        .upsert_attention(&AttentionItem {
            id: "att-1".to_string(),
            worker_id: "w-blocked".to_string(),
            worker_name: "w-blocked".to_string(),
            reason: AttentionReason::NeedsInput,
            summary: "Needs confirmation".to_string(),
            needs_from_user: Some("Proceed with schema migration?".to_string()),
            created_at: "2026-12-24T00:00:00Z".to_string(),
            updated_at: "2026-12-24T00:00:00Z".to_string(),
        })
        .unwrap();

    // Passing None defaults to the sole needs_input Worker when focused Worker is not waiting.
    let (updated, result) = rt
        .answer_worker_question(None, "yes")
        .await
        .expect("should resolve sole needs_input worker");

    assert_eq!(updated.id, "w-blocked");
    assert_eq!(updated.status, WorkerStatus::Running);
    assert!(updated.pending_question.is_none());
    assert!(updated.needs_from_user.is_none());
    assert_eq!(updated.last_turn_source, Some(TurnSource::Voice));
    assert_eq!(result.delivery_method, AnswerDeliveryMethod::OptionKeypress);
    assert_eq!(result.matched_option.unwrap().index, 1);

    // Persisted in SQLite and removed from Attention Queue.
    let reloaded = store.get_worker("w-blocked").unwrap().unwrap();
    assert_eq!(reloaded.status, WorkerStatus::Running);
    assert!(reloaded.pending_question.is_none());
    assert!(reloaded.needs_from_user.is_none());
    assert_eq!(reloaded.last_turn_source, Some(TurnSource::Voice));
    assert!(store.list_attention().unwrap().is_empty());

    // Subscriber notified.
    rev_rx.changed().await.expect("revision should advance");
    assert!(*rev_rx.borrow() > rev_before);
}

#[tokio::test]
async fn rejects_when_worker_not_awaiting_input_and_records_fallback() {
    let transport = Arc::new(MockTransport::with_screens(&[
        "Proceed with schema migration?\n> 1. Yes, run migration\n  2. No, keep current schema",
    ]));
    let dir = tempfile::tempdir().expect("tempdir");
    let (rt, store) = make_runtime(dir.path(), Arc::clone(&transport));

    let running = make_worker("w-running", WorkerCli::Omp, 100, None);
    store.upsert_worker(&running).unwrap();
    store.set_focus(Some("w-running")).unwrap();

    let err = rt
        .answer_worker_question(Some("w-running"), "yes")
        .await
        .expect_err("running worker without pending question must error");
    assert!(err.to_string().contains("not awaiting input"));

    let blocked = make_worker("w-omp", WorkerCli::Omp, 300, Some(sample_question()));
    store.upsert_worker(&blocked).unwrap();
    let (updated, result) = rt
        .answer_worker_question(Some("w-omp"), "Skip migration and log warning")
        .await
        .expect("fallback should still succeed and acknowledge");

    assert!(result.used_fallback);
    assert_eq!(
        result.delivery_method,
        AnswerDeliveryMethod::EscapeDispatchFallback
    );
    assert_eq!(updated.status, WorkerStatus::Running);
    assert!(updated.pending_question.is_none());
    assert_eq!(updated.last_turn_source, Some(TurnSource::Voice));
    assert_eq!(transport.ipc_calls.lock().unwrap().len(), 1);
}
