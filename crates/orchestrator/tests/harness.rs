use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hypersession_core::{
    AppConfig, CtlRequest, OrchestratorMessage, OrchestratorRole,
    Store, ToolSpec, TurnBoundaryDecision, VoiceProvider, VoiceState, Agent, AgentCli,
    AgentEvent, AgentStatus,
};
use hypersession_daemon::DaemonRuntime;
use hypersession_orchestrator::{
    HarnessConfig, HarnessEvent, OrchestratorHarness, OrchestratorHarnessHandle, PromptProfile,
    UltraBriefBilingualProfile,
};
use hypersession_terminal::{DiscoveryPaths, KittyAgentBackend};
use hypersession_tools::{Tool, ToolContext, builtin_tool_registry};
use hypersession_voice::{
    AudioError, AudioIo, ModelEvent, RealtimeModel, RealtimeSession, SessionConfig,
    SessionUpdateSupport, VoiceError,
};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};

mod support;

// --- Fake RealtimeModel / RealtimeSession ---

#[derive(Debug, Default)]
struct FakeModelState {
    connect_calls: Vec<(SessionConfig, bool)>,
    update_calls: Vec<SessionConfig>,
    update_tools_calls: Vec<Vec<ToolSpec>>,
    fail_update_tools_unsupported: bool,
    fail_update_session_unsupported: bool,
    sent_audio: Vec<Vec<u8>>,
    sent_silent: Vec<String>,
    sent_user_text: Vec<String>,
    sent_tool_outputs: Vec<(String, String, Value)>,
    applied_settings: Vec<HashMap<String, Option<String>>>,
    close_count: usize,
}

struct FakeRealtimeModel {
    provider: VoiceProvider,
    update_support: SessionUpdateSupport,
    has_key: bool,
    state: Arc<Mutex<FakeModelState>>,
    inbound_rx: Mutex<Option<mpsc::UnboundedReceiver<ModelEvent>>>,
    session_event_txs: Mutex<Vec<mpsc::UnboundedSender<ModelEvent>>>,
}

impl FakeRealtimeModel {
    fn new(
        provider: VoiceProvider,
        update_support: SessionUpdateSupport,
    ) -> (Arc<Self>, Arc<Mutex<FakeModelState>>) {
        let state = Arc::new(Mutex::new(FakeModelState::default()));
        let model = Arc::new(Self {
            provider,
            update_support,
            has_key: true,
            state: state.clone(),
            inbound_rx: Mutex::new(None),
            session_event_txs: Mutex::new(Vec::new()),
        });
        (model, state)
    }

    fn emit(&self, event: ModelEvent) {
        let txs = self.session_event_txs.lock().unwrap();
        for tx in txs.iter() {
            let _ = tx.send(event.clone());
        }
    }

    fn close_stream(&self) {
        self.session_event_txs.lock().unwrap().clear();
    }
}

struct FakeRealtimeSession {
    provider: VoiceProvider,
    update_support: SessionUpdateSupport,
    state: Arc<Mutex<FakeModelState>>,
    rx: mpsc::UnboundedReceiver<ModelEvent>,
}

#[async_trait]
impl RealtimeModel for FakeRealtimeModel {
    fn provider(&self) -> VoiceProvider {
        self.provider
    }

    fn has_api_key(&self) -> bool {
        self.has_key
    }

    fn update_support(&self) -> SessionUpdateSupport {
        self.update_support
    }

    fn apply_settings_entries(&self, entries: &HashMap<String, Option<String>>) {
        self.state
            .lock()
            .unwrap()
            .applied_settings
            .push(entries.clone());
    }

    async fn connect(
        &self,
        config: &SessionConfig,
        resumed: bool,
    ) -> Result<Box<dyn RealtimeSession>, VoiceError> {
        self.state
            .lock()
            .unwrap()
            .connect_calls
            .push((config.clone(), resumed));
        let (tx, rx) = mpsc::unbounded_channel();
        self.session_event_txs.lock().unwrap().push(tx);
        let _ = self.inbound_rx.lock().unwrap().take();
        Ok(Box::new(FakeRealtimeSession {
            provider: self.provider,
            update_support: self.update_support,
            state: self.state.clone(),
            rx,
        }))
    }
}

#[async_trait]
impl RealtimeSession for FakeRealtimeSession {
    fn provider(&self) -> VoiceProvider {
        self.provider
    }

    fn update_support(&self) -> SessionUpdateSupport {
        self.update_support
    }

    async fn send_audio_pcm16(&mut self, pcm16_le: &[u8]) -> Result<(), VoiceError> {
        self.state
            .lock()
            .unwrap()
            .sent_audio
            .push(pcm16_le.to_vec());
        Ok(())
    }

    async fn send_silent_context(&mut self, text: &str) -> Result<(), VoiceError> {
        self.state
            .lock()
            .unwrap()
            .sent_silent
            .push(text.to_string());
        Ok(())
    }

    async fn send_user_text_and_respond(&mut self, text: &str) -> Result<(), VoiceError> {
        self.state
            .lock()
            .unwrap()
            .sent_user_text
            .push(text.to_string());
        Ok(())
    }

    async fn send_tool_output(
        &mut self,
        call_id: &str,
        tool_name: &str,
        output: &Value,
    ) -> Result<(), VoiceError> {
        self.state.lock().unwrap().sent_tool_outputs.push((
            call_id.to_string(),
            tool_name.to_string(),
            output.clone(),
        ));
        Ok(())
    }

    async fn update_session(&mut self, config: &SessionConfig) -> Result<(), VoiceError> {
        let mut st = self.state.lock().unwrap();
        if !self.update_support.supports_in_place() || st.fail_update_session_unsupported {
            return Err(VoiceError::UnsupportedSessionUpdate(
                self.provider.as_str(),
            ));
        }
        st.update_calls.push(config.clone());
        Ok(())
    }

    async fn update_tools(&mut self, tools: &[ToolSpec]) -> Result<(), VoiceError> {
        let mut st = self.state.lock().unwrap();
        if !self.update_support.supports_in_place() || st.fail_update_tools_unsupported {
            return Err(VoiceError::UnsupportedSessionUpdate(
                self.provider.as_str(),
            ));
        }
        st.update_tools_calls.push(tools.to_vec());
        Ok(())
    }

    async fn next_event(&mut self) -> Result<Option<ModelEvent>, VoiceError> {
        Ok(self.rx.recv().await)
    }

    async fn close(&mut self) -> Result<(), VoiceError> {
        self.state.lock().unwrap().close_count += 1;
        Ok(())
    }
}

// --- Fake AudioIo ---

struct FakeAudioIo {
    emit_speech: Arc<AtomicBool>,
    sample_idx: u64,
}

impl FakeAudioIo {
    fn new(emit_speech: Arc<AtomicBool>) -> Self {
        Self {
            emit_speech,
            sample_idx: 0,
        }
    }
}

impl AudioIo for FakeAudioIo {
    fn sample_rate(&self) -> u32 {
        48_000
    }

    fn read_capture(&mut self, out: &mut [f32]) -> Result<usize, AudioError> {
        if self.emit_speech.load(Ordering::Relaxed) {
            for s in out.iter_mut() {
                let t = self.sample_idx as f32 / 48_000.0;
                *s = 0.25 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
                self.sample_idx += 1;
            }
        } else {
            out.fill(0.0);
        }
        Ok(out.len())
    }

    fn write_playback(&mut self, samples: &[f32]) -> Result<usize, AudioError> {
        Ok(samples.len())
    }

    fn flush_playback(&mut self) -> Result<(), AudioError> {
        Ok(())
    }
}

// --- Helpers ---

fn test_runtime() -> (Arc<DaemonRuntime>, Arc<Store>) {
    let config = AppConfig::from_map(&HashMap::new()).unwrap();
    let store = Arc::new(Store::open_in_memory().unwrap());
    let transport = Arc::new(support::NoopTransport);
    let paths = DiscoveryPaths {
        hypersession_agents_dir: PathBuf::from("/tmp/hypersession-nonexistent-22-h"),
        session_bridge_dir: PathBuf::from("/tmp/hypersession-nonexistent-22-h-omp"),
        proc_root: PathBuf::from("/proc"),
        agy_summaries_db_path: None,
    };
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &config,
        store.clone(),
        Arc::new(KittyAgentBackend::new(transport, paths)),
    ));
    (runtime, store)
}

fn sample_agent(id: &str, name: &str, status: AgentStatus) -> Agent {
    Agent {
        id: id.to_string(),
        cli: AgentCli::Omp,
        name: name.to_string(),
        adopted: false,
        pid: 1001,
        proc_start_time: Some(50),
        kitty_socket: None,
        kitty_window_id: None,
        session_id: None,
        session_name: None,
        transcript_path: None,
        repo_path: PathBuf::from("/tmp/repo"),
        worktree_path: None,
        branch_name: None,
        model: None,
        effort: None,
        status,
        previous_status: None,
        attention_since: None,
        last_summary: None,
        needs_from_user: None,
        pending_question: None,
        last_turn_source: None,
        last_cursor: None,
        created_at: "2026-01-01T00:00:00Z".to_string(),
        updated_at: "2026-01-01T00:00:00Z".to_string(),
    }
}

async fn wait_for<F>(desc: &str, mut cond: F)
where
    F: FnMut() -> bool,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    panic!("timed out waiting for: {desc}");
}

fn make_models(model: Arc<dyn RealtimeModel>) -> HashMap<VoiceProvider, Arc<dyn RealtimeModel>> {
    let mut map = HashMap::new();
    map.insert(model.provider(), model);
    map
}

// --- Custom test tools for concurrency, progress, cancellation ---

struct ProgressCancelTool {
    name: &'static str,
    started: Arc<Notify>,
    was_cancelled: Arc<AtomicBool>,
    release: Arc<Notify>,
}

#[async_trait]
impl Tool for ProgressCancelTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.to_string(),
            description: "Slow tool with progress and cancellation".to_string(),
            parameters: json!({ "type": "object", "properties": {}, "required": [] }),
            group: "test".to_string(),
        }
    }

    async fn execute(&self, _args: Value, mut ctx: ToolContext) -> Result<Value, String> {
        ctx.report_progress("step 1");
        self.started.notify_one();
        tokio::select! {
            _ = ctx.cancelled() => {
                self.was_cancelled.store(true, Ordering::SeqCst);
                Err("cancelled".to_string())
            }
            _ = self.release.notified() => {
                ctx.report_progress("step 2");
                Ok(json!({ "done": true }))
            }
        }
    }
}

#[tokio::test]
async fn harness_executes_tools_non_blockingly_with_progress_cancellation_and_single_log() {
    let (runtime, store) = test_runtime();
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));

    let started = Arc::new(Notify::new());
    let was_cancelled = Arc::new(AtomicBool::new(false));
    let release = Arc::new(Notify::new());
    registry.register(Arc::new(ProgressCancelTool {
        name: "slow_tool",
        started: started.clone(),
        was_cancelled: was_cancelled.clone(),
        release: release.clone(),
    }));

    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Openai, SessionUpdateSupport::InPlace);
    let profile: Arc<dyn PromptProfile> = Arc::new(UltraBriefBilingualProfile);
    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model.clone()),
        profile,
        HarnessConfig {
            initial_provider: VoiceProvider::Openai,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let mut events = harness.subscribe_events();
    let handle = harness.spawn_with_audio(None, false);

    wait_for("initial connect", || {
        !state.lock().unwrap().connect_calls.is_empty()
    })
    .await;

    // Launch a slow tool call, then a fast tool call while slow is still running.
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-slow".to_string(),
        name: "slow_tool".to_string(),
        arguments: json!({}),
    });
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("slow_tool should start");

    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-fast".to_string(),
        name: "list_agents".to_string(),
        arguments: json!({}),
    });

    // Fast tool must complete even though slow_tool is still blocked.
    wait_for("list_agents output delivered while slow_tool runs", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, name, _)| id == "c-fast" && name == "list_agents")
    })
    .await;

    // Cancel the slow tool via ModelEvent::ToolCallCancelled.
    model.emit(ModelEvent::ToolCallCancelled {
        ids: vec!["c-slow".to_string()],
    });
    wait_for("slow_tool cancelled cooperatively", || {
        was_cancelled.load(Ordering::SeqCst)
    })
    .await;

    // Progress event was forwarded.
    let mut saw_progress = false;
    while let Ok(ev) = events.try_recv() {
        if matches!(ev, HarnessEvent::ToolProgress(p) if p.tool_name == "slow_tool" && p.message == "step 1")
        {
            saw_progress = true;
        }
    }
    assert!(saw_progress, "expected ToolProgress event for slow_tool");

    // Single-source SQLite Tool log: exactly one row for list_agents.
    let msgs = store.list_orchestrator_messages(20).unwrap();
    let tool_rows: Vec<&OrchestratorMessage> = msgs
        .iter()
        .filter(|m| m.role == OrchestratorRole::Tool)
        .collect();
    assert_eq!(
        tool_rows.len(),
        1,
        "expected exactly one Tool row, got {tool_rows:?}"
    );
    assert_eq!(tool_rows[0].tool_name.as_deref(), Some("list_agents"));
    assert_eq!(tool_rows[0].tool_ok, Some(true));

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_propagates_live_tool_registry_changes_in_place() {
    let (runtime, _store) = test_runtime();
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Openai, SessionUpdateSupport::InPlace);

    let harness = OrchestratorHarness::new(
        runtime,
        registry.clone(),
        make_models(model),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Openai,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);

    wait_for("initial connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;
    assert_eq!(state.lock().unwrap().connect_calls[0].0.tools.len(), 15);

    registry.set_tool_enabled("list_projects", false).unwrap();

    wait_for("in-place update_tools", || {
        state.lock().unwrap().update_tools_calls.len() == 1
    })
    .await;

    {
        let st = state.lock().unwrap();
        assert_eq!(st.connect_calls.len(), 1, "must not reconnect for InPlace");
        assert!(
            st.update_calls.is_empty(),
            "must prefer tool-only update_tools over full update_session"
        );
        assert_eq!(st.update_tools_calls[0].len(), 14);
        assert!(
            !st.update_tools_calls[0]
                .iter()
                .any(|t| t.name == "list_projects")
        );
    }

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_reconnects_with_preserved_history_for_reconnect_required_provider() {
    let (runtime, store) = test_runtime();
    store
        .append_orchestrator_message(&OrchestratorMessage {
            id: "h1".to_string(),
            role: OrchestratorRole::User,
            text: "Remember the billing bug".to_string(),
            tool_name: None,
            tool_ok: None,
            provider: Some(VoiceProvider::Gemini),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        })
        .unwrap();

    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let (model, state) = FakeRealtimeModel::new(
        VoiceProvider::Gemini,
        SessionUpdateSupport::ReconnectRequired,
    );

    let harness = OrchestratorHarness::new(
        runtime,
        registry.clone(),
        make_models(model),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Gemini,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);

    wait_for("initial connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    registry.set_tool_enabled("archive_agent", false).unwrap();

    wait_for("reconnect after tool change", || {
        state.lock().unwrap().connect_calls.len() == 2
    })
    .await;

    {
        let st = state.lock().unwrap();
        assert_eq!(st.close_count, 1, "old session must be closed on reconnect");
        let (cfg, resumed) = &st.connect_calls[1];
        assert!(*resumed, "reconnect must mark resumed=true");
        assert_eq!(cfg.tools.len(), 14);
        assert!(!cfg.tools.iter().any(|t| t.name == "archive_agent"));
        assert!(
            cfg.instructions.contains("Remember the billing bug"),
            "reconnect must preserve SQLite conversation context"
        );
    }

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_handles_barge_in_flush_streaming_transcripts_and_silent_sync() {
    let (runtime, store) = test_runtime();
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Openai, SessionUpdateSupport::InPlace);

    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model.clone()),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Openai,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let ring = harness.playback_ring().clone();
    let handle = harness.spawn_with_audio(None, false);

    wait_for("connect", || {
        !state.lock().unwrap().connect_calls.is_empty()
    })
    .await;

    // Seed playback buffer then trigger SpeechStarted (barge-in flush).
    ring.push(&vec![0.5_f32; 1024]);
    assert!(!ring.is_empty());

    model.emit(ModelEvent::SpeechStarted);
    model.emit(ModelEvent::UserTranscriptDelta {
        item_id: Some("u1".to_string()),
        delta: "Check ".to_string(),
    });
    wait_for("barge-in flush and user delta", || {
        ring.is_empty() && !runtime.snapshot().streaming_messages.is_empty()
    })
    .await;
    assert_eq!(runtime.snapshot().streaming_messages[0].text, "Check ");

    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u1".to_string()),
        transcript: "Check auth".to_string(),
    });
    model.emit(ModelEvent::AssistantTranscriptDelta {
        delta: "On ".to_string(),
    });
    model.emit(ModelEvent::AssistantTranscriptCompleted {
        transcript: "On it.".to_string(),
    });

    wait_for("transcripts persisted to SQLite", || {
        store.list_orchestrator_messages(10).unwrap().len() >= 2
    })
    .await;

    // Trigger SilentContextSync via a AgentEvent on a focused agent.
    let w = sample_agent("w1", "Auth", AgentStatus::Running);
    store.upsert_agent(&w).unwrap();
    store.set_focus(Some("w1")).unwrap();
    runtime
        .process_agent_event(AgentEvent::TurnCompleted {
            cli: AgentCli::Omp,
            pid: 1001,
            session_id: None,
            kitty_focused: Some(true),
            error: None,
            canceled: false,
        })
        .await
        .unwrap();

    // Wait briefly — either silent sync or attention depending on turn source.
    let _ = runtime.drain_attention_queue().await;

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_never_auto_announces_on_turn_boundary_and_refreshes_instructions_silently() {
    let (runtime, store) = test_runtime();
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Openai, SessionUpdateSupport::InPlace);

    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model.clone()),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Openai,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);

    wait_for("connect", || {
        !state.lock().unwrap().connect_calls.is_empty()
    })
    .await;

    // 0 waiting -> TurnBoundary is a no-op.
    model.emit(ModelEvent::TurnBoundary {
        provider: VoiceProvider::Openai,
        response_id: Some("r0".to_string()),
    });
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(state.lock().unwrap().sent_user_text.is_empty());
    assert!(state.lock().unwrap().update_calls.is_empty());

    // 1 waiting -> TurnBoundary must NOT send synthetic user prompt; Focus unchanged, queue retained.
    let mut w1 = sample_agent("w1", "Auth", AgentStatus::NeedsInput);
    w1.last_summary = Some("Need token format".to_string());
    store.upsert_agent(&w1).unwrap();

    model.emit(ModelEvent::TurnBoundary {
        provider: VoiceProvider::Openai,
        response_id: Some("r1".to_string()),
    });
    wait_for("silent session instruction refresh", || {
        state.lock().unwrap().update_calls.len() == 1
    })
    .await;
    assert!(state.lock().unwrap().sent_user_text.is_empty());
    assert!(store.get_focus().unwrap().is_none());
    assert_eq!(store.list_attention().unwrap().len(), 1);
    assert!(
        state.lock().unwrap().update_calls[0]
            .instructions
            .contains("Auth")
    );

    // Repeating TurnBoundary with unchanged state must skip redundant update_session calls.
    model.emit(ModelEvent::TurnBoundary {
        provider: VoiceProvider::Openai,
        response_id: Some("r1b".to_string()),
    });
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(state.lock().unwrap().sent_user_text.is_empty());
    assert_eq!(state.lock().unwrap().update_calls.len(), 1);

    // >1 waiting -> still zero synthetic user turn prompts; instructions refresh silently.
    let mut w2 = sample_agent("w2", "Billing", AgentStatus::NeedsInput);
    w2.pid = 1002;
    w2.last_summary = Some("Tax question".to_string());
    let mut w3 = sample_agent("w3", "Search", AgentStatus::NeedsInput);
    w3.pid = 1003;
    w3.last_summary = Some("Index question".to_string());
    store.upsert_agent(&w2).unwrap();
    store.upsert_agent(&w3).unwrap();

    model.emit(ModelEvent::TurnBoundary {
        provider: VoiceProvider::Openai,
        response_id: Some("r2".to_string()),
    });
    wait_for("second silent session instruction refresh", || {
        state.lock().unwrap().update_calls.len() == 2
    })
    .await;
    assert!(state.lock().unwrap().sent_user_text.is_empty());
    assert!(store.get_focus().unwrap().is_none());
    let updated = state.lock().unwrap().update_calls[1].instructions.clone();
    assert!(updated.contains("Billing"));
    assert!(updated.contains("Search"));

    // Sanity check direct drain returns None once agents return to Running.
    for mut a in [w1, w2, w3] {
        a.status = AgentStatus::Running;
        store.upsert_agent(&a).unwrap();
    }
    let (decision, _) = runtime.drain_attention_queue().await.unwrap();
    assert!(matches!(decision, TurnBoundaryDecision::None { .. }));

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_never_announces_or_wakes_on_agent_lifecycle_events() {
    let (runtime, store) = test_runtime();
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Openai, SessionUpdateSupport::InPlace);

    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model.clone()),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Openai,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: false,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);

    // While in Standby (disconnected), Agent lifecycle events MUST NOT wake the session.
    runtime
        .process_agent_event(AgentEvent::Registered {
            cli: AgentCli::Omp,
            pid: 3001,
            proc_start_time: Some(77),
            cwd: PathBuf::from("/tmp/repo-wait"),
            kitty_socket: None,
            kitty_window_id: None,
            session_id: Some("sess-wait".into()),
            title: Some("Alpha".into()),
            transcript_path: None,
        })
        .await
        .unwrap();
    runtime
        .process_agent_event(AgentEvent::TurnCompleted {
            cli: AgentCli::Omp,
            pid: 3001,
            kitty_focused: Some(false),
            error: None,
            canceled: false,
            session_id: None,
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        state.lock().unwrap().connect_calls.is_empty(),
        "Agent lifecycle events must never wake Orchestrator from standby"
    );
    assert!(state.lock().unwrap().sent_user_text.is_empty());
    assert_eq!(store.list_attention().unwrap().len(), 1);

    // Wake manually via PTT -> connected session must receive ZERO synthetic prompts
    // and live instructions already contain Alpha.
    let _ = runtime.execute_ctl(CtlRequest::PttDown).await;
    wait_for("manual wake connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(state.lock().unwrap().sent_user_text.is_empty());
    assert!(
        state.lock().unwrap().connect_calls[0]
            .0
            .instructions
            .contains("Alpha")
    );

    // While connected and idle, NeedsInput / Failed / Completed must NOT send proactive speech.
    runtime
        .process_agent_event(AgentEvent::TurnCompleted {
            cli: AgentCli::Omp,
            pid: 3001,
            kitty_focused: Some(false),
            error: Some("build broke".into()),
            canceled: false,
            session_id: None,
        })
        .await
        .unwrap();
    wait_for("silent refresh after failed turn", || {
        state
            .lock()
            .unwrap()
            .update_calls
            .iter()
            .any(|c| c.instructions.contains("failed"))
    })
    .await;
    assert!(state.lock().unwrap().sent_user_text.is_empty());
    assert!(store.get_focus().unwrap().is_none());

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_wakes_on_local_speech_flushes_preroll_and_sleeps_when_idle() {
    let (runtime, _store) = test_runtime();
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Openai, SessionUpdateSupport::InPlace);

    let emit_speech = Arc::new(AtomicBool::new(false));
    let audio_io = Box::new(FakeAudioIo::new(emit_speech.clone()));

    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Openai,
            idle_sleep_ms: 150,
            idle_check_interval: Duration::from_millis(40),
            auto_connect: false,
            enable_audio_io: true,
        },
    );
    let handle = harness.spawn_with_audio(Some(audio_io), true);

    assert_eq!(runtime.status().voice_state, VoiceState::Standby);
    assert!(state.lock().unwrap().connect_calls.is_empty());

    // Emit speech so LocalSpeechDetector wakes the harness and flushes pre-roll frames.
    emit_speech.store(true, Ordering::Relaxed);
    wait_for("wake on local speech", || {
        !state.lock().unwrap().connect_calls.is_empty()
    })
    .await;
    wait_for("pre-roll audio flushed", || {
        !state.lock().unwrap().sent_audio.is_empty()
    })
    .await;

    // Stop speech and verify idle sleep closes the session.
    emit_speech.store(false, Ordering::Relaxed);
    wait_for("idle sleep closes session", || {
        state.lock().unwrap().close_count >= 1
    })
    .await;
    assert_eq!(runtime.status().voice_state, VoiceState::Standby);

    // Wake via PTT.
    let _ = runtime.execute_ctl(CtlRequest::PttDown).await;
    wait_for("wake on PTT", || {
        state.lock().unwrap().connect_calls.len() >= 2
    })
    .await;

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_streams_connected_mic_continuously_and_defaults_to_15s_idle_sleep() {
    assert_eq!(HarnessConfig::default().idle_sleep_ms, 15_000);

    let (runtime, _store) = test_runtime();
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Openai, SessionUpdateSupport::InPlace);

    let emit_speech = Arc::new(AtomicBool::new(false));
    let audio_io = Box::new(FakeAudioIo::new(emit_speech.clone()));

    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Openai,
            idle_sleep_ms: 400,
            idle_check_interval: Duration::from_millis(40),
            auto_connect: false,
            enable_audio_io: true,
        },
    );
    let handle = harness.spawn_with_audio(Some(audio_io), true);

    // Silence in Standby must neither wake nor stream audio.
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(state.lock().unwrap().connect_calls.is_empty());
    assert!(state.lock().unwrap().sent_audio.is_empty());
    assert_eq!(runtime.status().voice_state, VoiceState::Standby);

    // Speech wakes out of Standby and flushes pre-roll frames.
    emit_speech.store(true, Ordering::Relaxed);
    wait_for("wake on local speech", || {
        !state.lock().unwrap().connect_calls.is_empty()
    })
    .await;
    wait_for("pre-roll audio flushed", || {
        !state.lock().unwrap().sent_audio.is_empty()
    })
    .await;

    // While connected, silence frames must keep streaming continuously (Option A).
    emit_speech.store(false, Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let sent_after_speech = state.lock().unwrap().sent_audio.len();
    wait_for("connected silence continues streaming", || {
        state.lock().unwrap().sent_audio.len() > sent_after_speech
    })
    .await;
    assert_eq!(state.lock().unwrap().close_count, 0);

    // Idle sleep still disconnects once silence exceeds idle_sleep_ms.
    wait_for("idle sleep closes session after silence", || {
        state.lock().unwrap().close_count >= 1
    })
    .await;
    assert_eq!(runtime.status().voice_state, VoiceState::Standby);

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_refreshes_instructions_silently_on_silent_context_sync_when_idle() {
    let (runtime, store) = test_runtime();
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Openai, SessionUpdateSupport::InPlace);

    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Openai,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);

    wait_for("connect", || {
        !state.lock().unwrap().connect_calls.is_empty()
    })
    .await;

    let mut w = sample_agent("w1", "Docs", AgentStatus::Running);
    w.last_turn_source = Some(hypersession_core::TurnSource::Keyboard);
    store.upsert_agent(&w).unwrap();
    store.set_focus(Some("w1")).unwrap();

    // Focused keyboard turn triggers SilentContextSync -> harness refreshes instructions in place
    // without injecting synthetic user turn prompts or send_silent_context.
    runtime
        .process_agent_event(AgentEvent::TurnStarted {
            cli: AgentCli::Omp,
            pid: 1001,
            source: Some(hypersession_core::TurnSource::Keyboard),
        })
        .await
        .unwrap();
    runtime
        .process_agent_event(AgentEvent::TurnCompleted {
            cli: AgentCli::Omp,
            pid: 1001,
            session_id: None,
            kitty_focused: Some(true),
            error: None,
            canceled: false,
        })
        .await
        .unwrap();

    wait_for("silent instruction refresh after focused keyboard turn", || {
        state
            .lock()
            .unwrap()
            .update_calls
            .iter()
            .any(|c| c.instructions.contains("Docs"))
    })
    .await;
    assert!(state.lock().unwrap().sent_silent.is_empty());
    assert!(state.lock().unwrap().sent_user_text.is_empty());

    handle.shutdown().await;
}

#[test]
fn harness_refreshes_voice_config_from_sqlite_live() {
    let (runtime, store) = test_runtime();
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Openai, SessionUpdateSupport::InPlace);

    let mut harness = OrchestratorHarness::new(
        runtime,
        registry,
        make_models(model),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Openai,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: false,
            enable_audio_io: false,
        },
    );

    // Empty settings table returns false and does not call apply_settings_entries.
    assert!(!harness.refresh_voice_config_from_store());
    assert!(state.lock().unwrap().applied_settings.is_empty());

    // Saving settings to SQLite pushes entries to all models without disrupting sessions.
    let mut cfg = AppConfig::defaults(PathBuf::from("/tmp/h.db"), PathBuf::from("/tmp/h.sock"));
    cfg.openai_api_key = Some("sk-oa-refreshed".into());
    cfg.voice_idle_sleep_ms = 12_345;
    store.save_settings(&cfg).unwrap();

    assert!(harness.refresh_voice_config_from_store());
    let applied = state.lock().unwrap().applied_settings.clone();
    assert_eq!(applied.len(), 1);
    assert_eq!(
        applied[0].get("openai_api_key").and_then(|v| v.as_deref()),
        Some("sk-oa-refreshed")
    );
    assert_eq!(
        applied[0]
            .get("voice_idle_sleep_ms")
            .and_then(|v| v.as_deref()),
        Some("12345")
    );
    assert_eq!(state.lock().unwrap().close_count, 0);
}

#[tokio::test]
async fn harness_defers_tool_registry_update_until_in_flight_tool_completes() {
    let (runtime, _store) = test_runtime();
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let started = Arc::new(Notify::new());
    let was_cancelled = Arc::new(AtomicBool::new(false));
    let release = Arc::new(Notify::new());
    registry.register(Arc::new(ProgressCancelTool {
        name: "blocking_tool",
        started: started.clone(),
        was_cancelled: was_cancelled.clone(),
        release: release.clone(),
    }));

    let (model, state) = FakeRealtimeModel::new(
        VoiceProvider::Gemini,
        SessionUpdateSupport::ReconnectRequired,
    );
    let harness = OrchestratorHarness::new(
        runtime,
        registry.clone(),
        make_models(model.clone()),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Gemini,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);

    wait_for("initial connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-block".into(),
        name: "blocking_tool".into(),
        arguments: json!({}),
    });
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();

    // Mutate registry while tool is running -> must NOT reconnect or cancel yet.
    registry.set_tool_enabled("list_projects", false).unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(state.lock().unwrap().connect_calls.len(), 1);
    assert!(!was_cancelled.load(Ordering::SeqCst));

    // Release tool -> output is sent, but reconnect stays deferred until post-tool TurnBoundary.
    release.notify_one();
    wait_for("tool output sent for blocking tool", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-block")
    })
    .await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(state.lock().unwrap().connect_calls.len(), 1);
    assert!(!was_cancelled.load(Ordering::SeqCst));

    model.emit(ModelEvent::TurnBoundary {
        provider: VoiceProvider::Gemini,
        response_id: None,
    });
    wait_for("deferred reconnect after tool completion", || {
        state.lock().unwrap().connect_calls.len() == 2
    })
    .await;
    assert!(!was_cancelled.load(Ordering::SeqCst));

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_coalesces_tool_bursts_and_skips_noop_updates() {
    let (runtime, _store) = test_runtime();
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Openai, SessionUpdateSupport::InPlace);

    let harness = OrchestratorHarness::new(
        runtime,
        registry.clone(),
        make_models(model.clone()),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Openai,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);

    wait_for("initial connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    // Enter active speech so updates are deferred.
    model.emit(ModelEvent::SpeechStarted);
    tokio::time::sleep(Duration::from_millis(40)).await;

    // Rapid burst that ends back at the original tool set -> no-op, sends 0 updates.
    registry.set_tool_enabled("list_projects", false).unwrap();
    registry.set_tool_enabled("list_projects", true).unwrap();
    model.emit(ModelEvent::SpeechStopped);
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        state.lock().unwrap().update_tools_calls.len(),
        0,
        "no-op burst returning to last_synced_tools must send no update"
    );

    // Burst of two distinct removals while speaking -> coalesces into 1 update on SpeechStopped.
    model.emit(ModelEvent::SpeechStarted);
    tokio::time::sleep(Duration::from_millis(40)).await;
    registry.set_tool_enabled("list_projects", false).unwrap();
    registry.set_tool_enabled("archive_agent", false).unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(state.lock().unwrap().update_tools_calls.len(), 0);

    model.emit(ModelEvent::SpeechStopped);
    wait_for("coalesced update_tools on SpeechStopped", || {
        state.lock().unwrap().update_tools_calls.len() == 1
    })
    .await;
    assert_eq!(state.lock().unwrap().update_tools_calls[0].len(), 13);

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_falls_back_to_reconnect_when_update_tools_unsupported() {
    let (runtime, _store) = test_runtime();
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Openai, SessionUpdateSupport::InPlace);
    state.lock().unwrap().fail_update_tools_unsupported = true;

    let harness = OrchestratorHarness::new(
        runtime,
        registry.clone(),
        make_models(model),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Openai,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);

    wait_for("initial connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    registry.set_tool_enabled("list_projects", false).unwrap();
    wait_for("reconnect fallback on UnsupportedSessionUpdate", || {
        state.lock().unwrap().connect_calls.len() == 2
    })
    .await;
    assert_eq!(state.lock().unwrap().close_count, 1);
    assert_eq!(state.lock().unwrap().connect_calls[1].0.tools.len(), 14);

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_deduplicates_silent_context_sync_in_sqlite_and_on_wake() {
    let (runtime, store) = test_runtime();
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Openai, SessionUpdateSupport::InPlace);

    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Openai,
            idle_sleep_ms: 120,
            idle_check_interval: Duration::from_millis(40),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);

    wait_for("initial connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    let mut w = sample_agent("w1", "Docs", AgentStatus::Running);
    w.last_turn_source = Some(hypersession_core::TurnSource::Keyboard);
    store.upsert_agent(&w).unwrap();
    store.set_focus(Some("w1")).unwrap();

    // Connected focused keyboard turn -> refreshed silently in place with NO [CONTEXT_SYNC] SQLite row.
    runtime
        .process_agent_event(AgentEvent::TurnStarted {
            cli: AgentCli::Omp,
            pid: 1001,
            source: Some(hypersession_core::TurnSource::Keyboard),
        })
        .await
        .unwrap();
    runtime
        .process_agent_event(AgentEvent::TurnCompleted {
            cli: AgentCli::Omp,
            pid: 1001,
            session_id: None,
            kitty_focused: Some(true),
            error: None,
            canceled: false,
        })
        .await
        .unwrap();

    wait_for("silent instruction refresh", || {
        !state.lock().unwrap().update_calls.is_empty()
    })
    .await;
    // Allow harness loop to process any follow-up event handling.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(state.lock().unwrap().sent_silent.is_empty());

    let sync_rows: Vec<_> = store
        .list_orchestrator_messages(20)
        .unwrap()
        .into_iter()
        .filter(|m| m.role == OrchestratorRole::System && m.text.contains("[CONTEXT_SYNC]"))
        .collect();
    assert!(
        sync_rows.is_empty(),
        "TurnCompleted must not write obsolete [CONTEXT_SYNC] system messages to SQLite"
    );

    // Wait for idle sleep into Standby.
    wait_for("idle sleep", || state.lock().unwrap().close_count >= 1).await;

    // Emit another focused keyboard turn while in Standby.
    runtime
        .process_agent_event(AgentEvent::TurnStarted {
            cli: AgentCli::Omp,
            pid: 1001,
            source: Some(hypersession_core::TurnSource::Keyboard),
        })
        .await
        .unwrap();
    runtime
        .process_agent_event(AgentEvent::TurnCompleted {
            cli: AgentCli::Omp,
            pid: 1001,
            session_id: None,
            kitty_focused: Some(true),
            error: None,
            canceled: false,
        })
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        store
            .list_orchestrator_messages(20)
            .unwrap()
            .iter()
            .filter(|m| m.role == OrchestratorRole::System && m.text.contains("[CONTEXT_SYNC]"))
            .count()
            == 0
    );

    // Wake via PTT -> resumed session must NOT inject any synthetic silent context messages.
    let _ = runtime.execute_ctl(CtlRequest::PttDown).await;
    wait_for("resumed reconnect", || {
        state.lock().unwrap().connect_calls.len() == 2
    })
    .await;
    tokio::time::sleep(Duration::from_millis(60)).await;

    {
        let st = state.lock().unwrap();
        assert!(st.connect_calls[1].1, "second connect must be resumed=true");
        assert!(
            st.sent_silent.is_empty(),
            "standby wake must never inject synthetic silent context messages"
        );
        assert!(st.sent_user_text.is_empty());
    }

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_waits_for_local_playback_drain_before_silent_instruction_refresh_and_reconnects_cleanly() {
    let (runtime, store) = test_runtime();
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Openai, SessionUpdateSupport::InPlace);

    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model.clone()),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Openai,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(30),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let playback_ring = harness.playback_ring().clone();
    let handle = harness.spawn_with_audio(None, false);

    wait_for("initial connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    // Buffer 200ms of local playback audio so the session is NOT yet completely idle.
    playback_ring.push(&vec![0.1_f32; 48_000 / 5]);
    assert!(playback_ring.buffered_ms() >= 200);

    let mut w1 = sample_agent("w1", "PlaybackAgent", AgentStatus::Completed);
    w1.last_summary = Some("Finished".to_string());
    store.upsert_agent(&w1).unwrap();
    runtime.switch_focus("w1").await.unwrap();

    // Must NOT refresh instructions while queued local playback remains.
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        state.lock().unwrap().update_calls.is_empty(),
        "must wait until local playback ring drains before refreshing session instructions"
    );

    // Drain local playback -> idle tick should flush the silent instruction refresh in place.
    playback_ring.flush();
    wait_for("silent instruction refresh after playback drain", || {
        state.lock().unwrap().update_calls.len() == 1
    })
    .await;
    assert!(state.lock().unwrap().sent_user_text.is_empty());
    assert!(
        state.lock().unwrap().update_calls[0]
            .instructions
            .contains("PlaybackAgent")
    );

    // When update_session returns UnsupportedSessionUpdate, harness reconnects silently
    // without injecting spoken prompts.
    state.lock().unwrap().fail_update_session_unsupported = true;
    let mut w2 = sample_agent("w2", "ReconnectAgent", AgentStatus::NeedsInput);
    w2.pid = 2002;
    store.upsert_agent(&w2).unwrap();
    runtime
        .process_agent_event(AgentEvent::NeedsInput {
            cli: AgentCli::Omp,
            pid: 2002,
            question: hypersession_core::PendingQuestion {
                request_id: "req-1".into(),
                question: "Proceed?".into(),
                options: Vec::new(),
                multi_select: false,
                questions: Vec::new(),
                current_index: 0,
                answered: Vec::new(),
                raw_html: None,
                created_at: "2026-12-25T00:00:00Z".into(),
            },
        })
        .await
        .unwrap();

    wait_for("silent reconnect fallback on UnsupportedSessionUpdate", || {
        state.lock().unwrap().connect_calls.len() == 2
    })
    .await;
    assert!(state.lock().unwrap().sent_user_text.is_empty());
    assert!(
        state.lock().unwrap().connect_calls[1]
            .0
            .instructions
            .contains("ReconnectAgent")
    );

    handle.shutdown().await;
}

struct StubTool {
    name: &'static str,
    response: Value,
}

#[async_trait]
impl Tool for StubTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.to_string(),
            group: "test".to_string(),
            description: "stub tool for harness log tests".to_string(),
            parameters: json!({ "type": "object", "properties": {}, "required": [] }),
        }
    }

    fn format_log(&self, args: &Value, output: &Value) -> (bool, String) {
        match self.name {
            "call_skill" => {
                let extra = output
                    .get("skill")
                    .and_then(Value::as_str)
                    .or_else(|| output.get("query").and_then(Value::as_str))
                    .or_else(|| args.get("skill").and_then(Value::as_str));
                let parts: Vec<&str> = extra.into_iter().collect();
                hypersession_tools::default_format_tool_log(
                    self.name,
                    args,
                    output,
                    &parts,
                    Some("status"),
                )
            }
            "control_agent_cli" => {
                let parts: Vec<&str> = args
                    .get("action")
                    .and_then(Value::as_str)
                    .into_iter()
                    .collect();
                hypersession_tools::default_format_tool_log(self.name, args, output, &parts, None)
            }
            "reset_agent_branch" => {
                let parts: Vec<&str> = args
                    .get("baseBranch")
                    .and_then(Value::as_str)
                    .into_iter()
                    .collect();
                hypersession_tools::default_format_tool_log(self.name, args, output, &parts, None)
            }
            _ => hypersession_tools::default_format_tool_log(self.name, args, output, &[], None),
        }
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> Result<Value, String> {
        Ok(self.response.clone())
    }
}

#[tokio::test]
async fn harness_persists_enriched_tool_logs_including_call_skill() {
    let (runtime, store) = test_runtime();
    let registry = Arc::new(hypersession_tools::ToolRegistry::new());
    registry.register(Arc::new(StubTool {
        name: "dispatch_to_agent",
        response: json!({ "agent": { "name": "Nav" }, "mode": "steer" }),
    }));
    registry.register(Arc::new(StubTool {
        name: "switch_focus",
        response: json!({ "agent": { "name": "Auth" } }),
    }));
    registry.register(Arc::new(StubTool {
        name: "call_skill",
        response: json!({ "status": "dispatched", "agent": { "name": "Nav" }, "skill": "grill-me", "ok": true }),
    }));
    registry.register(Arc::new(StubTool {
        name: "control_agent_cli",
        response: json!({ "agent": { "name": "Nav" } }),
    }));
    registry.register(Arc::new(StubTool {
        name: "reset_agent_branch",
        response: json!({ "agent": { "name": "Nav" } }),
    }));
    registry.register(Arc::new(StubTool {
        name: "list_agents",
        response: json!({ "agents": [] }),
    }));

    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Openai, SessionUpdateSupport::InPlace);

    let harness = OrchestratorHarness::new(
        runtime,
        registry.clone(),
        make_models(model.clone()),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Openai,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);

    wait_for("initial connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    let requests = vec![
        ("c1", "dispatch_to_agent", json!({ "agent": "Nav", "message": "fix nav" })),
        ("c2", "switch_focus", json!({ "agent": "Auth" })),
        ("c3", "call_skill", json!({ "agent": "Nav", "skill": "grill-me" })),
        ("c4", "control_agent_cli", json!({ "agent": "Nav", "action": "compact" })),
        ("c5", "reset_agent_branch", json!({ "agent": "Nav", "baseBranch": "main" })),
        ("c6", "list_agents", json!({})),
    ];
    for (call_id, name, arguments) in requests {
        model.emit(ModelEvent::ToolCallRequested {
            call_id: call_id.to_string(),
            name: name.to_string(),
            arguments,
        });
    }

    wait_for("all 6 tool logs persisted", || {
        store
            .list_orchestrator_messages(20)
            .unwrap()
            .iter()
            .filter(|m| m.role == OrchestratorRole::Tool)
            .count()
            == 6
    })
    .await;

    // Now test call_skill not_found outcome (ok: false, status: "not_found", no "error" field).
    registry.register(Arc::new(StubTool {
        name: "call_skill",
        response: json!({ "status": "not_found", "agentId": "w1", "query": "missing-skill", "suggestions": [], "ok": false }),
    }));
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c7".to_string(),
        name: "call_skill".to_string(),
        arguments: json!({ "agent": "Nav", "skill": "missing-skill" }),
    });

    // And an error outcome for dispatch_to_agent.
    registry.register(Arc::new(StubTool {
        name: "dispatch_to_agent",
        response: json!({ "ok": false, "error": "agent not found" }),
    }));
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c8".to_string(),
        name: "dispatch_to_agent".to_string(),
        arguments: json!({ "agent": "Ghost", "message": "hi" }),
    });

    wait_for("all 8 tool logs persisted", || {
        store
            .list_orchestrator_messages(20)
            .unwrap()
            .iter()
            .filter(|m| m.role == OrchestratorRole::Tool)
            .count()
            == 8
    })
    .await;

    let tool_texts: Vec<String> = store
        .list_orchestrator_messages(20)
        .unwrap()
        .into_iter()
        .filter(|m| m.role == OrchestratorRole::Tool)
        .map(|m| m.text)
        .collect();

    assert!(tool_texts.contains(&"dispatch_to_agent(Nav): ok".to_string()), "got: {tool_texts:?}");
    assert!(tool_texts.contains(&"switch_focus(Auth): ok".to_string()), "got: {tool_texts:?}");
    assert!(tool_texts.contains(&"call_skill(Nav, grill-me): ok".to_string()), "got: {tool_texts:?}");
    assert!(tool_texts.contains(&"control_agent_cli(Nav, compact): ok".to_string()), "got: {tool_texts:?}");
    assert!(tool_texts.contains(&"reset_agent_branch(Nav, main): ok".to_string()), "got: {tool_texts:?}");
    assert!(tool_texts.contains(&"list_agents: ok".to_string()), "got: {tool_texts:?}");
    assert!(tool_texts.contains(&"call_skill(Nav, missing-skill): not_found".to_string()), "got: {tool_texts:?}");
    assert!(tool_texts.contains(&"dispatch_to_agent(Ghost): error: agent not found".to_string()), "got: {tool_texts:?}");

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_compacts_orchestrator_history_asynchronously_on_sleep() {
    let (runtime, store) = test_runtime();
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Openai, SessionUpdateSupport::InPlace);

    for i in 1..=14 {
        store
            .append_orchestrator_message(&OrchestratorMessage {
                id: format!("hm-{i:02}"),
                role: if i % 2 == 1 {
                    OrchestratorRole::User
                } else {
                    OrchestratorRole::Assistant
                },
                text: format!("conversation turn {i}"),
                tool_name: None,
                tool_ok: None,
                provider: Some(VoiceProvider::Openai),
                created_at: format!("2026-12-25T00:00:{i:02}Z"),
                updated_at: format!("2026-12-25T00:00:{i:02}Z"),
            })
            .unwrap();
    }

    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Openai,
            idle_sleep_ms: 120,
            idle_check_interval: Duration::from_millis(30),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);

    wait_for("initial connect", || {
        !state.lock().unwrap().connect_calls.is_empty()
    })
    .await;

    // Idle sleep closes the session and triggers async rolling compaction.
    wait_for("idle sleep and compaction", || {
        state.lock().unwrap().close_count >= 1
            && store
                .get_orchestrator_history_summary()
                .ok()
                .flatten()
                .is_some()
    })
    .await;

    let (summary, cursor) = store
        .get_orchestrator_history_summary()
        .unwrap()
        .expect("compacted summary persisted");
    assert!(summary.contains("conversation turn 1"));
    assert_eq!(cursor, "hm-08");

    // Waking again sends the rolling summary and only post-cursor recent messages.
    let _ = runtime.execute_ctl(CtlRequest::PttDown).await;
    wait_for("reconnect after sleep", || {
        state.lock().unwrap().connect_calls.len() >= 2
    })
    .await;

    let resumed_instructions = state.lock().unwrap().connect_calls[1].0.instructions.clone();
    let summary_pos = resumed_instructions
        .find("Earlier conversation summary:")
        .expect("resumed prompt includes earlier summary");
    let recent_pos = resumed_instructions
        .find("Recent conversation context (oldest to newest):")
        .expect("resumed prompt includes recent context");
    assert!(summary_pos < recent_pos);
    let recent = &resumed_instructions[recent_pos..];
    assert!(recent.contains("conversation turn 9"));
    assert!(recent.contains("conversation turn 14"));

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_gemini_zero_tools_reconnects_then_updates_in_place() {
    let (runtime, _store) = test_runtime();
    let registry = Arc::new(hypersession_tools::ToolRegistry::new());
    let started = Arc::new(Notify::new());
    let was_cancelled = Arc::new(AtomicBool::new(false));
    let release = Arc::new(Notify::new());

    // Custom fake matching Gemini Live's session-level update_support rule:
    // ReconnectRequired if started with 0 tools; InPlace once started with tools.
    struct GeminiRuleModel {
        state: Arc<Mutex<FakeModelState>>,
        event_txs: Mutex<Vec<mpsc::UnboundedSender<ModelEvent>>>,
    }
    struct GeminiRuleSession {
        started_with_tools: bool,
        state: Arc<Mutex<FakeModelState>>,
        rx: mpsc::UnboundedReceiver<ModelEvent>,
    }
    #[async_trait]
    impl RealtimeModel for GeminiRuleModel {
        fn provider(&self) -> VoiceProvider {
            VoiceProvider::Gemini
        }
        fn has_api_key(&self) -> bool {
            true
        }
        fn update_support(&self) -> SessionUpdateSupport {
            SessionUpdateSupport::InPlace
        }
        async fn connect(
            &self,
            config: &SessionConfig,
            resumed: bool,
        ) -> Result<Box<dyn RealtimeSession>, VoiceError> {
            self.state
                .lock()
                .unwrap()
                .connect_calls
                .push((config.clone(), resumed));
            let (tx, rx) = mpsc::unbounded_channel();
            self.event_txs.lock().unwrap().push(tx);
            Ok(Box::new(GeminiRuleSession {
                started_with_tools: !config.tools.is_empty(),
                state: self.state.clone(),
                rx,
            }))
        }
    }
    #[async_trait]
    impl RealtimeSession for GeminiRuleSession {
        fn provider(&self) -> VoiceProvider {
            VoiceProvider::Gemini
        }
        fn update_support(&self) -> SessionUpdateSupport {
            if !self.started_with_tools {
                SessionUpdateSupport::ReconnectRequired
            } else {
                SessionUpdateSupport::InPlace
            }
        }
        async fn send_audio_pcm16(&mut self, _pcm16_le: &[u8]) -> Result<(), VoiceError> {
            Ok(())
        }
        async fn send_silent_context(&mut self, _text: &str) -> Result<(), VoiceError> {
            Ok(())
        }
        async fn send_user_text_and_respond(&mut self, _text: &str) -> Result<(), VoiceError> {
            Ok(())
        }
        async fn send_tool_output(
            &mut self,
            _call_id: &str,
            _tool_name: &str,
            _output: &Value,
        ) -> Result<(), VoiceError> {
            Ok(())
        }
        async fn update_session(&mut self, config: &SessionConfig) -> Result<(), VoiceError> {
            if !self.started_with_tools && !config.tools.is_empty() {
                return Err(VoiceError::UnsupportedSessionUpdate("gemini"));
            }
            self.state.lock().unwrap().update_calls.push(config.clone());
            Ok(())
        }
        async fn update_tools(&mut self, tools: &[ToolSpec]) -> Result<(), VoiceError> {
            if !self.started_with_tools && !tools.is_empty() {
                return Err(VoiceError::UnsupportedSessionUpdate("gemini"));
            }
            self.state
                .lock()
                .unwrap()
                .update_tools_calls
                .push(tools.to_vec());
            Ok(())
        }
        async fn next_event(&mut self) -> Result<Option<ModelEvent>, VoiceError> {
            Ok(self.rx.recv().await)
        }
        async fn close(&mut self) -> Result<(), VoiceError> {
            self.state.lock().unwrap().close_count += 1;
            Ok(())
        }
    }

    let state = Arc::new(Mutex::new(FakeModelState::default()));
    let model = Arc::new(GeminiRuleModel {
        state: state.clone(),
        event_txs: Mutex::new(Vec::new()),
    });

    let harness = OrchestratorHarness::new(
        runtime,
        registry.clone(),
        make_models(model),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Gemini,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);

    // Initial connect with 0 tools.
    wait_for("initial 0-tool connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;
    assert!(state.lock().unwrap().connect_calls[0].0.tools.is_empty());

    // Adding a tool to a 0-tool non-minimal session forces a reconnect.
    registry.register(Arc::new(ProgressCancelTool {
        name: "tool_a",
        started: started.clone(),
        was_cancelled: was_cancelled.clone(),
        release: release.clone(),
    }));
    wait_for("reconnect when adding tool to 0-tool session", || {
        state.lock().unwrap().connect_calls.len() == 2
    })
    .await;
    assert_eq!(state.lock().unwrap().close_count, 1);
    assert_eq!(state.lock().unwrap().connect_calls[1].0.tools.len(), 1);

    // Now that the session started with tools, removing all tools updates in place.
    registry.unregister("tool_a");
    wait_for("in-place empty update_tools after session has tools", || {
        state.lock().unwrap().update_tools_calls.len() == 1
    })
    .await;
    assert_eq!(state.lock().unwrap().connect_calls.len(), 2);
    assert!(state.lock().unwrap().update_tools_calls[0].is_empty());

    handle.shutdown().await;
}

#[tokio::test]
async fn controller_save_settings_refreshes_summarizer_and_harness_live() {
    use hypersession_core::{
        AttentionReason, FrontendCommand, RuntimeFrontend, SummaryInput, TranscriptExcerpt,
    };
    use hypersession_orchestrator::OrchestratorController;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(tokio::sync::Mutex::new(None::<String>));
    let captured_clone = captured.clone();
    let body = serde_json::json!({
        "choices": [{
            "message": {
                "content": serde_json::json!({
                    "status": "completed",
                    "summary": "Refreshed via controller.",
                    "needs_from_user": null
                }).to_string()
            }
        }]
    })
    .to_string();

    let server = tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                match stream.read(&mut tmp).await {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&tmp[..n]);
                        let s = String::from_utf8_lossy(&buf);
                        if let Some(header_end) = s.find("\r\n\r\n") {
                            let content_len = s[..header_end]
                                .lines()
                                .find_map(|line| {
                                    let (k, v) = line.split_once(':')?;
                                    if k.eq_ignore_ascii_case("content-length") {
                                        v.trim().parse::<usize>().ok()
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(0);
                            if buf.len() >= header_end + 4 + content_len {
                                break;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            *captured_clone.lock().await = Some(String::from_utf8_lossy(&buf).into_owned());
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });

    let (runtime, _store) = test_runtime();
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let controller = OrchestratorController::new(runtime.clone(), registry.clone());
    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Openai, SessionUpdateSupport::InPlace);

    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Openai,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: false,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);

    let mut cfg = AppConfig::defaults(PathBuf::from("/tmp/c.db"), PathBuf::from("/tmp/c.sock"));
    cfg.openai_api_key = Some("sk-oa-live".into());
    cfg.summarizer_api_url = format!("http://{addr}/v1/chat/completions");
    cfg.summarizer_api_key = Some("sk-sum-live".into());
    cfg.summarizer_model = "gemini-3.5-flash-lite".into();

    controller
        .execute(FrontendCommand::SaveSettings { config: cfg })
        .await
        .unwrap();

    // Live TurnSummarizer updates immediately without restarting runtime.
    let res = runtime
        .summarizer()
        .summarize(&SummaryInput {
            agent_name: "Nav".into(),
            reason: AttentionReason::Completed,
            pending_question_text: None,
            error_message: None,
            transcript: vec![TranscriptExcerpt {
                role: "assistant".into(),
                text: "Done.".into(),
            }],
        })
        .await;
    server.await.unwrap();
    assert!(!res.used_fallback);
    assert_eq!(res.summary, "Refreshed via controller.");
    let raw_req = captured.lock().await.clone().expect("request captured");
    assert!(raw_req.to_ascii_lowercase().contains("authorization: bearer sk-sum-live"));
    assert!(raw_req.contains("\"model\":\"gemini-3.5-flash-lite\""));

    // Runtime revision change wakes harness so it refreshes settings from SQLite.
    wait_for("harness applies saved settings on runtime revision", || {
        state.lock().unwrap().applied_settings.iter().any(|m| {
            m.get("summarizer_model").and_then(|v| v.as_deref()) == Some("gemini-3.5-flash-lite")
        })
    })
    .await;

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_idle_create_agent_without_prompt_launches_idle_and_shifts_focus() {
    let dir = tempfile::tempdir().unwrap();
    let projects_root = dir.path().join("projects");
    let repo = projects_root.join("alpha");
    std::fs::create_dir_all(&repo).unwrap();
    let run_git = |args: &[&str]| {
        let st = std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .status()
            .unwrap();
        assert!(st.success(), "git {:?} failed", args);
    };
    run_git(&["init", "-b", "main"]);
    run_git(&["config", "user.email", "test@example.com"]);
    run_git(&["config", "user.name", "Test"]);
    std::fs::write(repo.join("README.md"), "# alpha\n").unwrap();
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "init"]);

    let db = dir.path().join("hs.db");
    let sock = dir.path().join("hs.sock");
    let mut env = HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    env.insert(
        "PROJECT_ROOTS".into(),
        projects_root.to_string_lossy().into_owned(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();

    let store = Arc::new(Store::open(&db).unwrap());
    let backend = Arc::new(hypersession_terminal::test_support::FakeAgentBackend::default().with_kitty_spawn());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Gemini, SessionUpdateSupport::InPlace);

    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model.clone()),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Gemini,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);

    wait_for("initial connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-idle".to_string(),
        name: "create_agent".to_string(),
        arguments: json!({ "project": "alpha" }),
    });

    wait_for("create_agent tool output delivered", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, name, _)| id == "c-idle" && name == "create_agent")
    })
    .await;

    let output = state
        .lock()
        .unwrap()
        .sent_tool_outputs
        .iter()
        .find(|(id, _, _)| id == "c-idle")
        .unwrap()
        .2
        .clone();
    assert_eq!(output["ok"], true, "{output}");
    assert_eq!(output["agent"]["status"], "idle", "{output}");
    let agent_id = output["agent"]["id"].as_str().unwrap().to_string();

    let spawned = backend.spawned.lock().unwrap();
    assert_eq!(spawned.len(), 1);
    assert_eq!(spawned[0].prompt, None);
    drop(spawned);

    assert_eq!(store.get_focus().unwrap().as_deref(), Some(agent_id.as_str()));
    let persisted = store.get_agent(&agent_id).unwrap().expect("agent persisted");
    assert_eq!(persisted.status, AgentStatus::Idle);
    assert_eq!(
        backend.presented_agent_ids.lock().unwrap().as_slice(),
        &[agent_id]
    );

    handle.shutdown().await;
}

async fn spawn_refiner_mock(
    responses: Vec<(&'static str, String, Duration)>,
) -> (
    String,
    Arc<tokio::sync::Mutex<Vec<String>>>,
    tokio::task::JoinHandle<()>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let captured_clone = captured.clone();

    let handle = tokio::spawn(async move {
        for (status_line, body, delay) in responses {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                match stream.read(&mut tmp).await {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&tmp[..n]);
                        let s = String::from_utf8_lossy(&buf);
                        if let Some(header_end) = s.find("\r\n\r\n") {
                            let headers = &s[..header_end];
                            let content_len = headers
                                .lines()
                                .find_map(|line| {
                                    let (k, v) = line.split_once(':')?;
                                    if k.eq_ignore_ascii_case("content-length") {
                                        v.trim().parse::<usize>().ok()
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(0);
                            if buf.len() >= header_end + 4 + content_len {
                                break;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            captured_clone
                .lock()
                .await
                .push(String::from_utf8_lossy(&buf).into_owned());
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let resp = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });

    (format!("http://{addr}/v1/chat/completions"), captured, handle)
}

fn refiner_ok_body(text: &str) -> String {
    serde_json::json!({
        "choices": [{
            "message": {
                "content": serde_json::json!({
                    "outcome": "ready",
                    "prompt": text,
                    "question": null,
                    "default_suggestion": null
                }).to_string()
            }
        }]
    })
    .to_string()
}

fn gate_needs_clarification_body(question: &str, default_suggestion: Option<&str>) -> String {
    serde_json::json!({
        "choices": [{
            "message": {
                "content": serde_json::json!({
                    "outcome": "needs_clarification",
                    "prompt": null,
                    "question": question,
                    "default_suggestion": default_suggestion
                }).to_string()
            }
        }]
    })
    .to_string()
}

fn setup_dispatch_harness(
    summarizer_url: String,
    summarizer_key: Option<&str>,
) -> (
    Arc<DaemonRuntime>,
    Arc<Store>,
    Arc<hypersession_terminal::test_support::FakeAgentBackend>,
    Arc<FakeRealtimeModel>,
    Arc<Mutex<FakeModelState>>,
    OrchestratorHarnessHandle,
) {
    let mut env = HashMap::new();
    env.insert("SUMMARIZER_API_URL".into(), summarizer_url);
    env.insert("SUMMARIZER_MODEL".into(), "gemini-3.5-flash-lite".into());
    env.insert("PROMPT_CLARIFICATION_MODE".into(), "supervisor".into());
    if let Some(key) = summarizer_key {
        env.insert("SUMMARIZER_API_KEY".into(), key.into());
    }
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open_in_memory().unwrap());
    let agent = sample_agent("w-nav", "Nav", AgentStatus::Idle);
    store.upsert_agent(&agent).unwrap();
    store.set_focus(Some("w-nav")).unwrap();

    let backend = Arc::new(hypersession_terminal::test_support::FakeAgentBackend::default());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Gemini, SessionUpdateSupport::InPlace);

    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model.clone()),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Gemini,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);
    (runtime, store, backend, model, state, handle)
}

#[tokio::test]
async fn harness_refines_spoken_dispatch_keeps_compact_log_and_skips_refiner_when_buffer_empty() {
    let refined = "Refactorise la gestion du backoff dans reconnect.rs sans modifier DEFAULT_IDLE_SLEEP_MS, et ajoute un test unitaire pour le cas zero retry.";
    let (url, captured, _server) = spawn_refiner_mock(vec![(
        "200 OK",
        refiner_ok_body(refined),
        Duration::ZERO,
    )])
    .await;

    let (_runtime, store, backend, model, state, handle) =
        setup_dispatch_harness(url, Some("sk-refine"));

    wait_for("initial connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u1".into()),
        transcript: "Euh dis lui de refactorer le backoff dans reconnect.rs sans casser DEFAULT_IDLE_SLEEP_MS, et ajoute un test pour zero retry.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-ref-1".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "refactor backoff" }),
    });

    wait_for("first dispatch delivered", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-ref-1")
    })
    .await;

    {
        let dispatches = backend.dispatches.lock().unwrap();
        assert_eq!(dispatches.len(), 1);
        assert_eq!(dispatches[0].agent_id, "w-nav");
        assert_eq!(dispatches[0].message, refined);
    }

    let tool_logs: Vec<String> = store
        .list_orchestrator_messages(20)
        .unwrap()
        .into_iter()
        .filter(|m| m.role == OrchestratorRole::Tool)
        .map(|m| m.text)
        .collect();
    assert_eq!(tool_logs, vec!["dispatch_to_agent(Nav): ok".to_string()]);
    assert!(!tool_logs[0].contains("DEFAULT_IDLE_SLEEP_MS"));

    let reqs = captured.lock().await;
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].contains("refactorer le backoff"));
    drop(reqs);

    // Subsequent non-voice dispatch with empty transcript buffer bypasses the refiner.
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-text-2".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "explicit text dispatch" }),
    });

    wait_for("second dispatch delivered", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-text-2")
    })
    .await;

    {
        let dispatches = backend.dispatches.lock().unwrap();
        assert_eq!(dispatches.len(), 2);
        assert_eq!(dispatches[1].message, "explicit text dispatch");
    }
    assert_eq!(captured.lock().await.len(), 1);

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_merges_multiturn_qa_ignores_unsolicited_greeting_and_uses_pending_deltas() {
    let refined_first = "Migre la table users avec un index unique sur email tout en préservant la compatibilité SQLite.";
    let refined_second = "Ajoute un test couvrant l'index unique email.";
    let (url, captured, _server) = spawn_refiner_mock(vec![
        ("200 OK", refiner_ok_body(refined_first), Duration::ZERO),
        ("200 OK", refiner_ok_body(refined_second), Duration::ZERO),
    ])
    .await;

    let (_runtime, _store, backend, model, state, handle) =
        setup_dispatch_harness(url, Some("sk-refine"));

    wait_for("initial connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    // Unsolicited greeting before any user speech must not enter the buffer.
    model.emit(ModelEvent::AssistantTranscriptCompleted {
        transcript: "Bonjour, je suis prêt.".into(),
    });
    // Multi-turn pause + clarifying Q&A exchange.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u1".into()),
        transcript: "Euh dis lui de migrer la table users".into(),
    });
    model.emit(ModelEvent::AssistantTranscriptCompleted {
        transcript: "Avec index unique sur email ?".into(),
    });
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u2".into()),
        transcript: "Oui, et garde la compatibilité SQLite.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-qa-1".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "migrate users" }),
    });

    wait_for("first qa dispatch delivered", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-qa-1")
    })
    .await;

    assert_eq!(backend.dispatches.lock().unwrap()[0].message, refined_first);
    {
        let reqs = captured.lock().await;
        assert_eq!(reqs.len(), 1);
        let (_, body) = reqs[0].split_once("\r\n\r\n").unwrap();
        let payload: Value = serde_json::from_str(body).unwrap();
        let user_prompt = payload["messages"][1]["content"].as_str().unwrap();
        assert!(!user_prompt.contains("Bonjour, je suis prêt."), "{user_prompt}");
        let p1 = user_prompt.find("[User] Euh dis lui de migrer la table users").unwrap();
        let p2 = user_prompt.find("[Orchestrator] Avec index unique sur email ?").unwrap();
        let p3 = user_prompt.find("[User] Oui, et garde la compatibilité SQLite.").unwrap();
        assert!(p1 < p2 && p2 < p3, "turns out of order: {user_prompt}");
    }

    // Async transcription provider: deltas arrive without UserTranscriptCompleted.
    model.emit(ModelEvent::UserTranscriptDelta {
        item_id: Some("u3".into()),
        delta: "Ajoute ".into(),
    });
    model.emit(ModelEvent::UserTranscriptDelta {
        item_id: Some("u3".into()),
        delta: "un test sur l'index unique".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-delta-2".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "add test" }),
    });

    wait_for("delta dispatch delivered", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-delta-2")
    })
    .await;

    assert_eq!(backend.dispatches.lock().unwrap()[1].message, refined_second);
    {
        let reqs = captured.lock().await;
        assert_eq!(reqs.len(), 2);
        let (_, body) = reqs[1].split_once("\r\n\r\n").unwrap();
        let payload: Value = serde_json::from_str(body).unwrap();
        let user_prompt = payload["messages"][1]["content"].as_str().unwrap();
        assert!(!user_prompt.contains("migrer la table users"), "{user_prompt}");
        assert!(user_prompt.contains("[User] Ajoute un test sur l'index unique"), "{user_prompt}");
    }

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_dispatch_refiner_fallbacks_preserve_user_turns_on_missing_key_and_http_500() {
    let expected = "Fix backoff in reconnect.rs Yes keep DEFAULT_IDLE_SLEEP_MS.";

    // Case 1: missing Summarizer API key.
    let (_rt1, _st1, backend1, model1, state1, handle1) =
        setup_dispatch_harness("http://127.0.0.1:1/v1/chat/completions".into(), None);
    wait_for("missing-key connect", || {
        state1.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    model1.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u1".into()),
        transcript: "  Fix   backoff\tin reconnect.rs ".into(),
    });
    model1.emit(ModelEvent::AssistantTranscriptCompleted {
        transcript: "Keep DEFAULT_IDLE_SLEEP_MS unchanged?".into(),
    });
    model1.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u2".into()),
        transcript: "Yes keep DEFAULT_IDLE_SLEEP_MS.".into(),
    });
    model1.emit(ModelEvent::ToolCallRequested {
        call_id: "c-nokey".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "   " }),
    });
    wait_for("missing-key dispatch", || {
        state1
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-nokey")
    })
    .await;
    assert_eq!(backend1.dispatches.lock().unwrap()[0].message, expected);
    handle1.shutdown().await;

    // Case 2: HTTP 500 error prefers non-empty orchestrator_draft on fail-open.
    let (err_url, _cap, _srv) = spawn_refiner_mock(vec![(
        "500 Internal Server Error",
        "{}".into(),
        Duration::ZERO,
    )])
    .await;
    let (_rt2, _st2, backend2, model2, state2, handle2) =
        setup_dispatch_harness(err_url, Some("sk-err"));
    wait_for("http-500 connect", || {
        state2.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    model2.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u1".into()),
        transcript: "  Fix   backoff\tin reconnect.rs ".into(),
    });
    model2.emit(ModelEvent::AssistantTranscriptCompleted {
        transcript: "Keep DEFAULT_IDLE_SLEEP_MS unchanged?".into(),
    });
    model2.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u2".into()),
        transcript: "Yes keep DEFAULT_IDLE_SLEEP_MS.".into(),
    });
    model2.emit(ModelEvent::ToolCallRequested {
        call_id: "c-500".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "short paraphrase" }),
    });
    wait_for("http-500 dispatch", || {
        state2
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-500")
    })
    .await;
    assert_eq!(
        backend2.dispatches.lock().unwrap()[0].message,
        "short paraphrase"
    );
    handle2.shutdown().await;
}

#[tokio::test]
async fn harness_dispatch_watermark_preserves_mid_turn_followup_and_failed_dispatch_buffer() {
    let (url, captured, _server) = spawn_refiner_mock(vec![
        (
            "200 OK",
            refiner_ok_body("Refined parser prompt"),
            Duration::from_millis(200),
        ),
        (
            "200 OK",
            refiner_ok_body("Refined fuzz prompt"),
            Duration::ZERO,
        ),
        (
            "200 OK",
            refiner_ok_body("Refined fuzz prompt"),
            Duration::ZERO,
        ),
        (
            "200 OK",
            refiner_ok_body("Refined delta prefix"),
            Duration::from_millis(200),
        ),
        (
            "200 OK",
            refiner_ok_body("Refined delta followup"),
            Duration::ZERO,
        ),
    ])
    .await;

    let (_runtime, _store, backend, model, state, handle) =
        setup_dispatch_harness(url, Some("sk-wm"));

    wait_for("initial connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    // 1. Mid-turn completed follow-up while c1 refinement is in flight.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u1".into()),
        transcript: "Fix parser edge case".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-wm-1".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "fix parser" }),
    });
    tokio::time::sleep(Duration::from_millis(40)).await;
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u2".into()),
        transcript: "Also add fuzz test".into(),
    });

    wait_for("c-wm-1 completed", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-wm-1")
    })
    .await;
    assert_eq!(
        backend.dispatches.lock().unwrap()[0].message,
        "Refined parser prompt"
    );

    // 2. Failed dispatch must NOT clear the buffered follow-up.
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-wm-fail".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "agent": "MissingAgent", "message": "fuzz" }),
    });
    wait_for("c-wm-fail completed", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-wm-fail")
    })
    .await;
    {
        let out = state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .find(|(id, _, _)| id == "c-wm-fail")
            .unwrap()
            .2
            .clone();
        assert_eq!(out["ok"], false);
    }

    // 3. Retry dispatch to Focus still refines the preserved follow-up speech only.
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-wm-retry".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "fuzz" }),
    });
    wait_for("c-wm-retry completed", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-wm-retry")
    })
    .await;
    assert_eq!(
        backend.dispatches.lock().unwrap()[1].message,
        "Refined fuzz prompt"
    );
    {
        let reqs = captured.lock().await;
        for idx in [1usize, 2usize] {
            let (_, body) = reqs[idx].split_once("\r\n\r\n").unwrap();
            let payload: Value = serde_json::from_str(body).unwrap();
            let user_prompt = payload["messages"][1]["content"].as_str().unwrap();
            assert!(!user_prompt.contains("Fix parser edge case"), "{user_prompt}");
            assert!(user_prompt.contains("Also add fuzz test"), "{user_prompt}");
        }
    }

    // 4. Mid-turn delta appended to the same pending buffer while refinement is in flight.
    model.emit(ModelEvent::UserTranscriptDelta {
        item_id: Some("d1".into()),
        delta: "Fix lexer ".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-d-1".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "fix lexer" }),
    });
    tokio::time::sleep(Duration::from_millis(40)).await;
    model.emit(ModelEvent::UserTranscriptDelta {
        item_id: Some("d1".into()),
        delta: "and add snapshot test".into(),
    });
    wait_for("c-d-1 completed", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-d-1")
    })
    .await;

    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-d-2".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "snapshot" }),
    });
    wait_for("c-d-2 completed", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-d-2")
    })
    .await;
    assert_eq!(
        backend.dispatches.lock().unwrap()[3].message,
        "Refined delta followup"
    );
    {
        let reqs = captured.lock().await;
        let (_, body) = reqs[4].split_once("\r\n\r\n").unwrap();
        let payload: Value = serde_json::from_str(body).unwrap();
        let user_prompt = payload["messages"][1]["content"].as_str().unwrap();
        assert!(!user_prompt.contains("Fix lexer"), "{user_prompt}");
        assert!(user_prompt.contains("and add snapshot test"), "{user_prompt}");
    }

    handle.shutdown().await;
}

fn init_temp_project_repo(projects_root: &std::path::Path, name: &str) {
    let repo = projects_root.join(name);
    std::fs::create_dir_all(&repo).unwrap();
    let run_git = |args: &[&str]| {
        let st = std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .status()
            .unwrap();
        assert!(st.success(), "git {:?} failed", args);
    };
    run_git(&["init", "-b", "main"]);
    run_git(&["config", "user.email", "test@example.com"]);
    run_git(&["config", "user.name", "Test"]);
    std::fs::write(repo.join("README.md"), format!("# {name}\n")).unwrap();
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "init"]);
}

#[tokio::test]
async fn harness_create_agent_refines_inline_prompt_and_preserves_buffer_when_idle() {
    let dir = tempfile::tempdir().unwrap();
    let projects_root = dir.path().join("projects");
    init_temp_project_repo(&projects_root, "alpha");

    let refined = "Add a bounded jitter regression test to reconnect.rs without changing DEFAULT_IDLE_SLEEP_MS.";
    let (url, captured, _server) = spawn_refiner_mock(vec![
        ("200 OK", refiner_ok_body(refined), Duration::ZERO),
        ("200 OK", refiner_ok_body(refined), Duration::ZERO),
    ])
    .await;

    let db = dir.path().join("hs.db");
    let sock = dir.path().join("hs.sock");
    let mut env = HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    env.insert(
        "PROJECT_ROOTS".into(),
        projects_root.to_string_lossy().into_owned(),
    );
    env.insert("SUMMARIZER_API_URL".into(), url);
    env.insert("SUMMARIZER_API_KEY".into(), "sk-create".into());
    env.insert("PROMPT_CLARIFICATION_MODE".into(), "supervisor".into());
    env.insert("SUMMARIZER_MODEL".into(), "gemini-3.5-flash-lite".into());
    let cfg = AppConfig::from_map(&env).unwrap();

    let store = Arc::new(Store::open(&db).unwrap());
    let backend = Arc::new(hypersession_terminal::test_support::FakeAgentBackend::default().with_kitty_spawn());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Gemini, SessionUpdateSupport::InPlace);

    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model.clone()),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Gemini,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);

    wait_for("initial connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u1".into()),
        transcript: "Spawn an agent on alpha with codex branch feat/jitter named Spike and add a bounded jitter regression test to reconnect.rs without changing DEFAULT_IDLE_SLEEP_MS.".into(),
    });

    // 1. Idle create_agent without prompt must NOT call refiner or clear buffer.
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-idle-1".into(),
        name: "create_agent".into(),
        arguments: json!({ "project": "alpha" }),
    });
    wait_for("c-idle-1 done", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-idle-1")
    })
    .await;
    assert_eq!(backend.spawned.lock().unwrap()[0].prompt, None);
    assert_eq!(captured.lock().await.len(), 0);

    // 2. Idle create_agent with whitespace prompt and focus:false must NOT call refiner or clear buffer.
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-idle-2".into(),
        name: "create_agent".into(),
        arguments: json!({ "project": "alpha", "prompt": "   \n\t ", "focus": false }),
    });
    wait_for("c-idle-2 done", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-idle-2")
    })
    .await;
    assert_eq!(backend.spawned.lock().unwrap()[1].prompt, None);
    assert_eq!(captured.lock().await.len(), 0);

    // 3. Inline create_agent on unknown project refines via InlineAgentCreate, fails, and preserves buffer.
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-inline-fail".into(),
        name: "create_agent".into(),
        arguments: json!({ "project": "nonexistent", "prompt": "add jitter test" }),
    });
    wait_for("c-inline-fail done", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-inline-fail")
    })
    .await;
    assert_eq!(captured.lock().await.len(), 1);
    {
        let out = state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .find(|(id, _, _)| id == "c-inline-fail")
            .unwrap()
            .2
            .clone();
        assert_eq!(out["ok"], false);
    }

    // 4. Inline create_agent on valid project still sees preserved buffer, refines via InlineAgentCreate,
    // delivers refined prompt to backend, and clears buffer on ok == true.
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-inline-ok".into(),
        name: "create_agent".into(),
        arguments: json!({ "project": "alpha", "prompt": "short paraphrase" }),
    });
    wait_for("c-inline-ok done", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-inline-ok")
    })
    .await;
    assert_eq!(
        backend.spawned.lock().unwrap()[2].prompt.as_deref(),
        Some(refined)
    );
    {
        let reqs = captured.lock().await;
        assert_eq!(reqs.len(), 2);
        let (_, body) = reqs[1].split_once("\r\n\r\n").unwrap();
        let payload: Value = serde_json::from_str(body).unwrap();
        let user_prompt = payload["messages"][1]["content"].as_str().unwrap();
        assert!(
            user_prompt.contains("allow_clarification: true"),
            "{user_prompt}"
        );
        assert!(user_prompt.contains("Dialogue:\n"), "{user_prompt}");
        assert!(user_prompt.contains("DEFAULT_IDLE_SLEEP_MS"), "{user_prompt}");
    }

    // 5. Subsequent dispatch sees empty buffer and bypasses refiner.
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-after-create".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "verbatim follow up" }),
    });
    wait_for("c-after-create done", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-after-create")
    })
    .await;
    assert_eq!(backend.dispatches.lock().unwrap()[0].message, "verbatim follow up");
    assert_eq!(captured.lock().await.len(), 2);

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_call_skill_refines_prompted_and_clears_bare_without_refiner() {
    use hypersession_terminal::{SkillEntry, SkillKind, SkillSource};

    let refined = "Stress test the reconnect backoff bounds and preserve DEFAULT_IDLE_SLEEP_MS.";
    let (url, captured, _server) = spawn_refiner_mock(vec![
        ("200 OK", refiner_ok_body(refined), Duration::ZERO),
        ("200 OK", refiner_ok_body(refined), Duration::ZERO),
    ])
    .await;

    let (_runtime, _store, backend, model, state, handle) =
        setup_dispatch_harness(url, Some("sk-skill"));
    backend.skills.lock().unwrap().push(SkillEntry {
        name: "grill-me".into(),
        slash_command: "/grill-me".into(),
        kind: SkillKind::Skill,
        source: SkillSource::Global,
        path: PathBuf::from("/tmp/skills/grill-me/SKILL.md"),
        aliases: Vec::new(),
        behavior: hypersession_terminal::SlashCommandBehavior::AgentTurn,
    });

    wait_for("initial connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u1".into()),
        transcript: "Run grill-me to stress test the reconnect backoff bounds and keep DEFAULT_IDLE_SLEEP_MS.".into(),
    });

    // 1. Prompted call_skill on missing skill refines via Skill mode, fails (ok=false), and preserves buffer.
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-skill-miss".into(),
        name: "call_skill".into(),
        arguments: json!({ "skill": "nonexistent", "prompt": "stress test" }),
    });
    wait_for("c-skill-miss done", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-skill-miss")
    })
    .await;
    {
        let out = state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .find(|(id, _, _)| id == "c-skill-miss")
            .unwrap()
            .2
            .clone();
        assert_eq!(out["ok"], false);
    }
    assert_eq!(captured.lock().await.len(), 1);

    // 2. Prompted call_skill on grill-me refines via Skill { skill_name: "grill-me" },
    // delivers refined prompt, and clears buffer on ok == true.
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-skill-prompted".into(),
        name: "call_skill".into(),
        arguments: json!({ "skill": "grill-me", "prompt": "backoff bounds" }),
    });
    wait_for("c-skill-prompted done", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-skill-prompted")
    })
    .await;
    {
        let slashes = backend.slash_dispatches.lock().unwrap();
        assert_eq!(slashes.len(), 1);
        assert_eq!(slashes[0].agent_id, "w-nav");
        assert_eq!(slashes[0].message, format!("/grill-me {refined}"));
    }
    {
        let reqs = captured.lock().await;
        assert_eq!(reqs.len(), 2);
        let (_, body) = reqs[1].split_once("\r\n\r\n").unwrap();
        let payload: Value = serde_json::from_str(body).unwrap();
        let user_prompt = payload["messages"][1]["content"].as_str().unwrap();
        assert!(
            user_prompt.starts_with("Target skill: grill-me\n\n"),
            "{user_prompt}"
        );
        assert!(
            user_prompt.contains("allow_clarification: true"),
            "{user_prompt}"
        );
        assert!(user_prompt.contains("Dialogue:\n"), "{user_prompt}");
    }

    // 3. Buffer was cleared by prompted call_skill: next dispatch bypasses refiner.
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-after-skill-1".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "after prompted skill" }),
    });
    wait_for("c-after-skill-1 done", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-after-skill-1")
    })
    .await;
    assert_eq!(backend.dispatches.lock().unwrap()[0].message, "after prompted skill");
    assert_eq!(captured.lock().await.len(), 2);

    // 4. Bare call_skill (omitted prompt) with buffered user speech does NOT call refiner,
    // omits prompt, and clears buffer on ok == true.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u2".into()),
        transcript: "Run grill-me now.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-skill-bare".into(),
        name: "call_skill".into(),
        arguments: json!({ "skill": "grill-me" }),
    });
    wait_for("c-skill-bare done", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-skill-bare")
    })
    .await;
    assert_eq!(backend.slash_dispatches.lock().unwrap()[1].message, "/grill-me");
    assert_eq!(captured.lock().await.len(), 2);

    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-after-skill-2".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "after bare skill" }),
    });
    wait_for("c-after-skill-2 done", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-after-skill-2")
    })
    .await;
    assert_eq!(backend.dispatches.lock().unwrap()[1].message, "after bare skill");
    assert_eq!(captured.lock().await.len(), 2);

    // 5. Bare call_skill with whitespace-only prompt also bypasses refiner, omits prompt, and clears buffer.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u3".into()),
        transcript: "Launch grill-me again.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-skill-ws".into(),
        name: "call_skill".into(),
        arguments: json!({ "skill": "grill-me", "prompt": "   " }),
    });
    wait_for("c-skill-ws done", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-skill-ws")
    })
    .await;
    assert_eq!(backend.slash_dispatches.lock().unwrap()[2].message, "/grill-me");
    assert_eq!(captured.lock().await.len(), 2);

    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-after-skill-3".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "after ws skill" }),
    });
    wait_for("c-after-skill-3 done", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-after-skill-3")
    })
    .await;
    assert_eq!(backend.dispatches.lock().unwrap()[2].message, "after ws skill");
    assert_eq!(captured.lock().await.len(), 2);

    handle.shutdown().await;
}

fn sample_pending_question(id: &str) -> hypersession_core::PendingQuestion {
    use hypersession_core::{PendingQuestion, QuestionOption};
    PendingQuestion {
        request_id: id.into(),
        question: "Which database?".into(),
        options: vec![
            QuestionOption {
                id: "opt-1".into(),
                label: "SQLite".into(),
                description: None,
                selected: false,
            },
            QuestionOption {
                id: "opt-2".into(),
                label: "Postgres".into(),
                description: None,
                selected: false,
            },
        ],
        multi_select: false,
        questions: Vec::new(),
        current_index: 0,
        answered: Vec::new(),
        raw_html: None,
        created_at: "2026-12-25T00:00:00Z".into(),
    }
}

#[tokio::test]
async fn harness_dispatch_pending_question_and_answer_agent_question_bypass_refiner_and_clear_buffer() {
    let refined_interrupt = "Stop and run full regression suite.";
    let (url, captured, _server) = spawn_refiner_mock(vec![(
        "200 OK",
        refiner_ok_body(refined_interrupt),
        Duration::ZERO,
    )])
    .await;

    let mut env = HashMap::new();
    env.insert("SUMMARIZER_API_URL".into(), url);
    env.insert("SUMMARIZER_MODEL".into(), "gemini-3.5-flash-lite".into());
    env.insert("PROMPT_CLARIFICATION_MODE".into(), "supervisor".into());
    env.insert("SUMMARIZER_API_KEY".into(), "sk-ans".into());
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open_in_memory().unwrap());

    let mut nav = sample_agent("w-nav", "Nav", AgentStatus::NeedsInput);
    nav.pid = 1001;
    nav.session_id = Some("s-nav".into());
    nav.pending_question = Some(sample_pending_question("q-nav-1"));
    store.upsert_agent(&nav).unwrap();
    store.set_focus(Some("w-nav")).unwrap();

    let mut auth = sample_agent("w-auth", "Auth", AgentStatus::NeedsInput);
    auth.pid = 1002;
    auth.session_id = Some("s-auth".into());
    auth.pending_question = Some(sample_pending_question("q-auth-1"));
    store.upsert_agent(&auth).unwrap();

    let mut db = sample_agent("w-db", "Db", AgentStatus::NeedsInput);
    db.pid = 1003;
    db.session_id = Some("s-db".into());
    db.pending_question = Some(sample_pending_question("q-db-1"));
    store.upsert_agent(&db).unwrap();

    let backend = Arc::new(hypersession_terminal::test_support::FakeAgentBackend::default());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let recorded_legacy_args = Arc::new(Mutex::new(None::<Value>));
    struct CaptureAnswerTool {
        captured: Arc<Mutex<Option<Value>>>,
    }
    #[async_trait]
    impl Tool for CaptureAnswerTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "answer_agent_question".into(),
                group: "agents.control".into(),
                description: "Legacy test stub".into(),
                parameters: json!({ "type": "object" }),
            }
        }
        fn transcript_policy(&self, _args: &Value) -> hypersession_tools::ToolTranscriptPolicy {
            hypersession_tools::ToolTranscriptPolicy::ClearOnly {
                clear_on_error: false,
            }
        }
        async fn execute(&self, args: Value, _ctx: ToolContext) -> Result<Value, String> {
            *self.captured.lock().unwrap() = Some(args);
            Ok(json!({ "ok": true }))
        }
    }
    registry.register(Arc::new(CaptureAnswerTool {
        captured: recorded_legacy_args.clone(),
    }));

    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Gemini, SessionUpdateSupport::InPlace);
    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model.clone()),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Gemini,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);

    wait_for("initial connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    // 1. Focused NeedsInput Agent with option: 1 bypasses Summarizer and clears buffer.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u1".into()),
        transcript: "Pick option 1 SQLite for Nav.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-opt-1".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "SQLite", "option": 1 }),
    });
    wait_for("c-opt-1 done", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-opt-1")
    })
    .await;
    {
        let answers = backend.answers.lock().unwrap();
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].agent_id, "w-nav");
        assert_eq!(answers[0].answer, "1");
    }
    assert_eq!(captured.lock().await.len(), 0);

    // Confirm buffer was cleared: next dispatch on now-Running Nav bypasses Summarizer.
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-after-opt".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "after option reply" }),
    });
    wait_for("c-after-opt done", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-after-opt")
    })
    .await;
    assert_eq!(backend.dispatches.lock().unwrap()[0].message, "after option reply");
    assert_eq!(captured.lock().await.len(), 0);

    // 2. Non-focused NeedsInput Agent (matched by name) with omitted option (free-text reply)
    // bypasses Summarizer, delivers exact verbatim message, and clears buffer.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u2".into()),
        transcript: "Tell Auth to use SQLite with WAL mode enabled.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-free-text".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "agent": "Auth", "message": "SQLite with WAL mode enabled, no Postgres" }),
    });
    wait_for("c-free-text done", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-free-text")
    })
    .await;
    {
        let answers = backend.answers.lock().unwrap();
        assert_eq!(answers.len(), 2);
        assert_eq!(answers[1].agent_id, "w-auth");
        assert_eq!(answers[1].answer, "SQLite with WAL mode enabled, no Postgres");
    }
    assert_eq!(captured.lock().await.len(), 0);

    // Confirm buffer was cleared after free-text answer.
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-after-free".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "agent": "Auth", "message": "after free text" }),
    });
    wait_for("c-after-free done", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-after-free")
    })
    .await;
    assert_eq!(backend.dispatches.lock().unwrap()[1].message, "after free text");
    assert_eq!(captured.lock().await.len(), 0);

    // 3. mode: "interrupt" on a NeedsInput Agent with pending_question (and no option)
    // still refines via Summarizer when Db is already the focused Agent.
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-sw-db".into(),
        name: "switch_focus".into(),
        arguments: json!({ "agent": "Db" }),
    });
    wait_for("c-sw-db done", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-sw-db")
    })
    .await;
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u3".into()),
        transcript: "Actually interrupt Db and run the full regression suite.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-interrupt".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "agent": "Db", "message": "interrupt", "mode": "interrupt" }),
    });
    wait_for("c-interrupt done", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-interrupt")
    })
    .await;
    assert_eq!(captured.lock().await.len(), 1);
    assert_eq!(backend.dispatches.lock().unwrap()[2].message, refined_interrupt);

    // 4. Defensive legacy tool name "answer_agent_question" bypasses Summarizer and clears buffer.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u4".into()),
        transcript: "Answer with exact label Option B only.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-legacy-ans".into(),
        name: "answer_agent_question".into(),
        arguments: json!({ "agent": "Nav", "answer": "Option B", "message": "Option B exact" }),
    });
    wait_for("c-legacy-ans done", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-legacy-ans")
    })
    .await;
    assert_eq!(captured.lock().await.len(), 1);
    assert_eq!(
        recorded_legacy_args.lock().unwrap().as_ref().unwrap()["message"],
        "Option B exact"
    );

    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-after-legacy".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "after legacy answer" }),
    });
    wait_for("c-after-legacy done", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-after-legacy")
    })
    .await;
    assert_eq!(backend.dispatches.lock().unwrap()[3].message, "after legacy answer");
    assert_eq!(captured.lock().await.len(), 1);

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_no_focus_dictation_survives_idle_create_agent_and_refines_subsequent_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let projects_root = dir.path().join("projects");
    init_temp_project_repo(&projects_root, "alpha");

    let refined = "Refactor the backoff loop in reconnect.rs and preserve DEFAULT_IDLE_SLEEP_MS without repetition.";
    let (url, captured, _server) = spawn_refiner_mock(vec![(
        "200 OK",
        refiner_ok_body(refined),
        Duration::ZERO,
    )])
    .await;

    let db = dir.path().join("hs.db");
    let sock = dir.path().join("hs.sock");
    let mut env = HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    env.insert(
        "PROJECT_ROOTS".into(),
        projects_root.to_string_lossy().into_owned(),
    );
    env.insert("SUMMARIZER_API_URL".into(), url);
    env.insert("SUMMARIZER_API_KEY".into(), "sk-nofocus".into());
    env.insert("PROMPT_CLARIFICATION_MODE".into(), "supervisor".into());
    env.insert("SUMMARIZER_MODEL".into(), "gemini-3.5-flash-lite".into());
    let cfg = AppConfig::from_map(&env).unwrap();

    let store = Arc::new(Store::open(&db).unwrap());
    assert_eq!(store.get_focus().unwrap(), None);

    let backend = Arc::new(hypersession_terminal::test_support::FakeAgentBackend::default().with_kitty_spawn());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Gemini, SessionUpdateSupport::InPlace);

    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model.clone()),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Gemini,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);

    wait_for("initial connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    // 1. User dictates a task while no Agent has Focus.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u1".into()),
        transcript: "Refactor the backoff loop in reconnect.rs and keep DEFAULT_IDLE_SLEEP_MS unchanged.".into(),
    });
    // 2. Orchestrator asks which project or Agent to use.
    model.emit(ModelEvent::AssistantTranscriptCompleted {
        transcript: "Which project should I spawn an agent on?".into(),
    });
    // 3. User names the project.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u2".into()),
        transcript: "Use alpha.".into(),
    });
    // 4. Orchestrator spawns an idle Agent on alpha (no prompt), shifting Focus.
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-nf-create".into(),
        name: "create_agent".into(),
        arguments: json!({ "project": "alpha" }),
    });
    wait_for("idle create_agent completed", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-nf-create")
    })
    .await;

    let created_agent_id = state
        .lock()
        .unwrap()
        .sent_tool_outputs
        .iter()
        .find(|(id, _, _)| id == "c-nf-create")
        .unwrap()
        .2["agent"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(backend.spawned.lock().unwrap()[0].prompt, None);
    assert_eq!(
        store.get_focus().unwrap().as_deref(),
        Some(created_agent_id.as_str())
    );
    assert_eq!(captured.lock().await.len(), 0);

    // 5. Orchestrator dispatches the original task to the newly focused Agent without asking user to repeat.
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-nf-dispatch".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "refactor backoff" }),
    });
    wait_for("dispatch after idle create completed", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-nf-dispatch")
    })
    .await;

    {
        let dispatches = backend.dispatches.lock().unwrap();
        assert_eq!(dispatches.len(), 1);
        assert_eq!(dispatches[0].agent_id, created_agent_id);
        assert_eq!(dispatches[0].message, refined);
    }
    {
        let reqs = captured.lock().await;
        assert_eq!(reqs.len(), 1);
        let (_, body) = reqs[0].split_once("\r\n\r\n").unwrap();
        let payload: Value = serde_json::from_str(body).unwrap();
        let user_prompt = payload["messages"][1]["content"].as_str().unwrap();
        let p1 = user_prompt
            .find("[User] Refactor the backoff loop in reconnect.rs and keep DEFAULT_IDLE_SLEEP_MS unchanged.")
            .unwrap();
        let p2 = user_prompt
            .find("[Orchestrator] Which project should I spawn an agent on?")
            .unwrap();
        let p3 = user_prompt.find("[User] Use alpha.").unwrap();
        assert!(p1 < p2 && p2 < p3, "dialogue out of order: {user_prompt}");
    }

    // 6. Buffer is now clear: subsequent dispatch bypasses refiner.
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-nf-followup".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "verbatim follow up" }),
    });
    wait_for("followup dispatch completed", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-nf-followup")
    })
    .await;
    assert_eq!(
        backend.dispatches.lock().unwrap()[1].message,
        "verbatim follow up"
    );
    assert_eq!(captured.lock().await.len(), 1);

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_same_turn_switch_focus_and_dispatch_sequences_focus_and_clears_transcript() {
    let refined_auth = "Refactor session expiry validation and preserve JWT_TTL_SECS.";
    let (url, captured, _server) = spawn_refiner_mock(vec![(
        "200 OK",
        refiner_ok_body(refined_auth),
        Duration::ZERO,
    )])
    .await;

    let mut env = HashMap::new();
    env.insert("SUMMARIZER_API_URL".into(), url);
    env.insert("SUMMARIZER_MODEL".into(), "gemini-3.5-flash-lite".into());
    env.insert("PROMPT_CLARIFICATION_MODE".into(), "supervisor".into());
    env.insert("SUMMARIZER_API_KEY".into(), "sk-same-turn".into());
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open_in_memory().unwrap());

    let mut nav = sample_agent("w-nav", "Nav", AgentStatus::NeedsInput);
    nav.pid = 1001;
    nav.session_id = Some("s-nav".into());
    nav.pending_question = Some(sample_pending_question("q-nav-st"));
    store.upsert_agent(&nav).unwrap();
    store.set_focus(Some("w-nav")).unwrap();

    let mut auth = sample_agent("w-auth", "Auth", AgentStatus::Idle);
    auth.pid = 1002;
    auth.session_id = Some("s-auth".into());
    store.upsert_agent(&auth).unwrap();

    let backend = Arc::new(hypersession_terminal::test_support::FakeAgentBackend::default());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));

    struct DelayedSwitchFocusTool {
        runtime: Arc<DaemonRuntime>,
        delay: Duration,
    }
    #[async_trait]
    impl Tool for DelayedSwitchFocusTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "switch_focus".into(),
                group: "agents.control".into(),
                description: "Delayed test wrapper for switch_focus".into(),
                parameters: json!({
                    "type": "object",
                    "properties": { "agent": { "type": "string" } },
                    "required": ["agent"]
                }),
            }
        }
        fn changes_focus(&self, _args: &Value) -> bool {
            true
        }
        async fn execute(&self, args: Value, _ctx: ToolContext) -> Result<Value, String> {
            tokio::time::sleep(self.delay).await;
            let target = args["agent"].as_str().unwrap();
            let agents = self.runtime.store().list_agents(false).unwrap();
            let id = agents
                .into_iter()
                .find(|w| w.name.eq_ignore_ascii_case(target) || w.id == target)
                .map(|w| w.id)
                .ok_or_else(|| "agent not found".to_string())?;
            let agent = self
                .runtime
                .switch_focus(&id)
                .await
                .map_err(|e| e.to_string())?;
            Ok(json!({ "agent": { "id": agent.id, "name": agent.name } }))
        }
    }
    registry.register(Arc::new(DelayedSwitchFocusTool {
        runtime: runtime.clone(),
        delay: Duration::from_millis(80),
    }));

    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Gemini, SessionUpdateSupport::InPlace);
    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model.clone()),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Gemini,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);

    wait_for("initial connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    // Case A: Switch away from NeedsInput Nav onto Idle Auth + dispatch in the same turn.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u1".into()),
        transcript: "Switch to Auth and refactor session expiry without breaking JWT_TTL_SECS.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-sw-a".into(),
        name: "switch_focus".into(),
        arguments: json!({ "agent": "Auth" }),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-dp-a".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "refactor expiry" }),
    });

    wait_for("Case A dispatch completed", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-dp-a")
    })
    .await;

    assert_eq!(store.get_focus().unwrap().as_deref(), Some("w-auth"));
    assert_eq!(backend.answers.lock().unwrap().len(), 0);
    {
        let dispatches = backend.dispatches.lock().unwrap();
        assert_eq!(dispatches.len(), 1);
        assert_eq!(dispatches[0].agent_id, "w-auth");
        // Active Focus switch w-nav -> w-auth discards Nav's buffered transcript while still evaluating the Gate.
        assert_eq!(dispatches[0].message, refined_auth);
    }
    {
        let reqs = captured.lock().await;
        assert_eq!(reqs.len(), 1);
        let prompt = gate_user_prompt_from_req(&reqs[0]);
        assert!(prompt.contains("orchestrator_draft:\nrefactor expiry"), "{prompt}");
        assert!(!prompt.contains("Dialogue:"), "{prompt}");
        assert!(prompt.contains("clarification_round: 0 / 2"), "{prompt}");
    }

    // Case B: Switch from Idle Auth onto NeedsInput Nav + dispatch verbatim answer in the same turn.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u2".into()),
        transcript: "Switch back to Nav and answer use Postgres.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-sw-b".into(),
        name: "switch_focus".into(),
        arguments: json!({ "agent": "Nav" }),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-dp-b".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "Postgres" }),
    });

    wait_for("Case B dispatch completed", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-dp-b")
    })
    .await;

    assert_eq!(store.get_focus().unwrap().as_deref(), Some("w-nav"));
    {
        let answers = backend.answers.lock().unwrap();
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].agent_id, "w-nav");
        assert_eq!(answers[0].answer, "Postgres");
    }
    assert_eq!(captured.lock().await.len(), 1);

    // Confirm buffer was cleared by Case B.
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-dp-b-after".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "after same turn answer" }),
    });
    wait_for("Case B followup completed", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-dp-b-after")
    })
    .await;
    assert_eq!(
        backend.dispatches.lock().unwrap()[1].message,
        "after same turn answer"
    );
    assert_eq!(captured.lock().await.len(), 1);

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_same_turn_idle_create_agent_and_dispatch_sequences_focus() {
    let dir = tempfile::tempdir().unwrap();
    let projects_root = dir.path().join("projects");
    init_temp_project_repo(&projects_root, "alpha");

    let refined = "Add regression tests for the reconnect timer.";
    let (url, captured, _server) = spawn_refiner_mock(vec![(
        "200 OK",
        refiner_ok_body(refined),
        Duration::ZERO,
    )])
    .await;

    let db = dir.path().join("hs.db");
    let sock = dir.path().join("hs.sock");
    let mut env = HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    env.insert(
        "PROJECT_ROOTS".into(),
        projects_root.to_string_lossy().into_owned(),
    );
    env.insert("SUMMARIZER_API_URL".into(), url);
    env.insert("SUMMARIZER_API_KEY".into(), "sk-same-create".into());
    env.insert("PROMPT_CLARIFICATION_MODE".into(), "supervisor".into());
    env.insert("SUMMARIZER_MODEL".into(), "gemini-3.5-flash-lite".into());
    let cfg = AppConfig::from_map(&env).unwrap();

    let store = Arc::new(Store::open(&db).unwrap());
    let backend = Arc::new(hypersession_terminal::test_support::FakeAgentBackend::default().with_kitty_spawn());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));

    struct DelayedCreateAgentTool {
        runtime: Arc<DaemonRuntime>,
        delay: Duration,
    }
    #[async_trait]
    impl Tool for DelayedCreateAgentTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "create_agent".into(),
                group: "agents.lifecycle".into(),
                description: "Delayed test wrapper for create_agent".into(),
                parameters: json!({
                    "type": "object",
                    "properties": { "project": { "type": "string" } },
                    "required": ["project"]
                }),
            }
        }
        fn changes_focus(&self, args: &Value) -> bool {
            args.get("focus").and_then(Value::as_bool).unwrap_or(true)
        }
        async fn execute(&self, args: Value, _ctx: ToolContext) -> Result<Value, String> {
            tokio::time::sleep(self.delay).await;
            let project = args["project"].as_str().unwrap();
            let created = self
                .runtime
                .create_agent_detailed(hypersession_daemon::CreateAgentParams {
                    project: project.to_string(),
                    cli: None,
                    name: None,
                    model: None,
                    prompt: None,
                    use_worktree: None,
                    branch_name: None,
                    base_branch: None,
                    focus: true,
                })
                .await
                .map_err(|e| e.to_string())?;
            Ok(json!({
                "agent": { "id": created.agent.id, "name": created.agent.name, "status": "idle" },
                "baseBranch": created.base_branch,
            }))
        }
    }
    registry.register(Arc::new(DelayedCreateAgentTool {
        runtime: runtime.clone(),
        delay: Duration::from_millis(80),
    }));

    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Gemini, SessionUpdateSupport::InPlace);
    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model.clone()),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Gemini,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);

    wait_for("initial connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u1".into()),
        transcript: "Create an agent on alpha and add regression tests for the reconnect timer.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-cr-same".into(),
        name: "create_agent".into(),
        arguments: json!({ "project": "alpha" }),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-dp-same".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "add timer tests" }),
    });

    wait_for("same-turn create + dispatch completed", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-dp-same")
    })
    .await;

    let created_id = store.get_focus().unwrap().expect("agent focused");
    {
        let dispatches = backend.dispatches.lock().unwrap();
        assert_eq!(dispatches.len(), 1);
        assert_eq!(dispatches[0].agent_id, created_id);
        assert_eq!(dispatches[0].message, refined);
    }
    assert_eq!(captured.lock().await.len(), 1);

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_coordination_inspection_and_cancel_tools_clear_transcript_buffer() {
    let dir = tempfile::tempdir().unwrap();
    let projects_root = dir.path().join("projects");
    init_temp_project_repo(&projects_root, "alpha");
    let reset_repo = projects_root.join("alpha");

    let (url, captured, _server) = spawn_refiner_mock(vec![(
        "200 OK",
        refiner_ok_body("Post list follow up task"),
        Duration::ZERO,
    )])
    .await;

    let db = dir.path().join("hs.db");
    let sock = dir.path().join("hs.sock");
    let mut env = HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    env.insert(
        "PROJECT_ROOTS".into(),
        projects_root.to_string_lossy().into_owned(),
    );
    env.insert("SUMMARIZER_API_URL".into(), url);
    env.insert("SUMMARIZER_API_KEY".into(), "sk-clear".into());
    env.insert("PROMPT_CLARIFICATION_MODE".into(), "supervisor".into());
    env.insert("SUMMARIZER_MODEL".into(), "gemini-3.5-flash-lite".into());
    let cfg = AppConfig::from_map(&env).unwrap();

    let store = Arc::new(Store::open(&db).unwrap());
    let mut nav = sample_agent("w-nav", "Nav", AgentStatus::Running);
    nav.pid = 1001;
    nav.session_id = Some("s-nav".into());
    nav.repo_path = reset_repo.clone();
    store.upsert_agent(&nav).unwrap();
    store.set_focus(Some("w-nav")).unwrap();

    let mut reset_me = sample_agent("w-reset", "ResetMe", AgentStatus::Idle);
    reset_me.pid = 1002;
    reset_me.session_id = Some("s-reset".into());
    reset_me.repo_path = reset_repo.clone();
    reset_me.worktree_path = Some(reset_repo.clone());
    reset_me.branch_name = Some("main".into());
    store.upsert_agent(&reset_me).unwrap();

    let mut archive_me = sample_agent("w-archive", "ArchiveMe", AgentStatus::Idle);
    archive_me.pid = 1003;
    archive_me.session_id = Some("s-archive".into());
    store.upsert_agent(&archive_me).unwrap();

    let backend = Arc::new(hypersession_terminal::test_support::FakeAgentBackend::default());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));

    struct CaptureDiffStub;
    #[async_trait]
    impl Tool for CaptureDiffStub {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "get_agent_diff".into(),
                group: "agents.read".into(),
                description: "Legacy test stub".into(),
                parameters: json!({ "type": "object" }),
            }
        }
        fn transcript_policy(&self, _args: &Value) -> hypersession_tools::ToolTranscriptPolicy {
            hypersession_tools::ToolTranscriptPolicy::ClearOnly {
                clear_on_error: true,
            }
        }
        async fn execute(&self, _args: Value, _ctx: ToolContext) -> Result<Value, String> {
            Ok(json!({ "ok": true, "diff": "" }))
        }
    }
    registry.register(Arc::new(CaptureDiffStub));

    struct DelayedListAgentsTool {
        runtime: Arc<DaemonRuntime>,
        delay: Duration,
    }
    #[async_trait]
    impl Tool for DelayedListAgentsTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "list_agents".into(),
                group: "agents.read".into(),
                description: "Delayed list_agents wrapper".into(),
                parameters: json!({ "type": "object" }),
            }
        }
        fn transcript_policy(&self, _args: &Value) -> hypersession_tools::ToolTranscriptPolicy {
            hypersession_tools::ToolTranscriptPolicy::ClearOnly {
                clear_on_error: true,
            }
        }
        async fn execute(&self, _args: Value, _ctx: ToolContext) -> Result<Value, String> {
            tokio::time::sleep(self.delay).await;
            let agents = self.runtime.store().list_agents(false).unwrap();
            Ok(json!({ "agents": agents.len() }))
        }
    }
    registry.register(Arc::new(DelayedListAgentsTool {
        runtime: runtime.clone(),
        delay: Duration::from_millis(80),
    }));

    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Gemini, SessionUpdateSupport::InPlace);
    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model.clone()),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Gemini,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);

    wait_for("initial connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    let cases: Vec<(&str, Value, bool)> = vec![
        ("read_agent_context", json!({ "agent": "Nav" }), true),
        ("get_agent_diff", json!({ "agent": "Nav" }), true),
        ("list_agents", json!({}), true),
        ("list_projects", json!({}), true),
        ("list_models", json!({}), true),
        ("cancel_agent", json!({ "agent": "Nav" }), true),
        (
            "control_agent_cli",
            json!({ "agent": "Nav", "action": "compact" }),
            true,
        ),
        (
            "reset_agent_branch",
            json!({ "agent": "ResetMe", "baseBranch": "main" }),
            true,
        ),
        ("archive_agent", json!({ "agent": "ArchiveMe" }), true),
        ("drain_attention_queue", json!({}), true),
        (
            "read_agent_context",
            json!({ "agent": "MissingAgent" }),
            false,
        ),
        ("cancel_agent", json!({ "agent": "MissingAgent" }), false),
    ];

    for (idx, (tool_name, args, expect_ok)) in cases.into_iter().enumerate() {
        model.emit(ModelEvent::UserTranscriptCompleted {
            item_id: Some(format!("u-clr-{idx}")),
            transcript: format!("Stale utterance before {tool_name} #{idx}"),
        });
        let call_id = format!("c-clr-{idx}");
        model.emit(ModelEvent::ToolCallRequested {
            call_id: call_id.clone(),
            name: tool_name.to_string(),
            arguments: args,
        });
        wait_for(&format!("{tool_name} #{idx} completed"), || {
            state
                .lock()
                .unwrap()
                .sent_tool_outputs
                .iter()
                .any(|(id, _, _)| id == &call_id)
        })
        .await;
        let out = state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .find(|(id, _, _)| id == &call_id)
            .unwrap()
            .2
            .clone();
        assert_eq!(
            out["ok"].as_bool().unwrap_or(false),
            expect_ok,
            "tool {tool_name} #{idx} output: {out}"
        );

        let dp_id = format!("c-after-clr-{idx}");
        let msg = format!("clean dispatch #{idx}");
        model.emit(ModelEvent::ToolCallRequested {
            call_id: dp_id.clone(),
            name: "dispatch_to_agent".into(),
            arguments: json!({ "agent": "Nav", "message": msg }),
        });
        wait_for(&format!("after {tool_name} #{idx} dispatch"), || {
            state
                .lock()
                .unwrap()
                .sent_tool_outputs
                .iter()
                .any(|(id, _, _)| id == &dp_id)
        })
        .await;
        let delivered = backend
            .dispatches
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .message
            .clone();
        assert_eq!(
            delivered, msg,
            "stale speech leaked after {tool_name} #{idx} (expect_ok={expect_ok})"
        );
        assert_eq!(
            captured.lock().await.len(),
            0,
            "refiner unexpectedly called after {tool_name} #{idx}"
        );
    }

    // Watermark check: speech arriving while list_agents is running survives into next Dispatch.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-wm-before".into()),
        transcript: "Show me active agents.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-list-wm".into(),
        name: "list_agents".into(),
        arguments: json!({}),
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-wm-after".into()),
        transcript: "Also refactor the parser loop.".into(),
    });
    wait_for("list_agents watermark done", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-list-wm")
    })
    .await;

    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-dp-wm".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "agent": "Nav", "message": "refactor parser" }),
    });
    wait_for("post-list dispatch done", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-dp-wm")
    })
    .await;
    assert_eq!(
        backend.dispatches.lock().unwrap().last().unwrap().message,
        "Post list follow up task"
    );
    let reqs = captured.lock().await;
    assert_eq!(reqs.len(), 1);
    let (_, body) = reqs[0].split_once("\r\n\r\n").unwrap();
    let payload: Value = serde_json::from_str(body).unwrap();
    let user_prompt = payload["messages"][1]["content"].as_str().unwrap();
    assert!(!user_prompt.contains("Show me active agents."), "{user_prompt}");
    assert!(user_prompt.contains("Also refactor the parser loop."), "{user_prompt}");

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_sleep_disconnect_eof_and_provider_switch_clear_transcript_buffer() {
    let (url, captured, _server) = spawn_refiner_mock(vec![]).await;

    let mut env = HashMap::new();
    env.insert("SUMMARIZER_API_URL".into(), url);
    env.insert("SUMMARIZER_MODEL".into(), "gemini-3.5-flash-lite".into());
    env.insert("PROMPT_CLARIFICATION_MODE".into(), "supervisor".into());
    env.insert("SUMMARIZER_API_KEY".into(), "sk-lifecycle".into());
    env.insert("VOICE_PROVIDER".into(), "gemini".into());
    let cfg = AppConfig::from_map(&env).unwrap();
    let store = Arc::new(Store::open_in_memory().unwrap());
    let nav = sample_agent("w-nav", "Nav", AgentStatus::Idle);
    store.upsert_agent(&nav).unwrap();
    store.set_focus(Some("w-nav")).unwrap();

    let backend = Arc::new(hypersession_terminal::test_support::FakeAgentBackend::default());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let (gemini_model, gemini_state) =
        FakeRealtimeModel::new(VoiceProvider::Gemini, SessionUpdateSupport::InPlace);
    let (openai_model, openai_state) =
        FakeRealtimeModel::new(VoiceProvider::Openai, SessionUpdateSupport::InPlace);
    let mut models: HashMap<VoiceProvider, Arc<dyn RealtimeModel>> = HashMap::new();
    models.insert(VoiceProvider::Gemini, gemini_model.clone());
    models.insert(VoiceProvider::Openai, openai_model.clone());

    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        models,
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Gemini,
            idle_sleep_ms: 150,
            idle_check_interval: Duration::from_millis(30),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);

    wait_for("initial gemini connect", || {
        gemini_state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    // 1. Idle sleep clears buffered speech.
    gemini_model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-sleep".into()),
        transcript: "Stale before idle sleep.".into(),
    });
    wait_for("idle sleep closed session", || {
        gemini_state.lock().unwrap().close_count >= 1
    })
    .await;
    let _ = runtime.execute_ctl(CtlRequest::PttDown).await;
    wait_for("reconnect after idle sleep", || {
        gemini_state.lock().unwrap().connect_calls.len() == 2
    })
    .await;
    let _ = runtime.execute_ctl(CtlRequest::PttUp).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    gemini_model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-after-sleep".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "clean after idle sleep" }),
    });
    wait_for("c-after-sleep done", || {
        gemini_state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-after-sleep")
    })
    .await;
    assert_eq!(
        backend.dispatches.lock().unwrap().last().unwrap().message,
        "clean after idle sleep"
    );
    assert_eq!(captured.lock().await.len(), 0);

    // Disable idle timeout for remaining cases so only the explicit trigger closes each session.
    let mut long_cfg = cfg.clone();
    long_cfg.voice_idle_sleep_ms = 60_000;
    store.save_settings(&long_cfg).unwrap();
    let _ = runtime.execute_ctl(CtlRequest::PttDown).await;
    let _ = runtime.execute_ctl(CtlRequest::PttUp).await;
    tokio::time::sleep(Duration::from_millis(20)).await;

    // 2. Voice disable clears buffered speech.
    gemini_model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-disable".into()),
        transcript: "Stale before voice disable.".into(),
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    let _ = runtime.execute_ctl(CtlRequest::ToggleVoice).await;
    wait_for("voice disabled", || {
        gemini_state.lock().unwrap().close_count >= 2
    })
    .await;
    let _ = runtime.execute_ctl(CtlRequest::ToggleVoice).await;
    wait_for("reconnect after voice enable", || {
        gemini_state.lock().unwrap().connect_calls.len() == 3
    })
    .await;
    gemini_model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-after-disable".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "clean after voice disable" }),
    });
    wait_for("c-after-disable done", || {
        gemini_state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-after-disable")
    })
    .await;
    assert_eq!(
        backend.dispatches.lock().unwrap().last().unwrap().message,
        "clean after voice disable"
    );
    assert_eq!(captured.lock().await.len(), 0);

    // 3. ModelEvent::Disconnected clears buffered speech.
    let closes_before_disc = gemini_state.lock().unwrap().close_count;
    gemini_model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-disc".into()),
        transcript: "Stale before disconnect.".into(),
    });
    gemini_model.emit(ModelEvent::SpeechStopped);
    wait_for("voice state listening before disconnect", || {
        runtime.status().voice_state == VoiceState::Listening
    })
    .await;
    gemini_model.emit(ModelEvent::Disconnected {
        provider: VoiceProvider::Gemini,
        reason: "network drop".into(),
    });
    wait_for("runtime enters standby on disconnect", || {
        runtime.status().voice_state == VoiceState::Standby
    })
    .await;
    assert_eq!(gemini_state.lock().unwrap().close_count, closes_before_disc);
    let _ = runtime.execute_ctl(CtlRequest::PttDown).await;
    wait_for("reconnect after disconnect", || {
        gemini_state.lock().unwrap().connect_calls.len() == 4
    })
    .await;
    let _ = runtime.execute_ctl(CtlRequest::PttUp).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    gemini_model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-after-disc".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "clean after disconnect" }),
    });
    wait_for("c-after-disc done", || {
        gemini_state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-after-disc")
    })
    .await;
    assert_eq!(
        backend.dispatches.lock().unwrap().last().unwrap().message,
        "clean after disconnect"
    );
    assert_eq!(captured.lock().await.len(), 0);

    // 4. Stream EOF (Ok(None)) clears buffered speech.
    let closes_before_eof = gemini_state.lock().unwrap().close_count;
    gemini_model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-eof".into()),
        transcript: "Stale before stream EOF.".into(),
    });
    gemini_model.emit(ModelEvent::SpeechStopped);
    wait_for("voice state listening before EOF", || {
        runtime.status().voice_state == VoiceState::Listening
    })
    .await;
    gemini_model.close_stream();
    wait_for("runtime enters standby on EOF", || {
        runtime.status().voice_state == VoiceState::Standby
    })
    .await;
    assert_eq!(gemini_state.lock().unwrap().close_count, closes_before_eof);
    let _ = runtime.execute_ctl(CtlRequest::PttDown).await;
    wait_for("reconnect after EOF", || {
        gemini_state.lock().unwrap().connect_calls.len() == 5
    })
    .await;
    let _ = runtime.execute_ctl(CtlRequest::PttUp).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    gemini_model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-after-eof".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "clean after eof" }),
    });
    wait_for("c-after-eof done", || {
        gemini_state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-after-eof")
    })
    .await;
    assert_eq!(
        backend.dispatches.lock().unwrap().last().unwrap().message,
        "clean after eof"
    );
    assert_eq!(captured.lock().await.len(), 0);

    // 5. Provider switch clears buffered speech.
    gemini_model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-switch".into()),
        transcript: "Stale before provider switch.".into(),
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    let _ = runtime
        .execute_ctl(CtlRequest::SwitchProvider {
            provider: Some(VoiceProvider::Openai),
        })
        .await;
    wait_for("openai connected after switch", || {
        openai_state.lock().unwrap().connect_calls.len() == 1
    })
    .await;
    openai_model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-after-switch".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "clean after switch" }),
    });
    wait_for("c-after-switch done", || {
        openai_state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-after-switch")
    })
    .await;
    assert_eq!(
        backend.dispatches.lock().unwrap().last().unwrap().message,
        "clean after switch"
    );
    assert_eq!(captured.lock().await.len(), 0);

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_dispatch_interrupt_with_option_still_refines_prompt() {
    use hypersession_core::{DispatchMode, PendingQuestion, QuestionOption};

    let refined = "Interrupt the agent and switch the auth middleware to RS256.";
    let (url, captured, _server) = spawn_refiner_mock(vec![(
        "200 OK",
        refiner_ok_body(refined),
        Duration::ZERO,
    )])
    .await;

    let mut env = HashMap::new();
    env.insert("SUMMARIZER_API_URL".into(), url);
    env.insert("SUMMARIZER_API_KEY".into(), "sk-interrupt-opt".into());
    env.insert("PROMPT_CLARIFICATION_MODE".into(), "supervisor".into());
    env.insert("SUMMARIZER_MODEL".into(), "gemini-3.5-flash-lite".into());
    let cfg = AppConfig::from_map(&env).unwrap();

    let store = Arc::new(Store::open_in_memory().unwrap());
    let mut nav = sample_agent("w-nav", "Nav", AgentStatus::NeedsInput);
    nav.pending_question = Some(PendingQuestion {
        request_id: "q-1".into(),
        question: "Which algorithm?".into(),
        options: vec![
            QuestionOption {
                id: "1".into(),
                label: "HS256".into(),
                description: None,
                selected: false,
            },
            QuestionOption {
                id: "2".into(),
                label: "RS256".into(),
                description: None,
                selected: false,
            },
        ],
        multi_select: false,
        questions: Vec::new(),
        current_index: 0,
        answered: Vec::new(),
        raw_html: None,
        created_at: "2026-12-25T00:00:00Z".into(),
    });
    store.upsert_agent(&nav).unwrap();
    store.set_focus(Some("w-nav")).unwrap();

    let backend = Arc::new(hypersession_terminal::test_support::FakeAgentBackend::default());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Gemini, SessionUpdateSupport::InPlace);
    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model.clone()),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Gemini,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);

    wait_for("initial connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-int-opt".into()),
        transcript: "Actually stop it and tell it to switch the auth middleware to RS256.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-int-opt".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({
            "message": "switch to RS256",
            "mode": "interrupt",
            "option": 1
        }),
    });

    wait_for("interrupt+option dispatch completed", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-int-opt")
    })
    .await;

    assert_eq!(backend.answers.lock().unwrap().len(), 0);
    {
        let dispatches = backend.dispatches.lock().unwrap();
        assert_eq!(dispatches.len(), 1);
        assert_eq!(dispatches[0].mode, DispatchMode::Interrupt);
        assert_eq!(dispatches[0].message, refined);
    }
    assert_eq!(captured.lock().await.len(), 1);

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_create_agent_focus_false_does_not_serialize_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("hs.db");
    let sock = dir.path().join("hs.sock");
    let mut env = HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();

    let store = Arc::new(Store::open(&db).unwrap());
    let nav = sample_agent("w-nav", "Nav", AgentStatus::Idle);
    store.upsert_agent(&nav).unwrap();
    store.set_focus(Some("w-nav")).unwrap();

    let backend = Arc::new(hypersession_terminal::test_support::FakeAgentBackend::default());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));

    let release_create = Arc::new(tokio::sync::Notify::new());
    struct GatedCreateAgentTool {
        release: Arc<tokio::sync::Notify>,
    }
    #[async_trait]
    impl Tool for GatedCreateAgentTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "create_agent".into(),
                group: "agents.lifecycle".into(),
                description: "Gated test stub for create_agent".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "project": { "type": "string" },
                        "focus": { "type": "boolean" }
                    }
                }),
            }
        }
        async fn execute(&self, _args: Value, _ctx: ToolContext) -> Result<Value, String> {
            self.release.notified().await;
            Ok(json!({ "agent": { "id": "w-bg", "name": "Bg", "status": "idle" } }))
        }
    }
    registry.register(Arc::new(GatedCreateAgentTool {
        release: release_create.clone(),
    }));

    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Gemini, SessionUpdateSupport::InPlace);
    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model.clone()),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Gemini,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);

    wait_for("initial connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-create-bg".into(),
        name: "create_agent".into(),
        arguments: json!({ "project": "alpha", "focus": false }),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-dispatch-nav".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "agent": "Nav", "message": "run checks" }),
    });

    let dispatch_done = tokio::time::timeout(Duration::from_millis(400), async {
        loop {
            if state
                .lock()
                .unwrap()
                .sent_tool_outputs
                .iter()
                .any(|(id, _, _)| id == "c-dispatch-nav")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;

    release_create.notify_waiters();
    assert!(
        dispatch_done.is_ok(),
        "dispatch_to_agent must not wait for create_agent with focus: false"
    );

    wait_for("background create_agent completed", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-create-bg")
    })
    .await;

    handle.shutdown().await;
}

fn test_runtime_with_fake_backend() -> (
    Arc<DaemonRuntime>,
    Arc<Store>,
    Arc<hypersession_terminal::test_support::FakeAgentBackend>,
) {
    let config = AppConfig::from_map(&HashMap::new()).unwrap();
    let store = Arc::new(Store::open_in_memory().unwrap());
    let backend = Arc::new(hypersession_terminal::test_support::FakeAgentBackend::default());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &config,
        store.clone(),
        backend.clone(),
    ));
    (runtime, store, backend)
}

#[tokio::test]
async fn harness_follows_agent_mentions_visually_across_chunks_without_shifting_logical_focus() {
    let (runtime, store, backend) = test_runtime_with_fake_backend();
    let mut a1 = sample_agent("a1", "Alpha", AgentStatus::Completed);
    a1.pid = 2001;
    let mut a2 = sample_agent("a2", "Beta", AgentStatus::NeedsInput);
    a2.pid = 2002;
    let mut a3 = sample_agent("a3", "Gamma", AgentStatus::Archived);
    a3.pid = 2003;
    a1.last_summary = Some("Alpha done".to_string());
    a2.last_summary = Some("Beta needs input".to_string());
    a2.needs_from_user = Some("yes or no".to_string());
    store.upsert_agent(&a1).unwrap();
    store.upsert_agent(&a2).unwrap();
    store.upsert_agent(&a3).unwrap();
    assert_eq!(store.get_focus().unwrap(), None);

    // Direct visual-only presentation leaves Focus and Attention Queue untouched.
    runtime.present_agent_visual("a2").await.unwrap();
    assert_eq!(
        *backend.presented_agent_ids.lock().unwrap(),
        vec!["a2".to_string()]
    );
    assert_eq!(store.get_focus().unwrap(), None);
    assert_eq!(store.list_attention().unwrap().len(), 2);
    backend.presented_agent_ids.lock().unwrap().clear();

    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Openai, SessionUpdateSupport::InPlace);
    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model.clone()),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Openai,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);

    wait_for("connect", || {
        !state.lock().unwrap().connect_calls.is_empty()
    })
    .await;

    model.emit(ModelEvent::AssistantTranscriptDelta {
        delta: "On regarde al".to_string(),
    });
    model.emit(ModelEvent::AssistantTranscriptDelta {
        delta: "pha puis alpha encore, gamma est archive, ensuite BE".to_string(),
    });
    model.emit(ModelEvent::AssistantTranscriptDelta {
        delta: "TA et Alpha.".to_string(),
    });
    model.emit(ModelEvent::AssistantTranscriptCompleted {
        transcript: "On regarde alpha puis alpha encore, gamma est archive, ensuite BETA et Alpha."
            .to_string(),
    });

    wait_for("ordered visual agent switches", || {
        *backend.presented_agent_ids.lock().unwrap()
            == vec!["a1".to_string(), "a2".to_string(), "a1".to_string()]
    })
    .await;

    assert_eq!(store.get_focus().unwrap(), None);
    assert_eq!(store.list_attention().unwrap().len(), 2);

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_visual_focus_enforces_word_boundaries_longest_match_and_end_flush() {
    let (runtime, store, backend) = test_runtime_with_fake_backend();
    let mut a1 = sample_agent("a1", "Alpha", AgentStatus::Completed);
    a1.pid = 2101;
    let mut a2 = sample_agent("a2", "Alpha-API", AgentStatus::NeedsInput);
    a2.pid = 2102;
    store.upsert_agent(&a1).unwrap();
    store.upsert_agent(&a2).unwrap();

    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Openai, SessionUpdateSupport::InPlace);
    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model.clone()),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Openai,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);
    wait_for("connect", || {
        !state.lock().unwrap().connect_calls.is_empty()
    })
    .await;

    // Non-word-boundary mentions ("alpha2", "superalpha") must be ignored;
    // "alpha-api" must beat "alpha"; trailing "Alpha" with no punctuation flushes on completion.
    model.emit(ModelEvent::AssistantTranscriptDelta {
        delta: "Ignore alpha2 and superalpha, check alpha-api, then ".to_string(),
    });
    model.emit(ModelEvent::AssistantTranscriptDelta {
        delta: "Alpha".to_string(),
    });
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(
        *backend.presented_agent_ids.lock().unwrap(),
        vec!["a2".to_string()],
        "trailing Alpha without delimiter must wait for more text or completion"
    );

    model.emit(ModelEvent::AssistantTranscriptCompleted {
        transcript: "Ignore alpha2 and superalpha, check alpha-api, then Alpha".to_string(),
    });
    wait_for("trailing Alpha flushed on completion", || {
        *backend.presented_agent_ids.lock().unwrap() == vec!["a2".to_string(), "a1".to_string()]
    })
    .await;
    assert_eq!(store.get_focus().unwrap(), None);

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_visual_focus_switches_again_when_next_turn_repeats_same_agent() {
    let (runtime, store, backend) = test_runtime_with_fake_backend();
    let mut a1 = sample_agent("a1", "Alpha", AgentStatus::Completed);
    a1.pid = 2111;
    store.upsert_agent(&a1).unwrap();

    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Openai, SessionUpdateSupport::InPlace);
    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model.clone()),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Openai,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);
    wait_for("connect", || {
        !state.lock().unwrap().connect_calls.is_empty()
    })
    .await;

    model.emit(ModelEvent::AssistantTranscriptDelta {
        delta: "On commence avec Alpha.".to_string(),
    });
    model.emit(ModelEvent::AssistantTranscriptCompleted {
        transcript: "On commence avec Alpha.".to_string(),
    });
    wait_for("first turn presents Alpha", || {
        *backend.presented_agent_ids.lock().unwrap() == vec!["a1".to_string()]
    })
    .await;

    // Next consecutive assistant turn starts by naming the same Agent again;
    // flush() must have reset last_agent_id so visual focus switches again.
    model.emit(ModelEvent::AssistantTranscriptDelta {
        delta: "Alpha attend toujours ta réponse.".to_string(),
    });
    model.emit(ModelEvent::AssistantTranscriptCompleted {
        transcript: "Alpha attend toujours ta réponse.".to_string(),
    });
    wait_for("second turn presents Alpha again", || {
        *backend.presented_agent_ids.lock().unwrap() == vec!["a1".to_string(), "a1".to_string()]
    })
    .await;

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_delays_visual_focus_switch_by_remaining_playback_buffer() {
    let (runtime, store, backend) = test_runtime_with_fake_backend();
    let mut a1 = sample_agent("a1", "Alpha", AgentStatus::Completed);
    a1.pid = 2201;
    store.upsert_agent(&a1).unwrap();

    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Openai, SessionUpdateSupport::InPlace);
    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model.clone()),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Openai,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let ring = harness.playback_ring().clone();
    let handle = harness.spawn_with_audio(None, false);
    wait_for("connect", || {
        !state.lock().unwrap().connect_calls.is_empty()
    })
    .await;

    // 250ms of 48kHz audio sitting in local playback buffer.
    ring.push(&vec![0.1_f32; 48_000 / 4]);
    assert!(ring.buffered_ms() >= 240);

    model.emit(ModelEvent::AssistantTranscriptDelta {
        delta: "Alpha est pret. ".to_string(),
    });

    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        backend.presented_agent_ids.lock().unwrap().is_empty(),
        "visual switch must wait for remaining playback buffer duration"
    );

    wait_for("delayed visual switch fires after buffer duration", || {
        *backend.presented_agent_ids.lock().unwrap() == vec!["a1".to_string()]
    })
    .await;
    assert_eq!(store.get_focus().unwrap(), None);

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_cancels_pending_visual_focus_on_barge_in_disconnect_and_sleep() {
    // 1) Barge-in (SpeechStarted)
    {
        let (runtime, store, backend) = test_runtime_with_fake_backend();
        let mut a1 = sample_agent("a1", "Alpha", AgentStatus::Completed);
        a1.pid = 2301;
        store.upsert_agent(&a1).unwrap();
        let registry = Arc::new(builtin_tool_registry(runtime.clone()));
        let (model, state) =
            FakeRealtimeModel::new(VoiceProvider::Openai, SessionUpdateSupport::InPlace);
        let harness = OrchestratorHarness::new(
            runtime.clone(),
            registry,
            make_models(model.clone()),
            Arc::new(UltraBriefBilingualProfile),
            HarnessConfig {
                initial_provider: VoiceProvider::Openai,
                idle_sleep_ms: 60_000,
                idle_check_interval: Duration::from_millis(50),
                auto_connect: true,
                enable_audio_io: false,
            },
        );
        let ring = harness.playback_ring().clone();
        let handle = harness.spawn_with_audio(None, false);
        wait_for("connect", || {
            !state.lock().unwrap().connect_calls.is_empty()
        })
        .await;

        ring.push(&vec![0.1_f32; 48_000 / 4]); // 250ms
        model.emit(ModelEvent::AssistantTranscriptDelta {
            delta: "Alpha est pret. ".to_string(),
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        model.emit(ModelEvent::SpeechStarted);

        tokio::time::sleep(Duration::from_millis(320)).await;
        assert!(
            backend.presented_agent_ids.lock().unwrap().is_empty(),
            "SpeechStarted must cancel pending visual focus switch"
        );
        assert_eq!(store.get_focus().unwrap(), None);
        handle.shutdown().await;
    }

    // 2) Disconnect
    {
        let (runtime, store, backend) = test_runtime_with_fake_backend();
        let mut a1 = sample_agent("a1", "Alpha", AgentStatus::Completed);
        a1.pid = 2302;
        store.upsert_agent(&a1).unwrap();
        let registry = Arc::new(builtin_tool_registry(runtime.clone()));
        let (model, state) =
            FakeRealtimeModel::new(VoiceProvider::Openai, SessionUpdateSupport::InPlace);
        let harness = OrchestratorHarness::new(
            runtime.clone(),
            registry,
            make_models(model.clone()),
            Arc::new(UltraBriefBilingualProfile),
            HarnessConfig {
                initial_provider: VoiceProvider::Openai,
                idle_sleep_ms: 60_000,
                idle_check_interval: Duration::from_millis(50),
                auto_connect: true,
                enable_audio_io: false,
            },
        );
        let ring = harness.playback_ring().clone();
        let handle = harness.spawn_with_audio(None, false);
        wait_for("connect", || {
            !state.lock().unwrap().connect_calls.is_empty()
        })
        .await;

        ring.push(&vec![0.1_f32; 48_000 / 4]); // 250ms
        model.emit(ModelEvent::AssistantTranscriptDelta {
            delta: "Alpha est pret. ".to_string(),
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        model.emit(ModelEvent::Disconnected {
            provider: VoiceProvider::Openai,
            reason: "dropped".to_string(),
        });

        tokio::time::sleep(Duration::from_millis(320)).await;
        assert!(
            backend.presented_agent_ids.lock().unwrap().is_empty(),
            "Disconnected must cancel pending visual focus switch"
        );
        handle.shutdown().await;
    }

    // 3) Standby sleep
    {
        let (runtime, store, backend) = test_runtime_with_fake_backend();
        let mut a1 = sample_agent("a1", "Alpha", AgentStatus::Completed);
        a1.pid = 2303;
        store.upsert_agent(&a1).unwrap();
        let registry = Arc::new(builtin_tool_registry(runtime.clone()));
        let (model, state) =
            FakeRealtimeModel::new(VoiceProvider::Openai, SessionUpdateSupport::InPlace);
        let harness = OrchestratorHarness::new(
            runtime.clone(),
            registry,
            make_models(model.clone()),
            Arc::new(UltraBriefBilingualProfile),
            HarnessConfig {
                initial_provider: VoiceProvider::Openai,
                idle_sleep_ms: 80,
                idle_check_interval: Duration::from_millis(20),
                auto_connect: true,
                enable_audio_io: false,
            },
        );
        let mut events = harness.subscribe_events();
        let ring = harness.playback_ring().clone();
        let handle = harness.spawn_with_audio(None, false);
        wait_for("connect", || {
            !state.lock().unwrap().connect_calls.is_empty()
        })
        .await;

        ring.push(&vec![0.1_f32; 48_000 / 4]); // 250ms
        model.emit(ModelEvent::AssistantTranscriptDelta {
            delta: "Alpha est pret. ".to_string(),
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        // Disabling voice enters standby via `sleep()`, which must cancel pending visual switches.
        let _ = runtime.execute_ctl(CtlRequest::ToggleVoice).await;
        wait_for("entered standby sleep", || {
            matches!(
                events.try_recv(),
                Ok(HarnessEvent::Slept { .. })
            )
        })
        .await;

        tokio::time::sleep(Duration::from_millis(320)).await;
        assert!(
            backend.presented_agent_ids.lock().unwrap().is_empty(),
            "standby sleep must cancel pending visual focus switch"
        );
        handle.shutdown().await;
    }
}

#[tokio::test]
async fn toggle_pause_mutes_closes_session_and_resumes_connected() {
    let (runtime, _store) = test_runtime();
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Gemini, SessionUpdateSupport::ReconnectRequired);
    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model.clone()),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Gemini,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(20),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let gates = harness.gates().clone();
    let ring = harness.playback_ring().clone();
    let mut events = harness.subscribe_events();
    let handle = harness.spawn_with_audio(None, false);

    wait_for("initial connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;
    assert!(!gates.is_muted());

    ring.push(&vec![0.1_f32; 48_000 / 10]);
    assert!(ring.buffered_ms() > 0);

    let _ = runtime.execute_ctl(CtlRequest::TogglePause).await;
    wait_for("paused close and mute", || {
        state.lock().unwrap().close_count >= 1 && gates.is_muted()
    })
    .await;
    assert_eq!(ring.buffered_ms(), 0);
    assert_eq!(runtime.status().voice_state, VoiceState::Off);
    assert!(!runtime.status().voice_enabled);
    assert!(runtime.status().muted);

    // Drain events prior to resume.
    while events.try_recv().is_ok() {}

    let _ = runtime.execute_ctl(CtlRequest::TogglePause).await;
    wait_for("resumed reconnect and unmute", || {
        state.lock().unwrap().connect_calls.len() == 2 && !gates.is_muted()
    })
    .await;
    assert!(
        state.lock().unwrap().connect_calls[1].1,
        "second connect after resume should set resumed=true"
    );
    assert!(runtime.status().voice_enabled);
    assert!(!runtime.status().muted);

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_defers_instruction_refresh_until_turn_boundary_after_tool_output() {
    let (url, _captured, _server) = spawn_refiner_mock(vec![(
        "200 OK",
        refiner_ok_body("Tu peux regarder dans les logs."),
        Duration::ZERO,
    )])
    .await;

    let (_runtime, _store, backend, model, state, handle) =
        setup_dispatch_harness(url, Some("sk-refine"));

    wait_for("initial connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u1".into()),
        transcript: "Dis-lui de regarder dans les logs.".into(),
    });
    tokio::time::sleep(Duration::from_millis(40)).await;
    let updates_before = state.lock().unwrap().update_calls.len();

    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-defer-1".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "Tu peux aussi regarder dans les logs." }),
    });

    wait_for("tool output sent", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-defer-1")
    })
    .await;
    assert_eq!(backend.dispatches.lock().unwrap().len(), 1);

    // Without TurnBoundary or assistant audio, no mid-turn instruction refresh should fire.
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        state.lock().unwrap().update_calls.len(),
        updates_before,
        "must not send contextUpdate/update_session while awaiting post-tool model reply"
    );

    // Once TurnBoundary arrives, the deferred instruction refresh flushes cleanly.
    model.emit(ModelEvent::TurnBoundary {
        provider: VoiceProvider::Openai,
        response_id: Some("r-defer-1".into()),
    });
    wait_for("deferred instruction refresh after turn boundary", || {
        state.lock().unwrap().update_calls.len() == updates_before + 1
    })
    .await;

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_deduplicates_repeated_dispatch_without_new_user_speech_and_allows_repeat_after_speech() {
    let refined = "Tu peux regarder dans les logs.";
    let (url, captured, _server) = spawn_refiner_mock(vec![
        ("200 OK", refiner_ok_body(refined), Duration::ZERO),
        ("200 OK", refiner_ok_body(refined), Duration::ZERO),
    ])
    .await;

    let (_runtime, store, backend, model, state, handle) =
        setup_dispatch_harness(url, Some("sk-refine"));

    wait_for("initial connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u1".into()),
        transcript: "Dis-lui aussi que tu peux regarder dans les logs.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-dup-1".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "Tu peux aussi regarder dans les logs." }),
    });

    wait_for("first dispatch output", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-dup-1")
    })
    .await;
    {
        let dispatches = backend.dispatches.lock().unwrap();
        assert_eq!(dispatches.len(), 1);
        assert_eq!(dispatches[0].message, refined);
    }

    // Duplicate call without any new user speech must be deduplicated idempotently.
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-dup-2".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "Tu peux aussi regarder dans les logs." }),
    });

    wait_for("deduplicated second dispatch output", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-dup-2")
    })
    .await;
    {
        let outputs = state.lock().unwrap().sent_tool_outputs.clone();
        let (_, tool_name, second_out) = outputs
            .iter()
            .find(|(id, _, _)| id == "c-dup-2")
            .expect("second tool output present");
        assert_eq!(tool_name, "dispatch_to_agent");
        assert_eq!(second_out.get("ok").and_then(Value::as_bool), Some(true));
        assert_eq!(
            second_out
                .get("already_dispatched")
                .and_then(Value::as_bool),
            Some(true)
        );
    }
    assert_eq!(
        backend.dispatches.lock().unwrap().len(),
        1,
        "duplicate dispatch without new user speech must not reach the agent terminal"
    );
    let tool_logs: Vec<String> = store
        .list_orchestrator_messages(20)
        .unwrap()
        .into_iter()
        .filter(|m| m.role == OrchestratorRole::Tool)
        .map(|m| m.text)
        .collect();
    assert_eq!(
        tool_logs,
        vec!["dispatch_to_agent(Nav): ok".to_string()],
        "deduplicated dispatch must not persist a duplicate tool log row"
    );
    assert_eq!(captured.lock().await.len(), 1);

    // New user speech clears deduplication and allows repeating the same dispatch.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u2".into()),
        transcript: "Redemande-lui de regarder dans les logs.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-dup-3".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "Tu peux aussi regarder dans les logs." }),
    });

    wait_for("third dispatch output after new speech", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-dup-3")
    })
    .await;
    assert_eq!(
        backend.dispatches.lock().unwrap().len(),
        2,
        "new user speech must clear dedup and allow dispatching again"
    );

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_default_live_mode_bypasses_refiner_dispatches_verbatim_and_clears_watermark() {
    use hypersession_core::PromptClarificationMode;

    let (url, captured, _server) = spawn_refiner_mock(vec![(
        "200 OK",
        refiner_ok_body("SHOULD NOT BE CALLED"),
        Duration::ZERO,
    )])
    .await;

    let tmp_repo = tempfile::tempdir().unwrap();
    let projects_root = tmp_repo.path().join("projects");
    init_temp_project_repo(&projects_root, "demo");
    let repo_path = projects_root.join("demo");

    let mut env = HashMap::new();
    env.insert("SUMMARIZER_API_URL".into(), url);
    env.insert("SUMMARIZER_API_KEY".into(), "sk-unused".into());
    env.insert("SUMMARIZER_MODEL".into(), "gemini-3.5-flash-lite".into());
    env.insert(
        "PROJECT_ROOTS".into(),
        projects_root.to_string_lossy().to_string(),
    );
    let cfg = AppConfig::from_map(&env).unwrap();
    assert_eq!(cfg.prompt_clarification_mode, PromptClarificationMode::Live);

    let store = Arc::new(Store::open_in_memory().unwrap());
    let mut agent = sample_agent("w-nav", "Nav", AgentStatus::Idle);
    agent.repo_path = repo_path.clone();
    store.upsert_agent(&agent).unwrap();
    store.set_focus(Some("w-nav")).unwrap();

    let backend = Arc::new(hypersession_terminal::test_support::FakeAgentBackend::default());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Gemini, SessionUpdateSupport::InPlace);

    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model.clone()),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Gemini,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);
    wait_for("initial connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    // 1. dispatch_to_agent in default live mode
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u1".into()),
        transcript: "Raw noisy transcript that must NOT overwrite the drafted prompt.".into(),
    });
    let drafted_dispatch = "Add unit tests for retry backoff.";
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-live-1".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": drafted_dispatch }),
    });
    wait_for("live dispatch", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-live-1")
    })
    .await;
    assert_eq!(backend.dispatches.lock().unwrap().len(), 1);
    assert_eq!(
        backend.dispatches.lock().unwrap()[0].message,
        drafted_dispatch
    );

    // 2. Same dispatch again without new speech should deduplicate (proving watermark cleared).
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-live-dup".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": drafted_dispatch }),
    });
    wait_for("live dedup", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-live-dup")
    })
    .await;
    assert_eq!(
        backend.dispatches.lock().unwrap().len(),
        1,
        "watermark must be cleared in live mode so repeat without new speech deduplicates"
    );

    // 3. call_skill with prompt in default live mode
    backend.skills.lock().unwrap().push(hypersession_terminal::SkillEntry {
        name: "review".into(),
        slash_command: "/review".into(),
        kind: hypersession_terminal::SkillKind::Skill,
        source: hypersession_terminal::SkillSource::Global,
        path: PathBuf::from("/tmp/skills/review/SKILL.md"),
        aliases: Vec::new(),
        behavior: hypersession_terminal::SlashCommandBehavior::AgentTurn,
    });
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u2".into()),
        transcript: "Noisy skill preamble.".into(),
    });
    let drafted_skill = "Focus on error handling.";
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-live-skill".into(),
        name: "call_skill".into(),
        arguments: json!({ "skill": "review", "prompt": drafted_skill }),
    });
    wait_for("live call_skill", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-live-skill")
    })
    .await;
    let slashes = backend.slash_dispatches.lock().unwrap().clone();
    assert_eq!(slashes.len(), 1);
    assert_eq!(slashes[0].agent_id, "w-nav");
    assert_eq!(slashes[0].message, format!("/review {drafted_skill}"));

    // 4. create_agent with inline prompt in default live mode
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u3".into()),
        transcript: "Noisy create preamble.".into(),
    });
    let drafted_create = "Scaffold the CLI parser.";
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-live-create".into(),
        name: "create_agent".into(),
        arguments: json!({
            "project": "demo",
            "prompt": drafted_create,
        }),
    });
    wait_for("live create_agent", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-live-create")
    })
    .await;
    let spawned = backend.spawned.lock().unwrap().clone();
    assert_eq!(spawned.len(), 1);
    assert_eq!(
        spawned[0].prompt.as_deref(),
        Some(drafted_create)
    );

    assert!(
        captured.lock().await.is_empty(),
        "default live mode must make zero HTTP calls to backend TurnSummarizer"
    );

    handle.shutdown().await;
}

#[tokio::test]
async fn controller_save_settings_hot_reloads_prompt_clarification_mode_in_place() {
    use hypersession_core::{FrontendCommand, PromptClarificationMode, RuntimeFrontend};
    use hypersession_orchestrator::OrchestratorController;

    let refined = "Refined by supervisor mock.";
    let (url, captured, _server) = spawn_refiner_mock(vec![(
        "200 OK",
        refiner_ok_body(refined),
        Duration::ZERO,
    )])
    .await;

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("settings.db");
    let sock = dir.path().join("daemon.sock");
    let mut cfg = AppConfig::defaults(db.clone(), sock);
    cfg.summarizer_api_url = url;
    cfg.summarizer_api_key = Some("sk-hot".into());
    cfg.prompt_clarification_mode = PromptClarificationMode::Live;

    let store = Arc::new(Store::open(&db).unwrap());
    store.save_settings(&cfg).unwrap();
    let agent = sample_agent("w-nav", "Nav", AgentStatus::Idle);
    store.upsert_agent(&agent).unwrap();
    store.set_focus(Some("w-nav")).unwrap();

    let backend = Arc::new(hypersession_terminal::test_support::FakeAgentBackend::default());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let controller = OrchestratorController::new(runtime.clone(), registry.clone());
    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Gemini, SessionUpdateSupport::InPlace);

    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model.clone()),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Gemini,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);
    wait_for("initial connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;
    assert!(
        state.lock().unwrap().connect_calls[0]
            .0
            .instructions
            .contains("(Live Mode)")
    );

    // Flip to supervisor mode via SaveSettings -> in-place update_session, no reconnect.
    let mut sup_cfg = cfg.clone();
    sup_cfg.prompt_clarification_mode = PromptClarificationMode::Supervisor;
    controller
        .execute(FrontendCommand::SaveSettings { config: sup_cfg })
        .await
        .unwrap();

    wait_for("in-place update to supervisor mode", || {
        state
            .lock()
            .unwrap()
            .update_calls
            .iter()
            .any(|u| u.instructions.contains("(Supervisor Mode)"))
    })
    .await;
    assert_eq!(state.lock().unwrap().connect_calls.len(), 1);
    assert_eq!(
        runtime.prompt_clarification_mode(),
        PromptClarificationMode::Supervisor
    );

    // Dispatch now enters backend refiner.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-sup".into()),
        transcript: "Spoken task for supervisor.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-sup-1".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "drafted" }),
    });
    wait_for("supervisor dispatch", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-sup-1")
    })
    .await;
    assert_eq!(captured.lock().await.len(), 1);
    assert_eq!(backend.dispatches.lock().unwrap()[0].message, refined);

    // End the model's post-tool turn so it is idle before the next live mode flip.
    model.emit(ModelEvent::TurnBoundary {
        provider: VoiceProvider::Gemini,
        response_id: Some("r-sup-1".to_string()),
    });

    // Flip back to live mode -> in-place update_session, no reconnect, zero new HTTP calls.
    let mut live_cfg = cfg.clone();
    live_cfg.prompt_clarification_mode = PromptClarificationMode::Live;
    controller
        .execute(FrontendCommand::SaveSettings { config: live_cfg })
        .await
        .unwrap();

    wait_for("in-place update back to live mode", || {
        state
            .lock()
            .unwrap()
            .update_calls
            .last()
            .is_some_and(|u| u.instructions.contains("(Live Mode)"))
    })
    .await;
    assert_eq!(state.lock().unwrap().connect_calls.len(), 1);

    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-live".into()),
        transcript: "New noisy transcript.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-live-after".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "Exact live prompt." }),
    });
    wait_for("live dispatch after flip", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-live-after")
    })
    .await;
    assert_eq!(captured.lock().await.len(), 1);
    assert_eq!(
        backend.dispatches.lock().unwrap()[1].message,
        "Exact live prompt."
    );

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_active_focus_switches_isolate_transcript_buffer_and_same_focus_preserves_it() {
    let dir = tempfile::tempdir().unwrap();
    let projects_root = dir.path().join("projects");
    init_temp_project_repo(&projects_root, "alpha");

    let refined_cross = "Check nav routing cleanly.";
    let refined_same = "Keep discussing Nav's pagination bug and add a unit test.";
    let (url, captured, _server) = spawn_refiner_mock(vec![
        (
            "200 OK",
            refiner_ok_body(refined_cross),
            Duration::ZERO,
        ),
        (
            "200 OK",
            refiner_ok_body(refined_same),
            Duration::ZERO,
        ),
    ])
    .await;

    let db = dir.path().join("hs.db");
    let sock = dir.path().join("hs.sock");
    let mut env = HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    env.insert(
        "PROJECT_ROOTS".into(),
        projects_root.to_string_lossy().into_owned(),
    );
    env.insert("SUMMARIZER_API_URL".into(), url);
    env.insert("PROMPT_CLARIFICATION_MODE".into(), "supervisor".into());
    env.insert("SUMMARIZER_API_KEY".into(), "sk-focus-iso".into());
    env.insert("SUMMARIZER_MODEL".into(), "gemini-3.5-flash-lite".into());
    let cfg = AppConfig::from_map(&env).unwrap();

    let store = Arc::new(Store::open(&db).unwrap());
    let mut nav = sample_agent("w-nav", "Nav", AgentStatus::Idle);
    nav.pid = 2001;
    nav.session_id = Some("s-nav".into());
    store.upsert_agent(&nav).unwrap();
    store.set_focus(Some("w-nav")).unwrap();

    let mut auth = sample_agent("w-auth", "Auth", AgentStatus::Idle);
    auth.pid = 2002;
    auth.session_id = Some("s-auth".into());
    store.upsert_agent(&auth).unwrap();

    let mut stopped = sample_agent("w-stopped", "Stopped", AgentStatus::Interrupted);
    stopped.pid = 2003;
    stopped.session_id = Some("s-stopped".into());
    stopped.previous_status = Some(AgentStatus::Idle);
    stopped.worktree_path = Some(projects_root.join("alpha"));
    store.upsert_agent(&stopped).unwrap();

    let backend = Arc::new(hypersession_terminal::test_support::FakeAgentBackend::default().with_kitty_spawn());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Gemini, SessionUpdateSupport::InPlace);

    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model.clone()),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Gemini,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);

    wait_for("initial connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    // 1. switch_focus from active Nav -> active Auth clears buffered Nav speech.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-nav-1".into()),
        transcript: "Nav secret context that must never leak to Auth.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-sw-auth".into(),
        name: "switch_focus".into(),
        arguments: json!({ "agent": "Auth" }),
    });
    wait_for("switch_focus to Auth completed", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-sw-auth")
    })
    .await;
    assert_eq!(store.get_focus().unwrap().as_deref(), Some("w-auth"));

    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-dp-auth-after-sw".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "check auth logs" }),
    });
    wait_for("dispatch to Auth after switch_focus completed", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-dp-auth-after-sw")
    })
    .await;
    assert_eq!(backend.dispatches.lock().unwrap()[0].agent_id, "w-auth");
    assert_eq!(
        backend.dispatches.lock().unwrap()[0].message,
        "check auth logs"
    );
    assert_eq!(captured.lock().await.len(), 0);

    // 2. Targeted single-Agent auto-focus (Auth -> Nav) clears buffered Auth speech.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-auth-1".into()),
        transcript: "Auth secret context that must never leak to Nav.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-dp-nav-targeted".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "agent": "Nav", "message": "check nav routing" }),
    });
    wait_for("targeted dispatch to Nav completed", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-dp-nav-targeted")
    })
    .await;
    assert_eq!(store.get_focus().unwrap().as_deref(), Some("w-nav"));
    assert_eq!(backend.dispatches.lock().unwrap()[1].agent_id, "w-nav");
    assert_eq!(
        backend.dispatches.lock().unwrap()[1].message,
        refined_cross
    );
    {
        let reqs = captured.lock().await;
        assert_eq!(reqs.len(), 1);
        let cross_prompt = gate_user_prompt_from_req(&reqs[0]);
        assert!(
            cross_prompt.contains("orchestrator_draft:\ncheck nav routing"),
            "cross-agent dispatch must still pass orchestrator_draft to Gate: {cross_prompt}"
        );
        assert!(
            !cross_prompt.contains("Auth secret context"),
            "cross-agent dispatch must never leak Auth's spoken chatter: {cross_prompt}"
        );
        assert!(
            !cross_prompt.contains("Dialogue:"),
            "cross-agent dispatch must send empty dialogue: {cross_prompt}"
        );
    }

    // 3. Keeping Focus on the same Agent (Nav -> Nav) preserves buffered dialogue.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-nav-same".into()),
        transcript: "About Nav's pagination bug, please add a unit test.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-sw-nav-same".into(),
        name: "switch_focus".into(),
        arguments: json!({ "agent": "Nav" }),
    });
    wait_for("same-agent switch_focus completed", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-sw-nav-same")
    })
    .await;
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-dp-nav-same".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "agent": "Nav", "message": "fix pagination" }),
    });
    wait_for("same-agent dispatch completed", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-dp-nav-same")
    })
    .await;
    assert_eq!(backend.dispatches.lock().unwrap()[2].agent_id, "w-nav");
    assert_eq!(backend.dispatches.lock().unwrap()[2].message, refined_same);
    assert_eq!(captured.lock().await.len(), 2);

    // 4. create_agent (focus: true) from active Nav -> new Agent clears buffered Nav speech.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-nav-before-create".into()),
        transcript: "Nav context before spawning a new agent.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-create-new".into(),
        name: "create_agent".into(),
        arguments: json!({ "project": "alpha" }),
    });
    wait_for("create_agent completed", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-create-new")
    })
    .await;
    let created_id = store.get_focus().unwrap().unwrap();
    assert_ne!(created_id, "w-nav");

    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-dp-created".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "run smoke tests" }),
    });
    wait_for("dispatch to created agent completed", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-dp-created")
    })
    .await;
    assert_eq!(backend.dispatches.lock().unwrap()[3].agent_id, created_id);
    assert_eq!(
        backend.dispatches.lock().unwrap()[3].message,
        "run smoke tests"
    );
    assert_eq!(captured.lock().await.len(), 2);

    // 5. restore_agent (focus: true) from active created agent -> Stopped clears buffered speech.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-created-before-restore".into()),
        transcript: "Created agent context before restoring Stopped.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-restore-stopped".into(),
        name: "restore_agent".into(),
        arguments: json!({ "agent": "Stopped", "focus": true }),
    });
    wait_for("restore_agent completed", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-restore-stopped")
    })
    .await;
    assert_eq!(store.get_focus().unwrap().as_deref(), Some("w-stopped"));

    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-dp-stopped".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "resume work" }),
    });
    wait_for("dispatch to restored agent completed", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-dp-stopped")
    })
    .await;
    assert_eq!(backend.dispatches.lock().unwrap()[4].agent_id, "w-stopped");
    assert_eq!(backend.dispatches.lock().unwrap()[4].message, "resume work");
    assert_eq!(captured.lock().await.len(), 2);

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_supervisor_dispatch_gate_needs_clarification_holds_dispatch_and_preserves_buffer()
{
    let store = Arc::new(Store::open_in_memory().unwrap());
    let mut auth = sample_agent("w-auth", "Auth", AgentStatus::Idle);
    auth.branch_name = Some("feat/auth".into());
    auth.last_summary = Some("JWT middleware ready".into());
    auth.needs_from_user = Some("Pick retry strategy".into());
    store.upsert_agent(&auth).unwrap();
    store.set_focus(Some("w-auth")).unwrap();

    let (gate_url, captured, gate_server) = spawn_refiner_mock(vec![
        (
            "200 OK",
            gate_needs_clarification_body(
                "Use fixed delay or exponential backoff?",
                Some("Exponential backoff capped at 250ms."),
            ),
            Duration::ZERO,
        ),
        (
            "200 OK",
            refiner_ok_body(
                "Refactor retry logic in reconnect.rs using exponential backoff capped at 250ms.",
            ),
            Duration::ZERO,
        ),
    ])
    .await;

    let mut cfg = AppConfig::defaults(PathBuf::from("/tmp/hs.db"), PathBuf::from("/tmp/hs.sock"));
    cfg.prompt_clarification_mode = hypersession_core::PromptClarificationMode::Supervisor;
    cfg.summarizer_api_url = gate_url;
    cfg.summarizer_api_key = Some("sk-gate".into());
    cfg.summarizer_model = "gemini-3.5-flash-lite".into();

    let backend = Arc::new(hypersession_terminal::test_support::FakeAgentBackend::default());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Gemini, SessionUpdateSupport::InPlace);

    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model.clone()),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Gemini,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);
    wait_for("initial connection", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    // First turn: ambiguous directive returns needs_clarification, holds dispatch, keeps buffer.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-1".into()),
        transcript: "Refactor retry logic in reconnect.rs.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-dp-1".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "Refactor retry logic in reconnect.rs" }),
    });
    wait_for("first dispatch_to_agent tool output", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-dp-1")
    })
    .await;

    assert!(
        backend.dispatches.lock().unwrap().is_empty(),
        "AgentBackend must not be called on needs_clarification"
    );
    let first_json = state
        .lock()
        .unwrap()
        .sent_tool_outputs
        .iter()
        .find(|(id, _, _)| id == "c-dp-1")
        .map(|(_, _, out)| out.clone())
        .unwrap();
    assert_eq!(first_json["ok"], true);
    assert_eq!(first_json["status"], "needs_clarification");
    assert_eq!(
        first_json["question"],
        "Use fixed delay or exponential backoff?"
    );
    assert_eq!(
        first_json["defaultSuggestion"],
        "Exponential backoff capped at 250ms."
    );
    assert_eq!(first_json["round"], 1);
    assert_eq!(first_json["maxRounds"], 2);
    assert_eq!(first_json["agent"]["id"], "w-auth");
    assert_eq!(first_json["agent"]["name"], "Auth");

    // Second turn: user answers; buffer preserved so both turns are sent to the Gate.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-2".into()),
        transcript: "Exponential backoff capped at 250ms.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-dp-2".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "Refactor retry logic with exponential backoff capped at 250ms" }),
    });
    wait_for("second dispatch_to_agent tool output", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-dp-2")
    })
    .await;

    let dispatches = backend.dispatches.lock().unwrap().clone();
    assert_eq!(dispatches.len(), 1);
    assert_eq!(dispatches[0].agent_id, "w-auth");
    assert_eq!(
        dispatches[0].message,
        "Refactor retry logic in reconnect.rs using exponential backoff capped at 250ms."
    );

    if tokio::time::timeout(Duration::from_secs(2), gate_server)
        .await
        .is_err()
    {
        let reqs = captured.lock().await;
        panic!(
            "timed out waiting for gate server; got {} requests: {:?}",
            reqs.len(),
            reqs.iter().map(|r| gate_user_prompt_from_req(r)).collect::<Vec<_>>()
        );
    }
    let reqs = captured.lock().await;
    assert_eq!(reqs.len(), 2);

    let (_, req1_body) = reqs[0].split_once("\r\n\r\n").unwrap();
    let req1_json: Value = serde_json::from_str(req1_body).unwrap();
    let req1_user = req1_json["messages"][1]["content"].as_str().unwrap();
    assert!(req1_user.contains("orchestrator_draft:\nRefactor retry logic in reconnect.rs"));
    assert!(req1_user.contains("name: Auth"));
    assert!(req1_user.contains("branch_name: feat/auth"));
    assert!(req1_user.contains("last_summary: JWT middleware ready"));
    assert!(req1_user.contains("needs_from_user: Pick retry strategy"));
    assert!(req1_user.contains("allow_clarification: true"));
    assert!(req1_user.contains("clarification_round: 0 / 2"));

    let (_, req2_body) = reqs[1].split_once("\r\n\r\n").unwrap();
    let req2_json: Value = serde_json::from_str(req2_body).unwrap();
    let req2_user = req2_json["messages"][1]["content"].as_str().unwrap();
    assert!(req2_user.contains("clarification_round: 1 / 2"));
    assert!(
        req2_user.contains("Refactor retry logic in reconnect.rs."),
        "preserved first user turn must be sent on second gate call: {req2_user}"
    );
    assert!(
        req2_user.contains("Exponential backoff capped at 250ms."),
        "second user answer must be included on second gate call: {req2_user}"
    );

    handle.shutdown().await;
}

fn gate_user_prompt_from_req(raw_req: &str) -> String {
    let (_, body) = raw_req.split_once("\r\n\r\n").unwrap();
    let json: Value = serde_json::from_str(body).unwrap();
    json["messages"][1]["content"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn harness_supervisor_bypasses_clarification_for_skip_interrupt_short_steer_and_pending_question()
{
    let store = Arc::new(Store::open_in_memory().unwrap());
    let auth = sample_agent("w-auth", "Auth", AgentStatus::Idle);
    let mut run = sample_agent("w-run", "Run", AgentStatus::Running);
    run.pid = 1002;
    let mut needs = sample_agent("w-needs", "Needs", AgentStatus::NeedsInput);
    needs.pid = 1003;
    needs.pending_question = Some(sample_pending_question("q-1"));
    store.upsert_agent(&auth).unwrap();
    store.upsert_agent(&run).unwrap();
    store.upsert_agent(&needs).unwrap();
    store.set_focus(Some("w-auth")).unwrap();

    // Gate always tries to ask a clarification question; every bypass must coerce to allow_clarification: false and dispatch.
    let (gate_url, captured, gate_server) = spawn_refiner_mock(vec![
        (
            "200 OK",
            gate_needs_clarification_body("Should I do A or B?", Some("A")),
            Duration::ZERO,
        ),
        (
            "200 OK",
            gate_needs_clarification_body("Should I do A or B?", Some("A")),
            Duration::ZERO,
        ),
        (
            "200 OK",
            gate_needs_clarification_body("Should I do A or B?", Some("A")),
            Duration::ZERO,
        ),
    ])
    .await;

    let mut cfg = AppConfig::defaults(PathBuf::from("/tmp/hs.db"), PathBuf::from("/tmp/hs.sock"));
    cfg.prompt_clarification_mode = hypersession_core::PromptClarificationMode::Supervisor;
    cfg.summarizer_api_url = gate_url;
    cfg.summarizer_api_key = Some("sk-gate".into());
    cfg.summarizer_model = "gemini-3.5-flash-lite".into();
    let backend = Arc::new(hypersession_terminal::test_support::FakeAgentBackend::default());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Gemini, SessionUpdateSupport::InPlace);

    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model.clone()),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Gemini,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);
    wait_for("initial connection", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    // 1. skip_clarification: true on Idle agent dispatches with allow_clarification: false.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-1".into()),
        transcript: "Refactor auth middleware and send directly.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-skip".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({
            "message": "Refactor auth middleware",
            "skip_clarification": true
        }),
    });
    wait_for("c-skip output", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-skip")
    })
    .await;
    assert_eq!(backend.dispatches.lock().unwrap().len(), 1);

    // 2. mode: "interrupt" dispatches with allow_clarification: false.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-2".into()),
        transcript: "Stop everything and revert auth.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-int".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({
            "message": "Stop everything and revert auth",
            "mode": "interrupt"
        }),
    });
    wait_for("c-int output", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-int")
    })
    .await;
    assert_eq!(backend.dispatches.lock().unwrap().len(), 2);

    // 3. Short mid-turn steer follow-up targeting a Running agent dispatches with allow_clarification: false.
    runtime.switch_focus("w-run").await.unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-3".into()),
        transcript: "Also use snake_case for the new field.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-steer".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({
            "message": "Also use snake_case for the new field",
            "mode": "steer"
        }),
    });
    wait_for("c-steer output", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-steer")
    })
    .await;
    assert_eq!(backend.dispatches.lock().unwrap().len(), 3);

    // 4. NeedsInput pending_question free-text reply bypasses the Gate completely (no 4th HTTP request).
    runtime.switch_focus("w-needs").await.unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-4".into()),
        transcript: "Use Postgres with a 5 minute timeout.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-ans".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({
            "message": "Use Postgres with a 5 minute timeout."
        }),
    });
    wait_for("c-ans output", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-ans")
    })
    .await;
    assert_eq!(backend.dispatches.lock().unwrap().len(), 3);
    assert_eq!(backend.answers.lock().unwrap().len(), 1);

    if tokio::time::timeout(Duration::from_secs(2), gate_server)
        .await
        .is_err()
    {
        let reqs = captured.lock().await;
        panic!(
            "timed out waiting for gate server; got {} requests: {:?}",
            reqs.len(),
            reqs.iter().map(|r| gate_user_prompt_from_req(r)).collect::<Vec<_>>()
        );
    }
    let reqs = captured.lock().await;
    assert_eq!(reqs.len(), 3, "pending_question reply must bypass Gate HTTP");
    for (idx, req) in reqs.iter().enumerate() {
        let user_prompt = gate_user_prompt_from_req(req);
        assert!(
            user_prompt.contains("allow_clarification: false"),
            "gate request {idx} must set allow_clarification: false: {user_prompt}"
        );
    }

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_supervisor_caps_clarification_at_two_rounds_and_forces_dispatch() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let auth = sample_agent("w-auth", "Auth", AgentStatus::Idle);
    store.upsert_agent(&auth).unwrap();
    store.set_focus(Some("w-auth")).unwrap();

    let (gate_url, captured, gate_server) = spawn_refiner_mock(vec![
        (
            "200 OK",
            gate_needs_clarification_body("Round 1 question?", Some("Default 1")),
            Duration::ZERO,
        ),
        (
            "200 OK",
            gate_needs_clarification_body("Round 2 question?", Some("Default 2")),
            Duration::ZERO,
        ),
        // Third call receives allow_clarification: false; even if LLM tries needs_clarification it must dispatch.
        (
            "200 OK",
            gate_needs_clarification_body("Should never be asked!", Some("Nope")),
            Duration::ZERO,
        ),
        // After successful dispatch, round resets back to 0 so a fresh task can clarify again.
        (
            "200 OK",
            gate_needs_clarification_body("Fresh task question?", Some("Fresh default")),
            Duration::ZERO,
        ),
    ])
    .await;

    let mut cfg = AppConfig::defaults(PathBuf::from("/tmp/hs.db"), PathBuf::from("/tmp/hs.sock"));
    cfg.prompt_clarification_mode = hypersession_core::PromptClarificationMode::Supervisor;
    cfg.summarizer_api_url = gate_url;
    cfg.summarizer_api_key = Some("sk-gate".into());
    cfg.summarizer_model = "gemini-3.5-flash-lite".into();
    let backend = Arc::new(hypersession_terminal::test_support::FakeAgentBackend::default());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Gemini, SessionUpdateSupport::InPlace);

    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model.clone()),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Gemini,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);
    wait_for("initial connection", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    // Round 0 -> needs_clarification (round 1).
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-1".into()),
        transcript: "Build caching layer.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-r1".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "Build caching layer" }),
    });
    wait_for("c-r1", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-r1")
    })
    .await;
    assert!(backend.dispatches.lock().unwrap().is_empty());

    // Round 1 -> needs_clarification (round 2).
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-2".into()),
        transcript: "Use LRU.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-r2".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "Build caching layer with LRU" }),
    });
    wait_for("c-r2", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-r2")
    })
    .await;
    assert!(backend.dispatches.lock().unwrap().is_empty());

    // Round 2 -> capped! allow_clarification MUST be false and dispatch MUST happen immediately.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-3".into()),
        transcript: "Max 512 entries.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-r3".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "Build LRU caching layer with max 512 entries" }),
    });
    wait_for("c-r3", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-r3")
    })
    .await;
    assert_eq!(backend.dispatches.lock().unwrap().len(), 1);

    // Round reset after successful dispatch: once agent is Idle again, a fresh task starts at round 0 / 2 with allow_clarification: true.
    store.upsert_agent(&auth).unwrap();
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-4".into()),
        transcript: "Now redo metrics.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-r4".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "Redo metrics" }),
    });
    wait_for("c-r4", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-r4")
    })
    .await;
    let r4_out = state
        .lock()
        .unwrap()
        .sent_tool_outputs
        .iter()
        .find(|(id, _, _)| id == "c-r4")
        .map(|(_, _, out)| out.clone())
        .unwrap();
    assert_eq!(r4_out["status"], "needs_clarification");
    assert_eq!(r4_out["round"], 1);

    if tokio::time::timeout(Duration::from_secs(2), gate_server)
        .await
        .is_err()
    {
        let reqs = captured.lock().await;
        panic!(
            "timed out waiting for gate server; got {} requests: {:?}",
            reqs.len(),
            reqs.iter().map(|r| gate_user_prompt_from_req(r)).collect::<Vec<_>>()
        );
    }
    let reqs = captured.lock().await;
    assert_eq!(reqs.len(), 4);
    let p1 = gate_user_prompt_from_req(&reqs[0]);
    let p2 = gate_user_prompt_from_req(&reqs[1]);
    let p3 = gate_user_prompt_from_req(&reqs[2]);
    let p4 = gate_user_prompt_from_req(&reqs[3]);
    assert!(p1.contains("allow_clarification: true") && p1.contains("clarification_round: 0 / 2"));
    assert!(p2.contains("allow_clarification: true") && p2.contains("clarification_round: 1 / 2"));
    assert!(
        p3.contains("allow_clarification: false") && p3.contains("clarification_round: 2 / 2"),
        "third round must cap and force allow_clarification: false: {p3}"
    );
    assert!(
        p4.contains("allow_clarification: true") && p4.contains("clarification_round: 0 / 2"),
        "successful dispatch must reset clarification round to 0: {p4}"
    );

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_supervisor_resets_clarification_rounds_on_focus_switch_cancel_sleep_disconnect_and_coordination_tools()
{
    let store = Arc::new(Store::open_in_memory().unwrap());
    let auth = sample_agent("w-auth", "Auth", AgentStatus::Idle);
    let mut nav = sample_agent("w-nav", "Nav", AgentStatus::Idle);
    nav.pid = 1002;
    store.upsert_agent(&auth).unwrap();
    store.upsert_agent(&nav).unwrap();
    store.set_focus(Some("w-auth")).unwrap();

    // Expect 5 reset cycles: each starts at 0 / 2 after the previous reset.
    let mut responses = Vec::new();
    for i in 0..5 {
        responses.push((
            "200 OK",
            gate_needs_clarification_body(&format!("Q{i}?"), Some("Default")),
            Duration::ZERO,
        ));
    }
    let (gate_url, captured, gate_server) = spawn_refiner_mock(responses).await;

    let mut cfg = AppConfig::defaults(PathBuf::from("/tmp/hs.db"), PathBuf::from("/tmp/hs.sock"));
    cfg.prompt_clarification_mode = hypersession_core::PromptClarificationMode::Supervisor;
    cfg.summarizer_api_url = gate_url;
    cfg.summarizer_api_key = Some("sk-gate".into());
    cfg.summarizer_model = "gemini-3.5-flash-lite".into();
    let backend = Arc::new(hypersession_terminal::test_support::FakeAgentBackend::default());
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Gemini, SessionUpdateSupport::InPlace);

    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model.clone()),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Gemini,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);
    wait_for("initial connection", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    async fn trigger_round_one(
        model: &FakeRealtimeModel,
        state: &Arc<Mutex<FakeModelState>>,
        call_id: &str,
        item_id: &str,
        text: &str,
    ) {
        model.emit(ModelEvent::UserTranscriptCompleted {
            item_id: Some(item_id.into()),
            transcript: text.into(),
        });
        model.emit(ModelEvent::ToolCallRequested {
            call_id: call_id.into(),
            name: "dispatch_to_agent".into(),
            arguments: json!({ "message": text }),
        });
        wait_for(call_id, || {
            state
                .lock()
                .unwrap()
                .sent_tool_outputs
                .iter()
                .any(|(id, _, _)| id == call_id)
        })
        .await;
    }

    // 1. Trigger round 1, then active Focus switch w-auth -> w-nav -> w-auth resets round.
    trigger_round_one(&model, &state, "c-1", "u-1", "Task one").await;
    runtime.switch_focus("w-nav").await.unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    runtime.switch_focus("w-auth").await.unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;

    // 2. Trigger round 1, then cancel_agent resets round.
    trigger_round_one(&model, &state, "c-2", "u-2", "Task two").await;
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-cancel".into(),
        name: "cancel_agent".into(),
        arguments: json!({ "agent": "w-auth" }),
    });
    wait_for("c-cancel", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-cancel")
    })
    .await;

    // 3. Trigger round 1, then unrelated coordination tool (list_agents) resets round.
    trigger_round_one(&model, &state, "c-3", "u-3", "Task three").await;
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-list".into(),
        name: "list_agents".into(),
        arguments: json!({}),
    });
    wait_for("c-list", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-list")
    })
    .await;

    // 4. Trigger round 1, then disconnect and reconnect resets round.
    trigger_round_one(&model, &state, "c-4", "u-4", "Task four").await;
    model.emit(ModelEvent::Disconnected {
        provider: VoiceProvider::Gemini,
        reason: "network drop".into(),
    });
    wait_for("voice disconnected", || {
        runtime.status().voice_state == VoiceState::Standby
            || runtime.status().voice_state == VoiceState::Off
    })
    .await;
    let _ = runtime.execute_ctl(CtlRequest::PttDown).await;
    wait_for("reconnected after disconnect", || {
        state.lock().unwrap().connect_calls.len() == 2
    })
    .await;
    let _ = runtime.execute_ctl(CtlRequest::PttUp).await;

    // 5. Trigger round 1, then standby sleep (via voice toggle off/on) resets round.
    trigger_round_one(&model, &state, "c-5", "u-5", "Task five").await;
    let _ = runtime.execute_ctl(CtlRequest::TogglePause).await;
    wait_for("slept on voice off", || {
        state.lock().unwrap().close_count >= 1
    })
    .await;
    let _ = runtime.execute_ctl(CtlRequest::TogglePause).await;
    wait_for("reconnected after sleep", || {
        state.lock().unwrap().connect_calls.len() == 3
    })
    .await;

    if tokio::time::timeout(Duration::from_secs(2), gate_server)
        .await
        .is_err()
    {
        let reqs = captured.lock().await;
        panic!(
            "timed out waiting for gate server; got {} requests: {:?}",
            reqs.len(),
            reqs.iter().map(|r| gate_user_prompt_from_req(r)).collect::<Vec<_>>()
        );
    }
    let reqs = captured.lock().await;
    assert_eq!(reqs.len(), 5);
    for (idx, req) in reqs.iter().enumerate() {
        let prompt = gate_user_prompt_from_req(req);
        assert!(
            prompt.contains("clarification_round: 0 / 2"),
            "request {idx} must start at clarification_round: 0 / 2 after reset: {prompt}"
        );
    }

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_supervisor_call_skill_gates_prompted_and_bypasses_empty_prompt() {
    use hypersession_terminal::{SkillEntry, SkillKind, SkillSource};

    let (gate_url, captured, gate_server) = spawn_refiner_mock(vec![
        // 1. grill-me round 1 -> needs_clarification
        (
            "200 OK",
            gate_needs_clarification_body(
                "Which module should grill-me focus on?",
                Some("Focus on auth middleware."),
            ),
            Duration::ZERO,
        ),
        // 2. grill-me round 2 (follow-up answer) -> Ready
        (
            "200 OK",
            refiner_ok_body("Grill the auth middleware token refresh edge cases."),
            Duration::ZERO,
        ),
        // 3. skip_clarification: true -> allow_clarification: false
        (
            "200 OK",
            refiner_ok_body("Grill the retry logic right now."),
            Duration::ZERO,
        ),
        // 4. round cap check: round 1 -> needs_clarification
        (
            "200 OK",
            gate_needs_clarification_body("First question?", None),
            Duration::ZERO,
        ),
        // 5. round cap check: round 2 -> needs_clarification
        (
            "200 OK",
            gate_needs_clarification_body("Second question?", None),
            Duration::ZERO,
        ),
        // 6. round cap check: round 3 -> allow_clarification: false -> Ready
        (
            "200 OK",
            refiner_ok_body("Proceed with default scope."),
            Duration::ZERO,
        ),
    ])
    .await;

    let (_runtime, _store, backend, model, state, handle) =
        setup_dispatch_harness(gate_url, Some("sk-skill-gate"));
    backend.skills.lock().unwrap().push(SkillEntry {
        name: "grill-me".into(),
        slash_command: "/grill-me".into(),
        kind: SkillKind::Skill,
        source: SkillSource::Global,
        path: PathBuf::from("/tmp/skills/grill-me/SKILL.md"),
        aliases: Vec::new(),
        behavior: hypersession_terminal::SlashCommandBehavior::AgentTurn,
    });

    wait_for("initial connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    // 0. Empty prompt call_skill bypasses the Gate completely.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-empty".into()),
        transcript: "Run grill-me.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-skill-empty".into(),
        name: "call_skill".into(),
        arguments: json!({ "skill": "grill-me", "prompt": "   " }),
    });
    wait_for("c-skill-empty done", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-skill-empty")
    })
    .await;
    assert_eq!(captured.lock().await.len(), 0);
    assert_eq!(backend.slash_dispatches.lock().unwrap().len(), 1);
    assert_eq!(
        backend.slash_dispatches.lock().unwrap()[0].message,
        "/grill-me"
    );

    // 1. Non-empty prompt enters the Gate, holds execution, preserves buffer.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-1".into()),
        transcript: "Run grill-me on the backend.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-skill-1".into(),
        name: "call_skill".into(),
        arguments: json!({ "skill": "grill-me", "prompt": "on the backend" }),
    });
    wait_for("c-skill-1 done", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-skill-1")
    })
    .await;
    assert_eq!(
        backend.slash_dispatches.lock().unwrap().len(),
        1,
        "call_skill must be held on needs_clarification"
    );
    let out1 = state
        .lock()
        .unwrap()
        .sent_tool_outputs
        .iter()
        .find(|(id, _, _)| id == "c-skill-1")
        .unwrap()
        .2
        .clone();
    assert_eq!(out1["ok"], true);
    assert_eq!(out1["status"], "needs_clarification");
    assert_eq!(out1["question"], "Which module should grill-me focus on?");
    assert_eq!(out1["defaultSuggestion"], "Focus on auth middleware.");
    assert_eq!(out1["round"], 1);
    assert_eq!(out1["maxRounds"], 2);
    assert_eq!(out1["agent"]["id"], "w-nav");

    // 2. Follow-up answer preserves first turn and merges into dispatched skill prompt.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-2".into()),
        transcript: "Auth middleware token refresh edge cases.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-skill-2".into(),
        name: "call_skill".into(),
        arguments: json!({ "skill": "grill-me", "prompt": "auth middleware token refresh edge cases" }),
    });
    wait_for("c-skill-2 done", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-skill-2")
    })
    .await;
    assert_eq!(backend.slash_dispatches.lock().unwrap().len(), 2);
    assert_eq!(
        backend.slash_dispatches.lock().unwrap()[1].message,
        "/grill-me Grill the auth middleware token refresh edge cases."
    );

    // 3. skip_clarification: true sends allow_clarification: false.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-3".into()),
        transcript: "Run grill-me on retry logic, skip questions.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-skill-skip".into(),
        name: "call_skill".into(),
        arguments: json!({
            "skill": "grill-me",
            "prompt": "retry logic",
            "skip_clarification": true
        }),
    });
    wait_for("c-skill-skip done", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-skill-skip")
    })
    .await;

    // 4-6. Round cap: two needs_clarification rounds force allow_clarification: false on round 3.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-cap-1".into()),
        transcript: "Run grill-me on something.".into(),
    });
    for (call_id, prompt) in [
        ("c-cap-1", "something"),
        ("c-cap-2", "still unclear"),
        ("c-cap-3", "just go ahead"),
    ] {
        model.emit(ModelEvent::ToolCallRequested {
            call_id: call_id.into(),
            name: "call_skill".into(),
            arguments: json!({ "skill": "grill-me", "prompt": prompt }),
        });
        wait_for(call_id, || {
            state
                .lock()
                .unwrap()
                .sent_tool_outputs
                .iter()
                .any(|(id, _, _)| id == call_id)
        })
        .await;
    }

    if tokio::time::timeout(Duration::from_secs(2), gate_server)
        .await
        .is_err()
    {
        panic!("timed out waiting for gate server");
    }
    let reqs = captured.lock().await;
    assert_eq!(reqs.len(), 6);

    let p0 = gate_user_prompt_from_req(&reqs[0]);
    assert!(p0.contains("allow_clarification: true"));
    assert!(p0.contains("clarification_round: 0 / 2"));

    let p1 = gate_user_prompt_from_req(&reqs[1]);
    assert!(p1.contains("allow_clarification: true"));
    assert!(p1.contains("clarification_round: 1 / 2"));
    assert!(p1.contains("Run grill-me on the backend."));
    assert!(p1.contains("Auth middleware token refresh edge cases."));

    let p2 = gate_user_prompt_from_req(&reqs[2]);
    assert!(p2.contains("allow_clarification: false"));

    assert!(gate_user_prompt_from_req(&reqs[3]).contains("clarification_round: 0 / 2"));
    assert!(gate_user_prompt_from_req(&reqs[4]).contains("clarification_round: 1 / 2"));
    let p5 = gate_user_prompt_from_req(&reqs[5]);
    assert!(p5.contains("clarification_round: 2 / 2"));
    assert!(p5.contains("allow_clarification: false"));

    assert_eq!(
        backend.slash_dispatches.lock().unwrap()[3].message,
        "/grill-me Proceed with default scope."
    );

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_supervisor_inline_create_agent_spawns_idle_on_needs_clarification_and_carries_round_to_dispatch()
{
    let dir = tempfile::tempdir().unwrap();
    let projects_root = dir.path().join("projects");
    init_temp_project_repo(&projects_root, "alpha");

    let (gate_url, captured, gate_server) = spawn_refiner_mock(vec![
        // 1. Inline create_agent -> needs_clarification (round 1)
        (
            "200 OK",
            gate_needs_clarification_body(
                "Which bug in alpha should I fix?",
                Some("Fix the reconnect timeout bug."),
            ),
            Duration::ZERO,
        ),
        // 2. Follow-up dispatch_to_agent -> needs_clarification (round 2)
        (
            "200 OK",
            gate_needs_clarification_body(
                "Should I add a regression test as well?",
                Some("Yes, add a unit test."),
            ),
            Duration::ZERO,
        ),
        // 3. Round 3 dispatch_to_agent -> capped at allow_clarification: false -> Ready
        (
            "200 OK",
            refiner_ok_body("Fix the reconnect timeout bug in alpha and add a unit test."),
            Duration::ZERO,
        ),
    ])
    .await;

    let db = dir.path().join("hs.db");
    let sock = dir.path().join("hs.sock");
    let mut env = HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    env.insert(
        "PROJECT_ROOTS".into(),
        projects_root.to_string_lossy().into_owned(),
    );
    env.insert("SUMMARIZER_API_URL".into(), gate_url);
    env.insert("SUMMARIZER_API_KEY".into(), "sk-inline-create".into());
    env.insert("PROMPT_CLARIFICATION_MODE".into(), "supervisor".into());
    env.insert("SUMMARIZER_MODEL".into(), "gemini-3.5-flash-lite".into());
    let cfg = AppConfig::from_map(&env).unwrap();

    let store = Arc::new(Store::open(&db).unwrap());
    let backend = Arc::new(
        hypersession_terminal::test_support::FakeAgentBackend::default().with_kitty_spawn(),
    );
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Gemini, SessionUpdateSupport::InPlace);

    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model.clone()),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Gemini,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);

    wait_for("initial connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    // 1. User asks to create an agent with an ambiguous inline prompt.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-create-1".into()),
        transcript: "Spawn an agent on alpha to fix the bug.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-create-1".into(),
        name: "create_agent".into(),
        arguments: json!({ "project": "alpha", "prompt": "fix the bug" }),
    });
    wait_for("c-create-1 done", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-create-1")
    })
    .await;

    // Agent spawned immediately as Idle with prompt stripped and Focus shifted.
    let spawned = backend.spawned.lock().unwrap().clone();
    assert_eq!(spawned.len(), 1);
    assert_eq!(
        spawned[0].prompt, None,
        "inline prompt must be stripped when Gate returns needs_clarification"
    );
    let create_out = state
        .lock()
        .unwrap()
        .sent_tool_outputs
        .iter()
        .find(|(id, _, _)| id == "c-create-1")
        .unwrap()
        .2
        .clone();
    assert_eq!(create_out["ok"], true);
    assert_eq!(create_out["status"], "needs_clarification");
    assert_eq!(create_out["question"], "Which bug in alpha should I fix?");
    assert_eq!(
        create_out["defaultSuggestion"],
        "Fix the reconnect timeout bug."
    );
    assert_eq!(create_out["round"], 1);
    assert_eq!(create_out["maxRounds"], 2);
    let created_id = create_out["agent"]["id"].as_str().unwrap().to_string();
    assert_eq!(create_out["agent"]["status"], "idle");
    assert!(
        create_out["baseBranch"]
            .as_str()
            .is_some_and(|b| !b.is_empty()),
        "create_agent needs_clarification payload must include baseBranch: {create_out}"
    );
    assert_eq!(
        store.get_focus().unwrap().as_deref(),
        Some(created_id.as_str()),
        "Focus must shift immediately to the newly created Idle Agent"
    );

    // 2. Follow-up dispatch_to_agent carries forward round 1 -> sends 1 / 2 and preserved buffer.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-create-2".into()),
        transcript: "The reconnect timeout bug.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-dp-after-create-1".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "Fix the reconnect timeout bug" }),
    });
    wait_for("c-dp-after-create-1 done", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-dp-after-create-1")
    })
    .await;
    assert!(
        backend.dispatches.lock().unwrap().is_empty(),
        "round 2 dispatch must still be held on needs_clarification"
    );
    let dp1_out = state
        .lock()
        .unwrap()
        .sent_tool_outputs
        .iter()
        .find(|(id, _, _)| id == "c-dp-after-create-1")
        .unwrap()
        .2
        .clone();
    assert_eq!(dp1_out["status"], "needs_clarification");
    assert_eq!(dp1_out["round"], 2);
    assert_eq!(dp1_out["maxRounds"], 2);

    // 3. Round 3 dispatch_to_agent hits the 2-round cap and dispatches merged prompt.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-create-3".into()),
        transcript: "Yes, add a unit test.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-dp-after-create-2".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "Fix the reconnect timeout bug and add a unit test" }),
    });
    wait_for("c-dp-after-create-2 done", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-dp-after-create-2")
    })
    .await;

    let dispatches = backend.dispatches.lock().unwrap().clone();
    assert_eq!(dispatches.len(), 1);
    assert_eq!(dispatches[0].agent_id, created_id);
    assert_eq!(
        dispatches[0].message,
        "Fix the reconnect timeout bug in alpha and add a unit test."
    );

    if tokio::time::timeout(Duration::from_secs(2), gate_server)
        .await
        .is_err()
    {
        panic!("timed out waiting for gate server");
    }
    let reqs = captured.lock().await;
    assert_eq!(reqs.len(), 3);

    let p0 = gate_user_prompt_from_req(&reqs[0]);
    assert!(p0.contains("allow_clarification: true"));
    assert!(p0.contains("clarification_round: 0 / 2"));

    let p1 = gate_user_prompt_from_req(&reqs[1]);
    assert!(p1.contains("allow_clarification: true"));
    assert!(p1.contains("clarification_round: 1 / 2"));
    assert!(
        p1.contains("Spawn an agent on alpha to fix the bug."),
        "preserved transcript from inline create_agent must be forwarded: {p1}"
    );
    assert!(p1.contains("The reconnect timeout bug."));

    let p2 = gate_user_prompt_from_req(&reqs[2]);
    assert!(p2.contains("clarification_round: 2 / 2"));
    assert!(p2.contains("allow_clarification: false"));
    assert!(p2.contains("Spawn an agent on alpha to fix the bug."));
    assert!(p2.contains("The reconnect timeout bug."));
    assert!(p2.contains("Yes, add a unit test."));

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_supervisor_inline_create_agent_from_active_focus_preserves_buffer() {
    let dir = tempfile::tempdir().unwrap();
    let projects_root = dir.path().join("projects");
    init_temp_project_repo(&projects_root, "alpha");

    let (gate_url, captured, gate_server) = spawn_refiner_mock(vec![
        (
            "200 OK",
            gate_needs_clarification_body("Which bug should alpha fix?", None),
            Duration::ZERO,
        ),
        (
            "200 OK",
            refiner_ok_body("Fix the reconnect timeout bug in alpha."),
            Duration::ZERO,
        ),
    ])
    .await;

    let db = dir.path().join("hs.db");
    let sock = dir.path().join("hs.sock");
    let mut env = HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    env.insert(
        "PROJECT_ROOTS".into(),
        projects_root.to_string_lossy().into_owned(),
    );
    env.insert("SUMMARIZER_API_URL".into(), gate_url);
    env.insert("SUMMARIZER_API_KEY".into(), "sk-inline-focus".into());
    env.insert("PROMPT_CLARIFICATION_MODE".into(), "supervisor".into());
    env.insert("SUMMARIZER_MODEL".into(), "gemini-3.5-flash-lite".into());
    let cfg = AppConfig::from_map(&env).unwrap();

    let store = Arc::new(Store::open(&db).unwrap());
    let prev = sample_agent("w-prev", "Prev", AgentStatus::Idle);
    store.upsert_agent(&prev).unwrap();
    store.set_focus(Some("w-prev")).unwrap();

    let backend = Arc::new(
        hypersession_terminal::test_support::FakeAgentBackend::default().with_kitty_spawn(),
    );
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        backend.clone(),
    ));
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Gemini, SessionUpdateSupport::InPlace);

    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model.clone()),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Gemini,
            idle_sleep_ms: 60_000,
            idle_check_interval: Duration::from_millis(50),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);
    wait_for("initial connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-1".into()),
        transcript: "Spawn a new agent on alpha to fix the bug.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-create-focus".into(),
        name: "create_agent".into(),
        arguments: json!({ "project": "alpha", "prompt": "fix the bug" }),
    });
    wait_for("c-create-focus done", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-create-focus")
    })
    .await;

    let create_out = state
        .lock()
        .unwrap()
        .sent_tool_outputs
        .iter()
        .find(|(id, _, _)| id == "c-create-focus")
        .unwrap()
        .2
        .clone();
    assert_eq!(create_out["status"], "needs_clarification");
    let created_id = create_out["agent"]["id"].as_str().unwrap().to_string();
    assert_eq!(
        store.get_focus().unwrap().as_deref(),
        Some(created_id.as_str())
    );

    // Follow-up dispatch must still carry round 1 and the original spoken turn.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-2".into()),
        transcript: "The reconnect timeout bug.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-dp-focus".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "message": "Fix the reconnect timeout bug" }),
    });
    wait_for("c-dp-focus done", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-dp-focus")
    })
    .await;

    if tokio::time::timeout(Duration::from_secs(2), gate_server)
        .await
        .is_err()
    {
        panic!("timed out waiting for gate server");
    }
    let reqs = captured.lock().await;
    assert_eq!(reqs.len(), 2);
    let p1 = gate_user_prompt_from_req(&reqs[1]);
    assert!(
        p1.contains("clarification_round: 1 / 2"),
        "round 1 must survive focus shift from w-prev to newly created agent: {p1}"
    );
    assert!(
        p1.contains("Spawn a new agent on alpha to fix the bug."),
        "transcript buffer must survive focus shift from w-prev to newly created agent: {p1}"
    );

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_supervisor_cross_agent_dispatch_and_call_skill_gate_without_previous_agent_chatter()
{
    use hypersession_terminal::{SkillEntry, SkillKind, SkillSource};

    let (gate_url, captured, gate_server) = spawn_refiner_mock(vec![
        // 1. Cross-agent dispatch Auth -> Nav returns needs_clarification
        (
            "200 OK",
            gate_needs_clarification_body(
                "Which Nav endpoint should be updated?",
                Some("Update /api/nav."),
            ),
            Duration::ZERO,
        ),
        // 2. Follow-up dispatch to Nav (proves Auth's buffer was purged even after needs_clarification)
        (
            "200 OK",
            refiner_ok_body("Update /api/nav endpoint."),
            Duration::ZERO,
        ),
        // 3. Cross-agent call_skill Nav -> Auth returns needs_clarification
        (
            "200 OK",
            gate_needs_clarification_body(
                "Which auth check should grill-me focus on?",
                Some("Token expiry."),
            ),
            Duration::ZERO,
        ),
    ])
    .await;

    let (_runtime, store, backend, model, state, handle) =
        setup_dispatch_harness(gate_url, Some("sk-cross-gate"));

    let mut auth = sample_agent("w-auth", "Auth", AgentStatus::Idle);
    auth.pid = 3002;
    auth.session_id = Some("s-auth".into());
    store.upsert_agent(&auth).unwrap();
    store.set_focus(Some("w-auth")).unwrap();

    backend.skills.lock().unwrap().push(SkillEntry {
        name: "grill-me".into(),
        slash_command: "/grill-me".into(),
        kind: SkillKind::Skill,
        source: SkillSource::Global,
        path: PathBuf::from("/tmp/skills/grill-me/SKILL.md"),
        aliases: Vec::new(),
        behavior: hypersession_terminal::SlashCommandBehavior::AgentTurn,
    });

    wait_for("initial connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    // 1. Cross-agent dispatch_to_agent from Auth -> Nav enters Gate with empty dialogue and returns needs_clarification.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-auth-secret".into()),
        transcript: "Auth private context that must be purged immediately.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-cross-dp-1".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "agent": "Nav", "message": "update the nav endpoint" }),
    });
    wait_for("c-cross-dp-1 done", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-cross-dp-1")
    })
    .await;

    let out1 = state
        .lock()
        .unwrap()
        .sent_tool_outputs
        .iter()
        .find(|(id, _, _)| id == "c-cross-dp-1")
        .unwrap()
        .2
        .clone();
    assert_eq!(out1["status"], "needs_clarification");
    assert_eq!(out1["question"], "Which Nav endpoint should be updated?");
    assert_eq!(out1["round"], 1);
    assert_eq!(backend.dispatches.lock().unwrap().len(), 0);

    // 2. Follow-up answer to Nav must NOT contain Auth's purged speech.
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-nav-followup".into()),
        transcript: "Use /api/nav.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-cross-dp-2".into(),
        name: "dispatch_to_agent".into(),
        arguments: json!({ "agent": "Nav", "message": "update /api/nav" }),
    });
    wait_for("c-cross-dp-2 done", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-cross-dp-2")
    })
    .await;
    assert_eq!(backend.dispatches.lock().unwrap().len(), 1);

    // 3. Cross-agent call_skill(prompt) from Nav -> Auth enters Gate with empty dialogue and returns needs_clarification.
    store.set_focus(Some("w-nav")).unwrap();
    model.emit(ModelEvent::UserTranscriptCompleted {
        item_id: Some("u-nav-secret".into()),
        transcript: "Nav private chatter that must not leak into Auth skill.".into(),
    });
    model.emit(ModelEvent::ToolCallRequested {
        call_id: "c-cross-skill".into(),
        name: "call_skill".into(),
        arguments: json!({ "agent": "Auth", "skill": "grill-me", "prompt": "review auth" }),
    });
    wait_for("c-cross-skill done", || {
        state
            .lock()
            .unwrap()
            .sent_tool_outputs
            .iter()
            .any(|(id, _, _)| id == "c-cross-skill")
    })
    .await;
    let out3 = state
        .lock()
        .unwrap()
        .sent_tool_outputs
        .iter()
        .find(|(id, _, _)| id == "c-cross-skill")
        .unwrap()
        .2
        .clone();
    assert_eq!(out3["status"], "needs_clarification");
    assert_eq!(out3["question"], "Which auth check should grill-me focus on?");
    assert_eq!(backend.slash_dispatches.lock().unwrap().len(), 0);

    if tokio::time::timeout(Duration::from_secs(2), gate_server)
        .await
        .is_err()
    {
        panic!("timed out waiting for gate server");
    }
    let reqs = captured.lock().await;
    assert_eq!(reqs.len(), 3);

    let p0 = gate_user_prompt_from_req(&reqs[0]);
    assert!(p0.contains("orchestrator_draft:\nupdate the nav endpoint"), "{p0}");
    assert!(!p0.contains("Auth private context"), "{p0}");
    assert!(!p0.contains("Dialogue:"), "{p0}");
    assert!(p0.contains("clarification_round: 0 / 2"), "{p0}");

    let p1 = gate_user_prompt_from_req(&reqs[1]);
    assert!(!p1.contains("Auth private context"), "Auth buffer must remain purged after needs_clarification: {p1}");
    assert!(!p1.contains("Dialogue:"), "still cross-agent since needs_clarification did not shift Focus: {p1}");
    assert!(p1.contains("orchestrator_draft:\nupdate /api/nav"), "{p1}");

    let p2 = gate_user_prompt_from_req(&reqs[2]);
    assert!(p2.contains("orchestrator_draft:\nreview auth"), "{p2}");
    assert!(!p2.contains("Nav private chatter"), "{p2}");
    assert!(!p2.contains("Dialogue:"), "{p2}");
    assert!(p2.contains("clarification_round: 0 / 2"), "{p2}");

    handle.shutdown().await;
}

#[tokio::test]
async fn manual_question_advance_and_answer_refresh_orchestrator_instructions() {
    use hypersession_core::{AgentEvent, PendingQuestion, QuestionItem, QuestionOption};
    use hypersession_terminal::ScreenQuestionState;

    let (runtime, store, backend, _model, state, handle) =
        setup_dispatch_harness("http://127.0.0.1:9".into(), Some("sk-manual-q"));

    let old_ts = (chrono::Utc::now() - chrono::Duration::seconds(10)).to_rfc3339();
    let mut agent = sample_agent("w-mq", "Alpha", AgentStatus::NeedsInput);
    agent.cli = AgentCli::Agy;
    agent.pid = 4444;
    agent.pending_question = Some(PendingQuestion {
        request_id: "req-h".into(),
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
        created_at: old_ts,
    });
    store.upsert_agent(&agent).unwrap();
    store.set_focus(Some("w-mq")).unwrap();

    wait_for("initial connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    // 1. User manually advances to Q2 in terminal -> reconcile_agents triggers update_session with Q2 active.
    backend
        .screen_question_states
        .lock()
        .unwrap()
        .insert("w-mq".into(), ScreenQuestionState::ShowingItem(1));
    runtime.reconcile_agents().await.unwrap();

    wait_for("update_session reflects Q2 active", || {
        state
            .lock()
            .unwrap()
            .update_calls
            .iter()
            .any(|cfg| cfg.instructions.contains("Q2/2 [active]: Enable cache?"))
    })
    .await;

    // 2. User manually answers Q2 -> QuestionAnswered triggers update_session with status=running & manual answer.
    runtime
        .process_agent_event(AgentEvent::QuestionAnswered {
            cli: AgentCli::Agy,
            pid: 4444,
            answer: Some("A1: Postgres A2: Yes".into()),
        })
        .await
        .unwrap();

    wait_for("update_session reflects manual answer and running status", || {
        state.lock().unwrap().update_calls.iter().any(|cfg| {
            cfg.instructions.contains("status=running")
                && cfg
                    .instructions
                    .contains("User answered manually (A1: Postgres A2: Yes); Agent resumed.")
        })
    })
    .await;

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_model_error_clears_active_response_and_preserves_error_voice_state() {
    let cfg = AppConfig::defaults(
        PathBuf::from("/tmp/err-state.db"),
        PathBuf::from("/tmp/err-state.sock"),
    );
    let store = Arc::new(Store::open_in_memory().unwrap());
    let backend = Arc::new(hypersession_terminal::test_support::FakeAgentBackend::default());
    let runtime = Arc::new(DaemonRuntime::with_backend(&cfg, store, backend));
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let (model, state) =
        FakeRealtimeModel::new(VoiceProvider::Elevenlabs, SessionUpdateSupport::InPlace);

    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        make_models(model.clone()),
        Arc::new(UltraBriefBilingualProfile),
        HarnessConfig {
            initial_provider: VoiceProvider::Elevenlabs,
            idle_sleep_ms: 150,
            idle_check_interval: Duration::from_millis(25),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let mut events = harness.subscribe_events();
    let handle = harness.spawn_with_audio(None, false);

    wait_for("initial connect", || {
        state.lock().unwrap().connect_calls.len() == 1
    })
    .await;

    // Simulate an active assistant response + audio playback that fails mid-turn.
    model.emit(ModelEvent::AssistantResponseStarted);
    model.emit(ModelEvent::AssistantAudioBufferStarted);
    wait_for("speaking state", || {
        runtime.status().voice_state == VoiceState::Speaking
    })
    .await;

    model.emit(ModelEvent::Error {
        message: "response failed: [server_error/rate_limit_exceeded] Too many requests".into(),
    });
    wait_for("error voice state preserved", || {
        runtime.status().voice_state == VoiceState::Error
    })
    .await;
    assert_eq!(runtime.status().voice_state, VoiceState::Error);

    // Because ModelEvent::Error cleared assistant_responding and output_audio_playing,
    // idle sleep must NOT deadlock and should fire within the idle_sleep_ms window.
    let slept = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(HarnessEvent::Slept { provider }) = events.recv().await
                && provider == VoiceProvider::Elevenlabs
            {
                return true;
            }
        }
    })
    .await
    .expect("harness deadlocked instead of idling after ModelEvent::Error");
    assert!(slept);

    handle.shutdown().await;
}
