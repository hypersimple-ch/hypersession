use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use hypersession_core::{
    AppConfig, AttentionReason, PendingQuestion, Store, TurnBoundaryDecision, TurnSource,
    WorkerCli, WorkerEvent, WorkerStatus,
};
use hypersession_daemon::{DaemonRuntime, RuntimeEvent};
use hypersession_terminal::{
    DiscoveryPaths, KittyWindowInfo, OmpIpcRequest, OmpIpcResponse, TerminalTransport,
    TransportError,
};

struct MockTransport {
    focused_calls: Mutex<Vec<(String, u64)>>,
}

#[async_trait::async_trait]
impl TerminalTransport for MockTransport {
    async fn discover_sockets(&self) -> Result<Vec<String>, TransportError> {
        Ok(Vec::new())
    }

    async fn list_windows(&self, _socket: &str) -> Result<Vec<KittyWindowInfo>, TransportError> {
        Ok(Vec::new())
    }

    async fn focus_window(&self, socket: &str, window_id: u64) -> Result<(), TransportError> {
        self.focused_calls
            .lock()
            .unwrap()
            .push((socket.to_string(), window_id));
        Ok(())
    }

    async fn get_text(
        &self,
        _socket: &str,
        _window_id: u64,
        _lines: usize,
    ) -> Result<String, TransportError> {
        Ok(String::new())
    }

    async fn send_text(
        &self,
        _socket: &str,
        _window_id: u64,
        _text: &str,
        _bracketed_paste: bool,
    ) -> Result<(), TransportError> {
        Ok(())
    }

    async fn send_key(
        &self,
        _socket: &str,
        _window_id: u64,
        _keys: &[&str],
    ) -> Result<(), TransportError> {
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
        _pid: u32,
        _request: &OmpIpcRequest,
    ) -> Result<OmpIpcResponse, TransportError> {
        Ok(OmpIpcResponse {
            ok: true,
            message: None,
            models: None,
            error: None,
        })
    }
}

fn make_runtime() -> (Arc<DaemonRuntime>, Arc<MockTransport>, Arc<Store>) {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = AppConfig::from_map(&Default::default()).unwrap();
    cfg.socket_path = tmp.path().join("hs.sock");
    cfg.summarizer_api_key = None; // Use deterministic fallback in tests.
    let store = Arc::new(Store::open_in_memory().unwrap());
    let transport = Arc::new(MockTransport {
        focused_calls: Mutex::new(Vec::new()),
    });
    let paths = DiscoveryPaths {
        hypersession_workers_dir: tmp.path().join("workers"),
        session_bridge_dir: tmp.path().join("bridge"),
        proc_root: tmp.path().join("proc"),
    };
    let runtime = Arc::new(DaemonRuntime::with_transport(
        &cfg,
        store.clone(),
        transport.clone(),
        paths,
    ));
    (runtime, transport, store)
}

#[tokio::test]
async fn keyboard_vs_voice_routing_enforces_adr_0003() {
    let (runtime, _transport, store) = make_runtime();
    let mut rx = runtime.subscribe_events();

    runtime
        .process_worker_event(WorkerEvent::Registered {
            cli: WorkerCli::Omp,
            pid: 1001,
            proc_start_time: Some(555),
            cwd: PathBuf::from("/tmp/repo-a"),
            kitty_socket: Some("unix:/tmp/kitty-1".into()),
            kitty_window_id: Some(11),
            session_id: Some("sess-a".into()),
            title: Some("Alpha".into()),
            transcript_path: None,
        })
        .await
        .unwrap();

    // 1. Keyboard normal completion in focused Kitty window -> SilentContextSync, NO Attention Queue
    runtime
        .process_worker_event(WorkerEvent::TurnStarted {
            cli: WorkerCli::Omp,
            pid: 1001,
            source: Some(TurnSource::Keyboard),
        })
        .await
        .unwrap();

    let ev1 = runtime
        .process_worker_event(WorkerEvent::TurnCompleted {
            cli: WorkerCli::Omp,
            pid: 1001,
            kitty_focused: Some(true),
            error: None,
            canceled: false,
            session_id: None,
        })
        .await
        .unwrap();

    assert!(matches!(ev1, Some(RuntimeEvent::SilentContextSync { .. })));
    assert!(matches!(rx.try_recv(), Ok(RuntimeEvent::SilentContextSync { .. })));
    assert!(store.list_attention().unwrap().is_empty());

    // 2. Keyboard completion in UNFOCUSED window -> enqueue Attention Queue
    runtime
        .process_worker_event(WorkerEvent::TurnStarted {
            cli: WorkerCli::Omp,
            pid: 1001,
            source: Some(TurnSource::Keyboard),
        })
        .await
        .unwrap();
    let ev2 = runtime
        .process_worker_event(WorkerEvent::TurnCompleted {
            cli: WorkerCli::Omp,
            pid: 1001,
            kitty_focused: Some(false),
            error: None,
            canceled: false,
            session_id: None,
        })
        .await
        .unwrap();
    assert!(matches!(ev2, Some(RuntimeEvent::AttentionEnqueued { .. })));
    assert_eq!(store.list_attention().unwrap().len(), 1);
    store
        .remove_attention_for_worker(&store.list_workers(false).unwrap()[0].id)
        .unwrap();

    // 3. Voice-dispatched completion even in FOCUSED window -> enqueue Attention Queue
    runtime
        .process_worker_event(WorkerEvent::TurnStarted {
            cli: WorkerCli::Omp,
            pid: 1001,
            source: Some(TurnSource::Voice),
        })
        .await
        .unwrap();
    let ev3 = runtime
        .process_worker_event(WorkerEvent::TurnCompleted {
            cli: WorkerCli::Omp,
            pid: 1001,
            kitty_focused: Some(true),
            error: None,
            canceled: false,
            session_id: None,
        })
        .await
        .unwrap();
    assert!(matches!(ev3, Some(RuntimeEvent::AttentionEnqueued { .. })));
    assert_eq!(store.list_attention().unwrap().len(), 1);
    store
        .remove_attention_for_worker(&store.list_workers(false).unwrap()[0].id)
        .unwrap();

    // 4. Failed keyboard completion in focused window -> enqueue Attention Queue
    runtime
        .process_worker_event(WorkerEvent::TurnStarted {
            cli: WorkerCli::Omp,
            pid: 1001,
            source: Some(TurnSource::Keyboard),
        })
        .await
        .unwrap();
    let ev4 = runtime
        .process_worker_event(WorkerEvent::TurnCompleted {
            cli: WorkerCli::Omp,
            pid: 1001,
            kitty_focused: Some(true),
            error: Some("compile failed".into()),
            canceled: false,
            session_id: None,
        })
        .await
        .unwrap();
    match ev4 {
        Some(RuntimeEvent::AttentionEnqueued { item }) => {
            assert_eq!(item.reason, AttentionReason::Failed);
            assert!(item.summary.contains("compile failed"));
        }
        other => panic!("expected AttentionEnqueued(Failed), got {other:?}"),
    }
    assert_eq!(
        store.list_workers(false).unwrap()[0].status,
        WorkerStatus::Failed
    );

    // 5. NeedsInput -> enqueue Attention Queue, then QuestionAnswered clears it
    let ev5 = runtime
        .process_worker_event(WorkerEvent::NeedsInput {
            cli: WorkerCli::Omp,
            pid: 1001,
            question: PendingQuestion {
                request_id: "q1".into(),
                question: "Pick option?".into(),
                options: Vec::new(),
                multi_select: false,
                raw_html: None,
                created_at: "2026-12-24T00:00:00Z".into(),
            },
        })
        .await
        .unwrap();
    assert!(matches!(ev5, Some(RuntimeEvent::AttentionEnqueued { .. })));
    runtime
        .process_worker_event(WorkerEvent::QuestionAnswered {
            cli: WorkerCli::Omp,
            pid: 1001,
        })
        .await
        .unwrap();
    assert!(store.list_attention().unwrap().is_empty());
}

#[tokio::test]
async fn drain_attention_queue_handles_zero_one_autofocus_and_briefing() {
    let (runtime, transport, store) = make_runtime();

    // Register two workers
    runtime
        .process_worker_event(WorkerEvent::Registered {
            cli: WorkerCli::Agy,
            pid: 2001,
            proc_start_time: Some(11),
            cwd: PathBuf::from("/tmp/w1"),
            kitty_socket: Some("unix:/tmp/kitty-1".into()),
            kitty_window_id: Some(21),
            session_id: Some("s1".into()),
            title: Some("WorkerOne".into()),
            transcript_path: None,
        })
        .await
        .unwrap();
    runtime
        .process_worker_event(WorkerEvent::Registered {
            cli: WorkerCli::Omp,
            pid: 2002,
            proc_start_time: Some(22),
            cwd: PathBuf::from("/tmp/w2"),
            kitty_socket: Some("unix:/tmp/kitty-1".into()),
            kitty_window_id: Some(22),
            session_id: Some("s2".into()),
            title: Some("WorkerTwo".into()),
            transcript_path: None,
        })
        .await
        .unwrap();

    let workers = store.list_workers(false).unwrap();
    let w1_id = workers.iter().find(|w| w.pid == 2001).unwrap().id.clone();
    let w2_id = workers.iter().find(|w| w.pid == 2002).unwrap().id.clone();
    store.set_focus(Some(&w2_id)).unwrap();

    // 0 waiting -> None
    let (d0, p0) = runtime.drain_attention_queue().await.unwrap();
    assert_eq!(d0, TurnBoundaryDecision::None);
    assert!(p0.is_none());
    assert!(transport.focused_calls.lock().unwrap().is_empty());

    // 1 waiting -> AutoFocus (DB + Kitty focus_window + dequeue)
    runtime
        .process_worker_event(WorkerEvent::NeedsInput {
            cli: WorkerCli::Agy,
            pid: 2001,
            question: PendingQuestion {
                request_id: "q1".into(),
                question: "Confirm deploy?".into(),
                options: Vec::new(),
                multi_select: false,
                raw_html: None,
                created_at: "2026-12-24T00:00:00Z".into(),
            },
        })
        .await
        .unwrap();
    let (d1, p1) = runtime.drain_attention_queue().await.unwrap();
    assert!(matches!(d1, TurnBoundaryDecision::AutoFocus { ref item } if item.worker_id == w1_id));
    assert!(p1.unwrap().starts_with("[TURN_BOUNDARY:AUTO_FOCUS]"));
    assert_eq!(store.get_focus().unwrap().as_deref(), Some(w1_id.as_str()));
    assert!(store.list_attention().unwrap().is_empty());
    assert_eq!(
        *transport.focused_calls.lock().unwrap(),
        vec![("unix:/tmp/kitty-1".to_string(), 21)]
    );

    // >1 waiting -> Briefing (Focus unchanged, queue retained, no Kitty focus_window)
    transport.focused_calls.lock().unwrap().clear();
    runtime
        .process_worker_event(WorkerEvent::TurnCompleted {
            cli: WorkerCli::Agy,
            pid: 2001,
            kitty_focused: Some(false),
            error: None,
            canceled: false,
            session_id: None,
        })
        .await
        .unwrap();
    runtime
        .process_worker_event(WorkerEvent::TurnCompleted {
            cli: WorkerCli::Omp,
            pid: 2002,
            kitty_focused: Some(false),
            error: Some("tests red".into()),
            canceled: false,
            session_id: None,
        })
        .await
        .unwrap();
    let (d2, p2) = runtime.drain_attention_queue().await.unwrap();
    match d2 {
        TurnBoundaryDecision::Briefing { items } => assert_eq!(items.len(), 2),
        other => panic!("expected Briefing, got {other:?}"),
    }
    assert!(p2.unwrap().starts_with("[TURN_BOUNDARY:BRIEFING]"));
    assert_eq!(store.get_focus().unwrap().as_deref(), Some(w1_id.as_str()));
    assert_eq!(store.list_attention().unwrap().len(), 2);
    assert!(transport.focused_calls.lock().unwrap().is_empty());
}
