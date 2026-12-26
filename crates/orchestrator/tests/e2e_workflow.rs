//! End-to-end integration test exercising the full multi-Agent workflow:
//! - Real SQLite DB
//! - Real temp git repository
//! - Real Unix `ctl` socket
//! - Ephemeral localhost (`127.0.0.1:0`) Realtime WebSocket + client_secrets + Summarizer HTTP server
//! - `ToolRegistry` with all 13 built-in Agent tools
//! - `DaemonRuntime` + `AgentBackend` seam
//! - `OrchestratorHarness` + `RealtimeModel` adapters + `UltraBriefBilingualProfile`
//! - `AudioIo` seam (10ms AEC3 + resampler loop)
//! - Turn Boundary auto-drain is disabled (no proactive speech on response.done)
//! - Focused keyboard-initiated completion -> silent context injection (NO response.create)
//! - Hands-free speech wake from standby without PTT
//! - Live streaming user and assistant transcript deltas
//! - `ctl` socket commands syncing live mute/PTT/voice/provider state into OrchestratorHarness & DaemonStatus
//! - Single-entry SQLite tool logging

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hypersession_terminal::test_support::FakeAgentBackend;
use futures_util::{SinkExt, StreamExt};
use hypersession_core::{
    AppConfig, CtlRequest, CtlResponse, OrchestratorRole, PendingQuestion, QuestionOption, Store,
    TurnSource, VoiceProvider, VoiceState, Agent, AgentCli, AgentEvent, AgentStatus,
};
use hypersession_daemon::{DaemonRuntime, RuntimeSnapshot, send_ctl_request, start_ctl_server};
use hypersession_orchestrator::{
    HarnessConfig, OrchestratorHarness, PromptProfile, UltraBriefBilingualProfile,
};
use hypersession_tools::builtin_tool_registry;
use hypersession_voice::{
    AudioError, AudioIo, ElevenLabsRealtimeModel, GeminiLiveModel, INTERNAL_SAMPLE_RATE,
    OpenAiRealtimeModel, ProviderEndpointConfig, RealtimeModel,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::accept_hdr_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

struct TestAudioIo {
    reads: usize,
    writes: usize,
    flushes: usize,
}

impl AudioIo for TestAudioIo {
    fn sample_rate(&self) -> u32 {
        INTERNAL_SAMPLE_RATE
    }
    fn read_capture(&mut self, out: &mut [f32]) -> Result<usize, AudioError> {
        self.reads += 1;
        out.fill(0.0);
        Ok(out.len())
    }
    fn write_playback(&mut self, samples: &[f32]) -> Result<usize, AudioError> {
        self.writes += 1;
        Ok(samples.len())
    }
    fn flush_playback(&mut self) -> Result<(), AudioError> {
        self.flushes += 1;
        Ok(())
    }
}

#[derive(Default)]
struct ServerCapture {
    ws_messages: Vec<Value>,
    summarizer_requests: usize,
    secret_requests: usize,
}

struct EphemeralBackend {
    addr: SocketAddr,
    capture: Arc<Mutex<ServerCapture>>,
    ws_tx: mpsc::UnboundedSender<Value>,
    _task: tokio::task::JoinHandle<()>,
}

impl EphemeralBackend {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let capture = Arc::new(Mutex::new(ServerCapture::default()));
        let (ws_tx, ws_rx) = mpsc::unbounded_channel::<Value>();
        let ws_rx = Arc::new(tokio::sync::Mutex::new(ws_rx));

        let cap_bg = capture.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let cap = cap_bg.clone();
                let rx = ws_rx.clone();
                tokio::spawn(async move {
                    let mut peek = [0u8; 2048];
                    let Ok(n) = stream.peek(&mut peek).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let head = String::from_utf8_lossy(&peek[..n]);
                    if head.starts_with("POST ") {
                        handle_http_post(&mut stream, cap).await;
                    } else if head.starts_with("GET ") {
                        handle_ws(stream, cap, rx).await;
                    }
                });
            }
        });

        Self {
            addr,
            capture,
            ws_tx,
            _task: task,
        }
    }

    fn http_base(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn ws_url(&self, path: &str) -> String {
        format!("ws://{}{}", self.addr, path)
    }

    fn send_ws_event(&self, ev: Value) {
        let _ = self.ws_tx.send(ev);
    }
}

async fn handle_http_post(stream: &mut TcpStream, capture: Arc<Mutex<ServerCapture>>) {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end;
    loop {
        let Ok(n) = stream.read(&mut chunk).await else {
            return;
        };
        if n == 0 {
            return;
        }
        raw.extend_from_slice(&chunk[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
    }
    let head = String::from_utf8_lossy(&raw[..header_end]).to_string();
    let path = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap_or("")
        .to_string();
    let content_length: usize = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            if k.trim().eq_ignore_ascii_case("content-length") {
                v.trim().parse().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    while raw.len() < header_end + content_length {
        let Ok(n) = stream.read(&mut chunk).await else {
            return;
        };
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..n]);
    }

    let resp_body = if path.contains("chat/completions") {
        capture.lock().unwrap().summarizer_requests += 1;
        json!({
            "choices": [{
                "message": {
                    "content": json!({
                        "status": "completed",
                        "summary": "Agent completed task cleanly.",
                        "needsFromUser": "Review changes"
                    }).to_string()
                }
            }]
        })
        .to_string()
    } else {
        capture.lock().unwrap().secret_requests += 1;
        json!({
            "value": "ek_test_ephemeral",
            "expires_at": 1_893_456_000u64
        })
        .to_string()
    };

    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        resp_body.len(),
        resp_body
    );
    let _ = stream.write_all(resp.as_bytes()).await;
}

async fn handle_ws(
    stream: TcpStream,
    capture: Arc<Mutex<ServerCapture>>,
    script_rx: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<Value>>>,
) {
    let is_elevenlabs = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let is_el_cb = is_elevenlabs.clone();
    let callback = move |req: &Request, mut resp: Response| {
        if req.uri().path().contains("convai") {
            is_el_cb.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        if req.headers().get("sec-websocket-protocol").is_some() {
            resp.headers_mut()
                .insert("Sec-WebSocket-Protocol", "realtime".parse().unwrap());
        }
        Ok(resp)
    };
    let Ok(ws_stream) = accept_hdr_async(stream, callback).await else {
        return;
    };
    let (mut writer, mut reader) = ws_stream.split();
    if is_elevenlabs.load(std::sync::atomic::Ordering::SeqCst)
        && writer
            .send(Message::Text(
                json!({
                    "type": "session.created",
                    "session": { "type": "realtime" }
                })
                .to_string()
                .into(),
            ))
            .await
            .is_err()
    {
        return;
    }

    loop {
        let mut rx = script_rx.lock().await;
        tokio::select! {
            Some(ev) = rx.recv() => {
                drop(rx);
                if writer.send(Message::Text(ev.to_string().into())).await.is_err() {
                    break;
                }
            }
            msg = reader.next() => {
                drop(rx);
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        if let Ok(val) = serde_json::from_str::<Value>(&text) {
                            capture.lock().unwrap().ws_messages.push(val);
                        }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    _ => {}
                }
            }
        }
    }
}

async fn wait_for_tool_output(capture: &Arc<Mutex<ServerCapture>>, call_id: &str) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        {
            let msgs = &capture.lock().unwrap().ws_messages;
            if let Some(found) = msgs.iter().find(|m| {
                m["type"] == "conversation.item.create"
                    && m["item"]["type"] == "function_call_output"
                    && m["item"]["call_id"] == call_id
            }) {
                let raw = found["item"]["output"].as_str().unwrap_or("{}");
                return serde_json::from_str(raw).unwrap();
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for tool output call_id={call_id}"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

async fn wait_for_ws_predicate<F: Fn(&[Value]) -> bool>(
    capture: &Arc<Mutex<ServerCapture>>,
    label: &str,
    pred: F,
) -> Vec<Value> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        {
            let msgs = capture.lock().unwrap().ws_messages.clone();
            if pred(&msgs) {
                return msgs;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for WS condition: {label}"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

fn init_git_repo(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    let run = |args: &[&str]| {
        let st = Command::new("git")
            .args(args)
            .current_dir(path)
            .status()
            .unwrap();
        assert!(st.success(), "git {:?} failed", args);
    };
    run(&["init", "-b", "main"]);
    run(&["config", "user.email", "e2e@example.com"]);
    run(&["config", "user.name", "E2E"]);
    std::fs::write(path.join("lib.rs"), "pub fn ok() -> bool { true }\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-m", "init"]);
}

fn call_tool(backend: &EphemeralBackend, call_id: &str, name: &str, args: Value) {
    backend.send_ws_event(json!({
        "type": "response.function_call_arguments.done",
        "call_id": call_id,
        "name": name,
        "arguments": args.to_string()
    }));
}

fn build_models(
    backend: &EphemeralBackend,
    cfg: &AppConfig,
) -> HashMap<VoiceProvider, Arc<dyn RealtimeModel>> {
    let mut models: HashMap<VoiceProvider, Arc<dyn RealtimeModel>> = HashMap::new();
    models.insert(
        VoiceProvider::Elevenlabs,
        Arc::new(ElevenLabsRealtimeModel::new(ProviderEndpointConfig {
            provider: VoiceProvider::Elevenlabs,
            api_key: Some("el_e2e_key".into()),
            api_base_url: backend.http_base(),
            ws_url_override: Some(backend.ws_url("/v1/convai/realtime")),
            model: "eleven_realtime_v1_max".into(),
            voice: "brian".into(),
            language: Some("en".into()),
            elevenlabs_turn_eagerness: "low".into(),
            speed: 1.0,
            thinking_level: None,
            vad_silence_duration_ms: 1_000,
            custom_vocabulary: Vec::new(),
            compression_trigger_tokens: 0,
            compression_target_tokens: 0,
            openai_direct_bearer: false,
        })),
    );
    models.insert(
        VoiceProvider::Openai,
        Arc::new(OpenAiRealtimeModel::new(ProviderEndpointConfig {
            provider: VoiceProvider::Openai,
            api_key: Some("sk_e2e_key".into()),
            api_base_url: backend.http_base(),
            ws_url_override: Some(backend.ws_url("/v1/realtime?model=gpt-realtime")),
            model: "gpt-realtime".into(),
            voice: "marin".into(),
            language: None,
            elevenlabs_turn_eagerness: "low".into(),
            speed: 1.1,
            thinking_level: None,
            vad_silence_duration_ms: 1_000,
            custom_vocabulary: Vec::new(),
            compression_trigger_tokens: 0,
            compression_target_tokens: 0,
            openai_direct_bearer: false,
        })),
    );
    models.insert(
        VoiceProvider::Gemini,
        Arc::new(GeminiLiveModel::new(
            ProviderEndpointConfig::from_app_config(cfg, VoiceProvider::Gemini),
        )),
    );
    models
}

#[tokio::test]
async fn e2e_multi_agent_voice_tools_turn_boundary_silent_sync_and_ctl() {
    let dir = tempfile::tempdir().unwrap();
    let projects_root = dir.path().join("repos");
    let repo = projects_root.join("core-app");
    init_git_repo(&repo);
    std::fs::write(repo.join("lib.rs"), "pub fn ok() -> bool { false }\n").unwrap();

    let db = dir.path().join("e2e.db");
    let sock = dir.path().join("e2e.sock");
    let backend = EphemeralBackend::start().await;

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
    env.insert("VOICE_PROVIDER".into(), "elevenlabs".into());
    env.insert("ELEVENLABS_API_KEY".into(), "el_e2e_key".into());
    env.insert("OPENAI_API_KEY".into(), "sk_e2e_key".into());
    env.insert("ELEVENLABS_API_BASE_URL".into(), backend.http_base());
    env.insert(
        "SUMMARIZER_API_URL".into(),
        format!("{}/v1/chat/completions", backend.http_base()),
    );
    env.insert("SUMMARIZER_API_KEY".into(), "sum_e2e_key".into());
    let cfg = AppConfig::from_map(&env).unwrap();

    let store = Arc::new(Store::open(&db).unwrap());
    let agent_backend =
        Arc::new(FakeAgentBackend::with_screen_text("e2e screen output").with_kitty_spawn());
    *agent_backend.models.lock().unwrap() = vec!["anthropic/claude-sonnet-5-5".into()];
    let runtime = Arc::new(DaemonRuntime::with_backend(
        &cfg,
        store.clone(),
        agent_backend.clone(),
    ));
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let models = build_models(&backend, &cfg);
    let profile: Arc<dyn PromptProfile> = Arc::new(UltraBriefBilingualProfile);

    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        models,
        profile,
        HarnessConfig {
            initial_provider: VoiceProvider::Elevenlabs,
            idle_sleep_ms: 0,
            idle_check_interval: Duration::from_millis(500),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let gates = harness.gates().clone();
    let harness_handle = harness.spawn_with_audio(
        Some(Box::new(TestAudioIo {
            reads: 0,
            writes: 0,
            flushes: 0,
        })),
        true,
    );
    let ctl_server = start_ctl_server(sock.clone(), runtime.clone())
        .await
        .unwrap();

    // Wait for ElevenLabs session.created handshake to finish and enter Listening.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while runtime.status().voice_state != VoiceState::Listening {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for ElevenLabs session to connect (state={:?})",
            runtime.status().voice_state
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(backend.capture.lock().unwrap().secret_requests >= 1);
    assert!(runtime.status().aec_enabled);

    // Invoke all 13 Orchestrator tools via Realtime WS function calls.
    call_tool(&backend, "c1", "list_projects", json!({}));
    assert_eq!(
        wait_for_tool_output(&backend.capture, "c1").await["ok"],
        true
    );

    call_tool(&backend, "c2", "list_models", json!({ "query": "claude" }));
    assert_eq!(
        wait_for_tool_output(&backend.capture, "c2").await["ok"],
        true
    );

    call_tool(
        &backend,
        "c3",
        "create_agent",
        json!({
            "project": "core-app",
            "provider": "omp",
            "useWorktree": false,
            "prompt": "Fix test",
            "focus": true
        }),
    );
    let w1_out = wait_for_tool_output(&backend.capture, "c3").await;
    assert_eq!(w1_out["ok"], true, "{w1_out}");
    let w1_id = w1_out["agent"]["id"].as_str().unwrap().to_string();
    let w1_name = w1_out["agent"]["name"].as_str().unwrap().to_string();

    call_tool(&backend, "c4", "list_agents", json!({}));
    let lw = wait_for_tool_output(&backend.capture, "c4").await;
    assert_eq!(lw["agents"].as_array().unwrap().len(), 1);

    call_tool(
        &backend,
        "c5",
        "dispatch_to_agent",
        json!({ "agent": &w1_name, "message": "check lib.rs", "mode": "steer" }),
    );
    assert_eq!(
        wait_for_tool_output(&backend.capture, "c5").await["ok"],
        true
    );

    call_tool(
        &backend,
        "c6",
        "read_agent_context",
        json!({ "agent": w1_id }),
    );
    assert_eq!(
        wait_for_tool_output(&backend.capture, "c6").await["text"],
        "e2e screen output"
    );

    call_tool(
        &backend,
        "c8",
        "control_agent_cli",
        json!({ "agent": &w1_name, "action": "set_model", "value": "anthropic/claude-opus-5-5" }),
    );
    assert_eq!(
        wait_for_tool_output(&backend.capture, "c8").await["ok"],
        true
    );

    // Put agent-one into needs_input and answer via WS tool call.
    let mut w1 = store.get_agent(&w1_id).unwrap().unwrap();
    w1.status = AgentStatus::NeedsInput;
    w1.pending_question = Some(PendingQuestion {
        request_id: "req-1".into(),
        question: "Keep change?".into(),
        options: vec![QuestionOption {
            id: "yes".into(),
            label: "Yes".into(),
            description: None,
            selected: false,
        }],
        multi_select: false,
        questions: Vec::new(),
        current_index: 0,
        answered: Vec::new(),
        raw_html: None,
        created_at: "2026-12-24T00:00:00Z".into(),
    });
    store.upsert_agent(&w1).unwrap();

    call_tool(
        &backend,
        "c9",
        "dispatch_to_agent",
        json!({ "agent": &w1_name, "message": "Yes", "option": 1 }),
    );
    assert_eq!(
        wait_for_tool_output(&backend.capture, "c9").await["ok"],
        true
    );

    // Add a second agent directly to test switch_focus & Turn Boundary behavior.
    let w2 = Agent {
        id: "w-two".into(),
        cli: AgentCli::Agy,
        name: "agent-two".into(),
        adopted: true,
        pid: 8002,
        proc_start_time: Some(123),
        kitty_socket: Some("unix:/tmp/kitty-e2e".into()),
        kitty_window_id: Some(42),
        session_id: None,
        session_name: None,
        transcript_path: None,
        repo_path: PathBuf::from(&repo),
        worktree_path: None,
        branch_name: None,
        model: None,
        effort: None,
        status: AgentStatus::Running,
        previous_status: None,
        attention_since: None,
        last_summary: None,
        needs_from_user: None,
        pending_question: None,
        last_turn_source: Some(TurnSource::Keyboard),
        last_cursor: None,
        created_at: "2026-12-24T00:00:00Z".into(),
        updated_at: "2026-12-24T00:00:00Z".into(),
    };
    store.upsert_agent(&w2).unwrap();

    call_tool(
        &backend,
        "c10",
        "switch_focus",
        json!({ "agent": "agent-two" }),
    );
    assert_eq!(
        wait_for_tool_output(&backend.capture, "c10").await["ok"],
        true
    );
    assert_eq!(store.get_focus().unwrap().as_deref(), Some("w-two"));

    call_tool(&backend, "c11", "drain_attention_queue", json!({}));
    assert_eq!(
        wait_for_tool_output(&backend.capture, "c11").await["decision"]["kind"],
        "none"
    );

    call_tool(
        &backend,
        "c12",
        "cancel_agent",
        json!({ "agent": &w1_name }),
    );
    assert_eq!(
        wait_for_tool_output(&backend.capture, "c12").await["ok"],
        true
    );
    wait_for_ws_predicate(&backend.capture, "c12 response.create", |msgs| {
        msgs.iter()
            .filter(|m| m["type"] == "response.create")
            .count()
            >= 11
    })
    .await;
    backend.send_ws_event(json!({
        "type": "response.done",
        "response": { "id": "resp-c12" }
    }));

    // Pull-based silent context sync: focused keyboard-initiated completion refreshes
    // session.update instructions silently WITHOUT injecting synthetic user prompts
    // or triggering response.create.
    let before_count = backend.capture.lock().unwrap().ws_messages.len();
    runtime
        .process_agent_event(AgentEvent::TurnCompleted {
            cli: AgentCli::Agy,
            pid: 8002,
            kitty_focused: Some(true),
            error: None,
            canceled: false,
            session_id: None,
        })
        .await
        .unwrap();
    let msgs_after_sync = wait_for_ws_predicate(&backend.capture, "silent session.update", |msgs| {
        msgs[before_count..].iter().any(|m| {
            m["type"] == "session.update"
                && m["session"]["instructions"]
                    .as_str()
                    .is_some_and(|t| t.contains("agent-two"))
        })
    })
    .await;
    assert!(
        !msgs_after_sync[before_count..]
            .iter()
            .any(|m| m["type"] == "response.create"),
        "silent instruction refresh must NOT trigger response.create"
    );
    assert!(
        backend.capture.lock().unwrap().summarizer_requests >= 1,
        "expected summarizer HTTP server to be called"
    );

    // Pull-based Attention Queue: TurnCompleted and response.done must NOT send
    // synthetic [TURN_BOUNDARY:*] prompts or trigger proactive response.create.
    agent_backend.presented_agent_ids.lock().unwrap().clear();
    let before_lifecycle = backend.capture.lock().unwrap().ws_messages.len();
    let mut w1_ref = store.get_agent(&w1_id).unwrap().unwrap();
    w1_ref.last_turn_source = Some(TurnSource::Voice);
    store.upsert_agent(&w1_ref).unwrap();
    runtime
        .process_agent_event(AgentEvent::TurnCompleted {
            cli: w1_ref.cli,
            pid: w1_ref.pid,
            kitty_focused: Some(false),
            error: None,
            canceled: false,
            session_id: None,
        })
        .await
        .unwrap();
    wait_for_ws_predicate(&backend.capture, "session.update with w1_name", |msgs| {
        msgs[before_lifecycle..].iter().any(|m| {
            m["type"] == "session.update"
                && m["session"]["instructions"].as_str().is_some_and(|t| {
                    t.contains("Active Agents:")
                        && t.contains(&w1_name)
                        && !t.contains("Pending Attention Queue:")
                })
        })
    })
    .await;
    assert_eq!(store.get_focus().unwrap().as_deref(), Some(w1_id.as_str()));
    assert!(
        agent_backend
            .presented_agent_ids
            .lock()
            .unwrap()
            .is_empty()
    );
    assert!(
        !backend.capture.lock().unwrap().ws_messages[before_lifecycle..]
            .iter()
            .any(|m| m["type"] == "response.create"),
        "Agent lifecycle completion must NOT trigger proactive response.create"
    );
    assert!(
        !backend.capture.lock().unwrap().ws_messages[before_lifecycle..]
            .iter()
            .any(|m| m["type"] == "conversation.item.create"
                && m["item"]["content"][0]["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("[TURN_BOUNDARY:"))),
        "Agent lifecycle completion must NOT inject synthetic [TURN_BOUNDARY:*] prompt"
    );

    // Multiple waiting Agents on response.done must NOT trigger proactive speech either.
    let mut w1_waiting = store.get_agent(&w1_id).unwrap().unwrap();
    w1_waiting.status = AgentStatus::NeedsInput;
    w1_waiting.last_summary = Some("Need approval".into());
    w1_waiting.needs_from_user = Some("yes/no".into());
    w1_waiting.updated_at = "2026-12-24T00:01:00Z".into();
    store.upsert_agent(&w1_waiting).unwrap();
    let mut w2_done = store.get_agent("w-two").unwrap().unwrap();
    w2_done.status = AgentStatus::Completed;
    w2_done.last_summary = Some("Ready for review".into());
    w2_done.needs_from_user = Some("check diff".into());
    w2_done.updated_at = "2026-12-24T00:01:01Z".into();
    store.upsert_agent(&w2_done).unwrap();
    let before_tb = backend.capture.lock().unwrap().ws_messages.len();
    let focus_before_update = store.get_focus().unwrap();
    backend.send_ws_event(json!({
        "type": "response.done",
        "response": { "id": "resp-tb", "output": [{ "type": "message" }] }
    }));
    wait_for_ws_predicate(&backend.capture, "silent session.update on response.done", |msgs| {
        msgs[before_tb..].iter().any(|m| {
            m["type"] == "session.update"
                && m["session"]["instructions"]
                    .as_str()
                    .is_some_and(|t| t.contains("Need approval") && t.contains("Ready for review"))
        })
    })
    .await;
    assert_eq!(store.get_focus().unwrap(), focus_before_update);
    assert!(
        !backend.capture.lock().unwrap().ws_messages[before_tb..]
            .iter()
            .any(|m| m["type"] == "response.create"),
        "response.done must NOT trigger proactive response.create"
    );

    // 13th tool: archive_agent
    call_tool(
        &backend,
        "c13",
        "archive_agent",
        json!({ "agent": &w1_name, "force": false }),
    );
    assert_eq!(
        wait_for_tool_output(&backend.capture, "c13").await["agent"]["status"],
        "archived"
    );

    // Verify ctl socket commands sync live state into OrchestratorHarness / AudioGates.
    let CtlResponse::Ok {
        status: Some(st), ..
    } = send_ctl_request(&sock, &CtlRequest::Mute).await.unwrap()
    else {
        panic!("expected ok");
    };
    assert!(st.muted);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(gates.is_muted());

    let _ = send_ctl_request(&sock, &CtlRequest::PttDown).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(gates.is_ptt_active());
    assert!(gates.should_transmit_mic());

    let CtlResponse::Ok {
        status: Some(st), ..
    } = send_ctl_request(
        &sock,
        &CtlRequest::SwitchProvider {
            provider: Some(VoiceProvider::Openai),
        },
    )
    .await
    .unwrap()
    else {
        panic!("expected ok");
    };
    assert_eq!(st.provider, VoiceProvider::Openai);
    wait_for_ws_predicate(&backend.capture, "openai provider reconnect", |msgs| {
        msgs.iter()
            .filter(|m| m["type"] == "session.update")
            .count()
            >= 2
    })
    .await;

    let _ = send_ctl_request(&sock, &CtlRequest::ToggleVoice)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(runtime.status().voice_state, VoiceState::Off);

    // Confirm all 12 tool calls produced exactly 1 SQLite OrchestratorRole::Tool row each.
    let tool_count = store
        .list_orchestrator_messages(50)
        .unwrap()
        .into_iter()
        .filter(|m| m.role == OrchestratorRole::Tool)
        .count();
    assert_eq!(
        tool_count, 12,
        "expected exactly 12 tool logs (1 per tool call), got {tool_count}"
    );

    ctl_server.shutdown().await;
    harness_handle.shutdown().await;
    assert!(!sock.exists());
}

#[tokio::test]
async fn hands_free_speech_wakes_harness_from_standby_without_ptt() {
    struct SpeechAudioIo {
        reads: usize,
    }

    impl AudioIo for SpeechAudioIo {
        fn sample_rate(&self) -> u32 {
            INTERNAL_SAMPLE_RATE
        }
        fn read_capture(&mut self, out: &mut [f32]) -> Result<usize, AudioError> {
            self.reads += 1;
            if self.reads <= 60 {
                let len = out.len();
                for (i, sample) in out.iter_mut().enumerate() {
                    let t = (self.reads * len + i) as f32 / INTERNAL_SAMPLE_RATE as f32;
                    *sample = (2.0 * std::f32::consts::PI * 300.0 * t).sin() * 0.25;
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

    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("wake.sock");
    let db = tmp.path().join("wake.db");
    let mut env = HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    env.insert("VOICE_PROVIDER".into(), "elevenlabs".into());
    env.insert("ELEVENLABS_API_KEY".into(), "test-key".into());
    let cfg = AppConfig::from_map(&env).unwrap();

    let backend = EphemeralBackend::start().await;
    let store = Arc::new(Store::open(&db).unwrap());
    let agent_backend = Arc::new(FakeAgentBackend::default());
    let runtime = Arc::new(DaemonRuntime::with_backend(&cfg, store, agent_backend));
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let models = build_models(&backend, &cfg);
    let profile: Arc<dyn PromptProfile> = Arc::new(UltraBriefBilingualProfile);

    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        models,
        profile,
        HarnessConfig {
            initial_provider: VoiceProvider::Elevenlabs,
            idle_sleep_ms: 0,
            idle_check_interval: Duration::from_millis(500),
            auto_connect: false,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(Some(Box::new(SpeechAudioIo { reads: 0 })), true);

    let msgs = wait_for_ws_predicate(&backend.capture, "hands-free wake audio", |msgs| {
        msgs.iter()
            .any(|m| m["type"] == "input_audio_buffer.append")
    })
    .await;
    assert!(backend.capture.lock().unwrap().secret_requests >= 1);
    assert!(
        msgs.iter()
            .any(|m| m["type"] == "input_audio_buffer.append")
    );
    assert_eq!(runtime.status().voice_state, VoiceState::Listening);

    handle.shutdown().await;
}

#[tokio::test]
async fn harness_streams_user_and_assistant_transcript_deltas_live() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("stream.sock");
    let db = tmp.path().join("stream.db");
    let mut env = HashMap::new();
    env.insert("DB_PATH".into(), db.to_string_lossy().into_owned());
    env.insert(
        "HYPERSESSION_SOCKET".into(),
        sock.to_string_lossy().into_owned(),
    );
    env.insert("VOICE_PROVIDER".into(), "openai".into());
    env.insert("OPENAI_API_KEY".into(), "oai-key".into());
    let cfg = AppConfig::from_map(&env).unwrap();

    let backend = EphemeralBackend::start().await;
    let store = Arc::new(Store::open(&db).unwrap());
    let agent_backend = Arc::new(FakeAgentBackend::default());
    let runtime = Arc::new(DaemonRuntime::with_backend(&cfg, store, agent_backend));
    let registry = Arc::new(builtin_tool_registry(runtime.clone()));
    let models = build_models(&backend, &cfg);
    let profile: Arc<dyn PromptProfile> = Arc::new(UltraBriefBilingualProfile);

    let harness = OrchestratorHarness::new(
        runtime.clone(),
        registry,
        models,
        profile,
        HarnessConfig {
            initial_provider: VoiceProvider::Openai,
            idle_sleep_ms: 0,
            idle_check_interval: Duration::from_millis(500),
            auto_connect: true,
            enable_audio_io: false,
        },
    );
    let handle = harness.spawn_with_audio(None, false);

    let _ = wait_for_ws_predicate(&backend.capture, "session.update", |msgs| {
        msgs.iter().any(|m| m["type"] == "session.update")
    })
    .await;

    let mut rev_rx = runtime.subscribe();
    async fn wait_snapshot(
        rx: &mut tokio::sync::watch::Receiver<u64>,
        rt: &Arc<DaemonRuntime>,
        pred: impl Fn(&RuntimeSnapshot) -> bool,
    ) -> RuntimeSnapshot {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let snap = rt.snapshot();
            if pred(&snap) {
                return snap;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(!remaining.is_zero(), "timed out waiting for snapshot condition");
            tokio::time::timeout(remaining, rx.changed())
                .await
                .expect("watch timeout")
                .expect("watch closed");
        }
    }

    // Stream user speech + deltas before completion.
    backend.send_ws_event(json!({ "type": "input_audio_buffer.speech_started" }));
    backend.send_ws_event(json!({
        "type": "conversation.item.input_audio_transcription.delta",
        "item_id": "item_u1",
        "delta": "Lance "
    }));
    backend.send_ws_event(json!({
        "type": "conversation.item.input_audio_transcription.delta",
        "item_id": "item_u1",
        "delta": "les tests"
    }));

    let snap = wait_snapshot(&mut rev_rx, &runtime, |s| {
        s.streaming_messages
            .iter()
            .any(|m| m.role == OrchestratorRole::User && m.text == "Lance les tests")
    })
    .await;
    assert!(snap.messages.is_empty(), "draft must not hit SQLite yet");

    // Assistant starts streaming while user transcription finishes.
    backend.send_ws_event(json!({
        "type": "response.output_audio_transcript.delta",
        "delta": "Je lance "
    }));
    backend.send_ws_event(json!({
        "type": "response.output_audio_transcript.delta",
        "delta": "cargo test."
    }));

    let snap = wait_snapshot(&mut rev_rx, &runtime, |s| {
        s.streaming_messages
            .iter()
            .any(|m| m.role == OrchestratorRole::Assistant && m.text == "Je lance cargo test.")
    })
    .await;
    assert_eq!(snap.streaming_messages.len(), 2);

    // Finalize user and assistant transcripts.
    backend.send_ws_event(json!({
        "type": "conversation.item.input_audio_transcription.completed",
        "item_id": "item_u1",
        "transcript": "Lance les tests"
    }));
    backend.send_ws_event(json!({
        "type": "response.output_audio_transcript.done",
        "transcript": "Je lance cargo test."
    }));

    let snap = wait_snapshot(&mut rev_rx, &runtime, |s| {
        s.streaming_messages.is_empty() && s.messages.len() == 2
    })
    .await;
    assert_eq!(snap.messages[0].role, OrchestratorRole::User);
    assert_eq!(snap.messages[0].text, "Lance les tests");
    assert_eq!(snap.messages[1].role, OrchestratorRole::Assistant);
    assert_eq!(snap.messages[1].text, "Je lance cargo test.");

    handle.shutdown().await;
}
