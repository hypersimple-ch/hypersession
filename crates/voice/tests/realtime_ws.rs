use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use futures_util::{SinkExt, StreamExt};
use hypersession_core::{
    AppConfig, OrchestratorMessage, OrchestratorRole, Store, VoiceProvider, VoiceState,
};
use hypersession_voice::{
    PlaybackRingBuffer, ProviderEndpointConfig, RealtimeEvent, RealtimeVoiceEngine, WakeReason,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::accept_hdr_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

#[derive(Debug, Default)]
struct CapturedServerState {
    secret_requests: Vec<CapturedHttpRequest>,
    ws_connections: Vec<CapturedWsConnection>,
    ws_client_messages: Vec<Value>,
}

#[derive(Debug, Clone)]
struct CapturedHttpRequest {
    path: String,
    headers: Vec<(String, String)>,
    body: Value,
}

#[derive(Debug, Clone)]
struct CapturedWsConnection {
    path: String,
    query: Option<String>,
    auth_header: Option<String>,
    subprotocol_header: Option<String>,
}

struct TestRealtimeServer {
    addr: SocketAddr,
    state: Arc<Mutex<CapturedServerState>>,
    script_tx: mpsc::UnboundedSender<Value>,
    _handle: tokio::task::JoinHandle<()>,
}

impl TestRealtimeServer {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(CapturedServerState::default()));
        let (script_tx, script_rx) = mpsc::unbounded_channel::<Value>();
        let script_rx = Arc::new(tokio::sync::Mutex::new(script_rx));

        let state_bg = Arc::clone(&state);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let state_conn = Arc::clone(&state_bg);
                let script_rx_conn = Arc::clone(&script_rx);
                tokio::spawn(async move {
                    let mut peek = [0u8; 4096];
                    let Ok(n) = stream.peek(&mut peek).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let preview = String::from_utf8_lossy(&peek[..n]);
                    if preview.starts_with("POST ") {
                        handle_http_post(&mut stream, state_conn).await;
                    } else if preview.starts_with("GET ") {
                        handle_ws(stream, state_conn, script_rx_conn).await;
                    }
                });
            }
        });

        Self {
            addr,
            state,
            script_tx,
            _handle: handle,
        }
    }

    fn http_base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn ws_url(&self, path: &str) -> String {
        format!("ws://{}{}", self.addr, path)
    }

    fn push_server_event(&self, event: Value) {
        let _ = self.script_tx.send(event);
    }
}

async fn handle_http_post(stream: &mut TcpStream, state: Arc<Mutex<CapturedServerState>>) {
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
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let path = request_line.split_whitespace().nth(1).unwrap_or("").to_string();
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "content-length" {
                content_length = val.parse().unwrap_or(0);
            }
            headers.push((key, val));
        }
    }

    while raw.len() < header_end + content_length {
        let Ok(n) = stream.read(&mut chunk).await else {
            return;
        };
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..n]);
    }

    let body_bytes = &raw[header_end..(header_end + content_length).min(raw.len())];
    let body: Value = serde_json::from_slice(body_bytes).unwrap_or(json!({}));

    let secret_value = if path.contains("convai") {
        "ek_elevenlabs_test_secret"
    } else {
        "ek_openai_test_secret"
    };

    state.lock().unwrap().secret_requests.push(CapturedHttpRequest {
        path,
        headers,
        body,
    });

    let resp_body = json!({
        "value": secret_value,
        "expires_at": 1_893_456_000u64
    })
    .to_string();
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        resp_body.len(),
        resp_body
    );
    let _ = stream.write_all(resp.as_bytes()).await;
}

async fn handle_ws(
    stream: TcpStream,
    state: Arc<Mutex<CapturedServerState>>,
    script_rx: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<Value>>>,
) {
    let captured = Arc::clone(&state);
    let callback = move |req: &Request, mut response: Response| {
        let path = req.uri().path().to_string();
        let query = req.uri().query().map(str::to_string);
        let auth_header = req
            .headers()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let subprotocol_header = req
            .headers()
            .get("sec-websocket-protocol")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);

        // Echo "realtime" subprotocol if ElevenLabs requested it.
        if subprotocol_header.is_some() {
            response.headers_mut().insert(
                "Sec-WebSocket-Protocol",
                "realtime".parse().unwrap(),
            );
        }

        captured.lock().unwrap().ws_connections.push(CapturedWsConnection {
            path,
            query,
            auth_header,
            subprotocol_header,
        });
        Ok(response)
    };

    let Ok(ws_stream) = accept_hdr_async(stream, callback).await else {
        return;
    };
    let (mut writer, mut reader) = ws_stream.split();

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
                            state.lock().unwrap().ws_client_messages.push(val);
                        }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    _ => {}
                }
            }
        }
    }
}

fn make_provider_cfg(
    provider: VoiceProvider,
    base_url: String,
    ws_url: String,
    direct_bearer: bool,
) -> ProviderEndpointConfig {
    ProviderEndpointConfig {
        provider,
        api_key: Some(match provider {
            VoiceProvider::Elevenlabs => "el_test_key".into(),
            VoiceProvider::Openai => "sk_openai_test_key".into(),
            VoiceProvider::Gemini => "gm_test_key".into(),
        }),
        api_base_url: base_url,
        ws_url_override: Some(ws_url),
        model: match provider {
            VoiceProvider::Elevenlabs => "eleven_realtime_v1_max".into(),
            VoiceProvider::Openai => "gpt-realtime".into(),
            VoiceProvider::Gemini => "gemini-live-1".into(),
        },
        voice: match provider {
            VoiceProvider::Elevenlabs => "brian".into(),
            VoiceProvider::Openai => "marin".into(),
            VoiceProvider::Gemini => "Kore".into(),
        },
        language: Some("fr".into()),
        speed: 1.15,
        thinking_level: None,
        openai_direct_bearer: direct_bearer,
    }
}

async fn wait_for_client_messages(
    state: &Arc<Mutex<CapturedServerState>>,
    min_count: usize,
) -> Vec<Value> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let msgs = state.lock().unwrap().ws_client_messages.clone();
        if msgs.len() >= min_count {
            return msgs;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {min_count} WS client messages (got {})",
            msgs.len()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn realtime_secret_minting_tool_roundtrip_barge_in_turn_boundary_and_silent_context() {
    let server = TestRealtimeServer::start().await;
    let ring = Arc::new(PlaybackRingBuffer::new(48_000));
    let store = Arc::new(Store::open_in_memory().unwrap());

    let el_cfg = make_provider_cfg(
        VoiceProvider::Elevenlabs,
        server.http_base_url(),
        server.ws_url("/v1/convai/realtime"),
        false,
    );
    let oai_cfg = make_provider_cfg(
        VoiceProvider::Openai,
        server.http_base_url(),
        server.ws_url("/v1/realtime?model=gpt-realtime"),
        false,
    );
    let gemini_cfg = make_provider_cfg(
        VoiceProvider::Gemini,
        server.http_base_url(),
        server.ws_url("/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent"),
        false,
    );

    let mut engine =
        RealtimeVoiceEngine::new(VoiceProvider::Elevenlabs, el_cfg, oai_cfg, gemini_cfg, 50)
        .with_playback_ring(Arc::clone(&ring))
        .with_store(Arc::clone(&store));

    // 1. Connect via ElevenLabs: verify client secret minting + subprotocol auth + session.update.
    engine.connect(false).await.unwrap();
    assert!(engine.is_connected());
    assert_eq!(engine.state(), VoiceState::Listening);

    let msgs = wait_for_client_messages(&server.state, 1).await;
    assert_eq!(msgs[0]["type"], "session.update");
    assert_eq!(msgs[0]["session"]["tools"].as_array().unwrap().len(), 14);
    assert_eq!(msgs[0]["session"]["tools"][0]["response_timeout_secs"], 60);

    {
        let st = server.state.lock().unwrap();
        assert_eq!(st.secret_requests.len(), 1);
        assert_eq!(st.secret_requests[0].path, "/v1/convai/realtime/client_secrets");
        assert_eq!(
            st.secret_requests[0].body["session"]["tools"]
                .as_array()
                .unwrap()
                .len(),
            14
        );
        assert_eq!(
            st.secret_requests[0].body["session"]["tools"][0]["response_timeout_secs"],
            60
        );
        assert!(
            st.secret_requests[0]
                .headers
                .iter()
                .any(|(k, v)| k == "xi-api-key" && v == "el_test_key")
        );
        assert_eq!(st.ws_connections.len(), 1);
        assert_eq!(st.ws_connections[0].path, "/v1/convai/realtime");
        let sub = st.ws_connections[0]
            .subprotocol_header
            .as_deref()
            .unwrap();
        assert!(sub.contains("openai-insecure-api-key.ek_elevenlabs_test_secret"));
    }

    // 2. Stream mic audio PCM16 24kHz chunk.
    engine.send_audio_pcm16(&[1, 2, 3, 4]).await.unwrap();
    let msgs = wait_for_client_messages(&server.state, 2).await;
    assert_eq!(msgs[1]["type"], "input_audio_buffer.append");
    assert_eq!(msgs[1]["audio"], BASE64.encode([1, 2, 3, 4]));

    // 3. Silent context injection MUST send conversation.item.create WITHOUT response.create.
    engine.send_silent_context("Worker Auth completed tests.").await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let msgs = wait_for_client_messages(&server.state, 3).await;
    assert_eq!(msgs.len(), 3, "silent context must not send response.create");
    assert_eq!(msgs[2]["type"], "conversation.item.create");
    assert_eq!(msgs[2]["item"]["content"][0]["text"], "Worker Auth completed tests.");

    // 4. Barge-in: speech_started MUST flush playback ring buffer immediately.
    ring.push(&vec![0.5_f32; 2400]);
    assert_eq!(ring.len(), 2400);
    server.push_server_event(json!({ "type": "input_audio_buffer.speech_started" }));
    let events = engine.poll_once().await.unwrap().unwrap();
    assert_eq!(events, vec![RealtimeEvent::SpeechStarted]);
    assert!(ring.is_empty(), "barge-in must flush queued playback immediately");

    // 5. User & Assistant transcripts persist to SQLite.
    server.push_server_event(json!({
        "type": "conversation.item.input_audio_transcription.completed",
        "item_id": "item_u1",
        "transcript": "Quel est le statut d'Auth ?"
    }));
    let events = engine.poll_once().await.unwrap().unwrap();
    assert!(matches!(
        &events[0],
        RealtimeEvent::UserTranscriptCompleted { transcript, .. } if transcript == "Quel est le statut d'Auth ?"
    ));

    server.push_server_event(json!({
        "type": "response.output_audio.delta",
        "delta": BASE64.encode([10u8, 0, 20, 0])
    }));
    let events = engine.poll_once().await.unwrap().unwrap();
    assert!(matches!(
        &events[0],
        RealtimeEvent::AssistantAudioDelta { pcm16_24k } if pcm16_24k == &[10u8, 0, 20, 0]
    ));

    // 6. Tool call roundtrip + response.done WITH function_call must NOT emit TurnBoundary.
    server.push_server_event(json!({
        "type": "response.function_call_arguments.done",
        "call_id": "call_1",
        "name": "list_workers",
        "arguments": "{\"includeArchived\":false}"
    }));
    let events = engine.poll_once().await.unwrap().unwrap();
    assert_eq!(
        events,
        vec![RealtimeEvent::ToolCallRequested {
            call_id: "call_1".into(),
            name: "list_workers".into(),
            arguments: json!({ "includeArchived": false }),
        }]
    );

    server.push_server_event(json!({
        "type": "response.done",
        "response": { "id": "resp_tool", "output": [{ "type": "function_call" }] }
    }));
    let events = engine.poll_once().await.unwrap().unwrap();
    assert!(events.is_empty(), "response.done with function_call must NOT fire TurnBoundary");

    engine
        .send_tool_output("call_1", "list_workers", true, &json!({ "workers": [] }))
        .await
        .unwrap();
    let msgs = wait_for_client_messages(&server.state, 5).await;
    assert_eq!(msgs[3]["type"], "conversation.item.create");
    assert_eq!(msgs[3]["item"]["type"], "function_call_output");
    assert_eq!(msgs[3]["item"]["call_id"], "call_1");
    assert_eq!(msgs[4]["type"], "response.create");

    // 7. response.done WITHOUT function_call MUST fire TurnBoundary.
    server.push_server_event(json!({
        "type": "response.done",
        "response": { "id": "resp_final", "output": [{ "type": "message" }] }
    }));
    let events = engine.poll_once().await.unwrap().unwrap();
    assert_eq!(
        events,
        vec![RealtimeEvent::TurnBoundary {
            provider: VoiceProvider::Elevenlabs,
            response_id: Some("resp_final".into()),
        }]
    );

    // 8. Provider switching to OpenAI reconnects via OpenAI secret minting & Bearer auth.
    assert!(engine.switch_provider(VoiceProvider::Openai).await.unwrap());
    assert_eq!(engine.active_provider(), VoiceProvider::Openai);
    let msgs = wait_for_client_messages(&server.state, 6).await;
    assert_eq!(msgs[5]["type"], "session.update");
    assert!(
        msgs[5]["session"]["instructions"]
            .as_str()
            .unwrap()
            .contains("Session resumed from idle standby"),
        "provider switch reconnect should inject recent SQLite context"
    );
    assert!(
        msgs[5]["session"]["instructions"]
            .as_str()
            .unwrap()
            .contains("Quel est le statut d'Auth ?")
    );
    {
        let st = server.state.lock().unwrap();
        assert_eq!(st.secret_requests.len(), 2);
        assert_eq!(st.secret_requests[1].path, "/v1/realtime/client_secrets");
        let speed = st.secret_requests[1].body["session"]["audio"]["output"]["speed"]
            .as_f64()
            .unwrap();
        assert!((speed - 1.15).abs() < 1e-4, "unexpected speed: {speed}");
        assert_eq!(st.ws_connections.len(), 2);
        assert_eq!(st.ws_connections[1].path, "/v1/realtime");
        assert_eq!(
            st.ws_connections[1].auth_header.as_deref(),
            Some("Bearer ek_openai_test_secret")
        );
    }

    // 9. Idle standby sleep disconnects after timeout, then wake resumes with SQLite history.
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(engine.maybe_sleep_if_idle().await);
    assert!(!engine.is_connected());
    assert_eq!(engine.state(), VoiceState::Standby);

    // Queue a pre-roll audio frame while sleeping + add a SQLite message.
    engine.send_audio_pcm16(&[9, 8, 7, 6]).await.unwrap();
    store
        .append_orchestrator_message(&OrchestratorMessage {
            id: "m-wake".into(),
            role: OrchestratorRole::Assistant,
            text: "Tout est vert sur Auth.".into(),
            tool_name: None,
            tool_ok: None,
            provider: Some(VoiceProvider::Openai),
            created_at: "2026-12-24T00:10:00Z".into(),
            updated_at: "2026-12-24T00:10:00Z".into(),
        })
        .unwrap();

    let resume_instructions = engine.wake(WakeReason::Ptt).await.unwrap();
    assert!(engine.is_connected());
    assert!(resume_instructions.contains("Session resumed from idle standby"));
    assert!(resume_instructions.contains("Tout est vert sur Auth."));

    // Pre-roll audio frame must be flushed on wake after session.update.
    let msgs = wait_for_client_messages(&server.state, 8).await;
    assert_eq!(msgs[6]["type"], "session.update");
    assert_eq!(msgs[7]["type"], "input_audio_buffer.append");
    assert_eq!(msgs[7]["audio"], BASE64.encode([9, 8, 7, 6]));

    // 10. Sleep and wake on pending Attention Queue item and unmute speech.
    engine.sleep().await;
    assert!(!engine.is_connected());
    engine
        .standby_queues_mut()
        .pending_turn_boundary_prompt = Some("[TURN_BOUNDARY:AUTO_FOCUS] Test.".into());
    engine.wake(WakeReason::PendingAttention).await.unwrap();
    let msgs = wait_for_client_messages(&server.state, 11).await;
    assert_eq!(msgs[8]["type"], "session.update");
    assert_eq!(msgs[9]["type"], "conversation.item.create");
    assert_eq!(msgs[10]["type"], "response.create");

    engine.sleep().await;
    engine.wake(WakeReason::UnmuteSpeech).await.unwrap();
    assert!(engine.is_connected());
}

#[tokio::test]
async fn openai_direct_bearer_auth_skips_secret_minting() {
    let server = TestRealtimeServer::start().await;
    let el_cfg = make_provider_cfg(
        VoiceProvider::Elevenlabs,
        server.http_base_url(),
        server.ws_url("/v1/convai/realtime"),
        false,
    );
    let oai_cfg = make_provider_cfg(
        VoiceProvider::Openai,
        server.http_base_url(),
        server.ws_url("/v1/realtime?model=gpt-realtime"),
        true,
    );
    let gemini_cfg = make_provider_cfg(
        VoiceProvider::Gemini,
        server.http_base_url(),
        server.ws_url("/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent"),
        false,
    );

    let mut engine =
        RealtimeVoiceEngine::new(VoiceProvider::Openai, el_cfg, oai_cfg, gemini_cfg, 30_000);
    engine.connect(false).await.unwrap();
    assert!(engine.is_connected());

    let msgs = wait_for_client_messages(&server.state, 1).await;
    assert_eq!(msgs[0]["type"], "session.update");

    let st = server.state.lock().unwrap();
    assert!(
        st.secret_requests.is_empty(),
        "direct bearer mode must skip client_secrets minting"
    );
    assert_eq!(
        st.ws_connections[0].auth_header.as_deref(),
        Some("Bearer sk_openai_test_key")
    );
}

#[tokio::test]
async fn gemini_live_setup_audio_silent_context_barge_in_tool_call_and_turn_boundary() {
    let server = TestRealtimeServer::start().await;
    let ring = Arc::new(PlaybackRingBuffer::new(48_000));
    let store = Arc::new(Store::open_in_memory().unwrap());

    let el_cfg = make_provider_cfg(
        VoiceProvider::Elevenlabs,
        server.http_base_url(),
        server.ws_url("/v1/convai/realtime"),
        false,
    );
    let oai_cfg = make_provider_cfg(
        VoiceProvider::Openai,
        server.http_base_url(),
        server.ws_url("/v1/realtime?model=gpt-realtime"),
        false,
    );
    let mut gemini_cfg = make_provider_cfg(
        VoiceProvider::Gemini,
        server.http_base_url(),
        server.ws_url("/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent"),
        false,
    );
    gemini_cfg.language = Some("en-US".into());
    gemini_cfg.thinking_level = Some("minimal".into());

    let mut engine =
        RealtimeVoiceEngine::new(VoiceProvider::Gemini, el_cfg, oai_cfg, gemini_cfg, 30_000)
            .with_playback_ring(Arc::clone(&ring))
            .with_store(Arc::clone(&store));

    // Queue setupComplete so connect() completes handshake.
    server.push_server_event(json!({ "setupComplete": {} }));
    engine.connect(false).await.unwrap();
    assert!(engine.is_connected());
    assert_eq!(engine.state(), VoiceState::Listening);

    let msgs = wait_for_client_messages(&server.state, 1).await;
    assert_eq!(msgs[0]["setup"]["model"], "models/gemini-live-1");
    assert_eq!(
        msgs[0]["setup"]["generationConfig"]["responseModalities"],
        json!(["AUDIO"])
    );
    assert_eq!(
        msgs[0]["setup"]["generationConfig"]["speechConfig"]["voiceConfig"]["prebuiltVoiceConfig"]
            ["voiceName"],
        "Kore"
    );
    assert_eq!(
        msgs[0]["setup"]["generationConfig"]["speechConfig"]["languageCode"],
        "en-US"
    );
    assert_eq!(
        msgs[0]["setup"]["generationConfig"]["thinkingConfig"]["thinkingLevel"],
        "MINIMAL"
    );
    let decls = msgs[0]["setup"]["tools"][0]["functionDeclarations"]
        .as_array()
        .unwrap();
    assert_eq!(decls.len(), 14);

    {
        let st = server.state.lock().unwrap();
        assert!(st.secret_requests.is_empty());
        assert_eq!(st.ws_connections.len(), 1);
        assert_eq!(st.ws_connections[0].query.as_deref(), Some("key=gm_test_key"));
    }

    // Stream mic audio PCM16 24kHz chunk.
    engine.send_audio_pcm16(&[10, 20, 30, 40]).await.unwrap();
    let msgs = wait_for_client_messages(&server.state, 2).await;
    assert_eq!(
        msgs[1]["realtimeInput"]["audio"]["mimeType"],
        "audio/pcm;rate=24000"
    );
    assert_eq!(
        msgs[1]["realtimeInput"]["audio"]["data"],
        BASE64.encode([10, 20, 30, 40])
    );

    // Silent context uses clientContent with turnComplete: false.
    engine
        .send_silent_context("Worker Nav finished build.")
        .await
        .unwrap();
    let msgs = wait_for_client_messages(&server.state, 3).await;
    assert_eq!(msgs[2]["clientContent"]["turnComplete"], false);
    assert_eq!(
        msgs[2]["clientContent"]["turns"][0]["parts"][0]["text"],
        "Worker Nav finished build."
    );

    // User text + respond uses turnComplete: true.
    engine.send_user_text_and_respond("Status?").await.unwrap();
    let msgs = wait_for_client_messages(&server.state, 4).await;
    assert_eq!(msgs[3]["clientContent"]["turnComplete"], true);

    // Tool call + toolResponse roundtrip.
    server.push_server_event(json!({
        "toolCall": {
            "functionCalls": [{
                "id": "fc-1",
                "name": "list_workers",
                "args": {}
            }]
        }
    }));
    let events = engine.poll_once().await.unwrap().unwrap();
    assert_eq!(
        events,
        vec![RealtimeEvent::ToolCallRequested {
            call_id: "fc-1".into(),
            name: "list_workers".into(),
            arguments: json!({}),
        }]
    );

    engine
        .send_tool_output("fc-1", "list_workers", true, &json!({ "ok": true, "workers": [] }))
        .await
        .unwrap();
    let msgs = wait_for_client_messages(&server.state, 5).await;
    assert_eq!(msgs[4]["toolResponse"]["functionResponses"][0]["id"], "fc-1");
    assert_eq!(
        msgs[4]["toolResponse"]["functionResponses"][0]["name"],
        "list_workers"
    );
    assert_eq!(
        msgs[4]["toolResponse"]["functionResponses"][0]["response"]["ok"],
        true
    );

    // Audio output + transcript + IN_PROGRESS suppression + IDLE TurnBoundary.
    server.push_server_event(json!({
        "serverContent": {
            "inputTranscription": { "text": "What is running?" },
            "modelTurn": {
                "parts": [{
                    "inlineData": {
                        "mimeType": "audio/pcm;rate=24000",
                        "data": BASE64.encode([1, 2, 3, 4])
                    }
                }]
            },
            "outputTranscription": { "text": "No active workers." }
        }
    }));
    let events = engine.poll_once().await.unwrap().unwrap();
    assert!(events.iter().any(|e| matches!(
        e,
        RealtimeEvent::AssistantAudioDelta { pcm16_24k } if pcm16_24k == &[1, 2, 3, 4]
    )));
    assert_eq!(engine.state(), VoiceState::Speaking);

    // turnComplete with IN_PROGRESS must NOT emit TurnBoundary yet.
    server.push_server_event(json!({
        "serverContent": {
            "turnComplete": true,
            "interactionStatus": "IN_PROGRESS"
        }
    }));
    let events = engine.poll_once().await.unwrap().unwrap();
    assert!(!events.iter().any(|e| matches!(e, RealtimeEvent::TurnBoundary { .. })));

    // turnComplete with IDLE emits TurnBoundary.
    server.push_server_event(json!({
        "serverContent": {
            "turnComplete": true,
            "interactionStatus": "IDLE"
        }
    }));
    let events = engine.poll_once().await.unwrap().unwrap();
    assert!(events.iter().any(|e| matches!(
        e,
        RealtimeEvent::TurnBoundary {
            provider: VoiceProvider::Gemini,
            ..
        }
    )));
    assert_eq!(engine.state(), VoiceState::Listening);

    // Barge-in via serverContent.interrupted flushes playback ring immediately.
    ring.push(&vec![0.4_f32; 1200]);
    assert_eq!(ring.len(), 1200);
    server.push_server_event(json!({
        "serverContent": {
            "interrupted": true
        }
    }));
    let events = engine.poll_once().await.unwrap().unwrap();
    assert!(events.contains(&RealtimeEvent::SpeechStarted));
    assert!(ring.is_empty());

    // Transcripts persisted to SQLite.
    let history = store.list_orchestrator_messages(20).unwrap();
    assert!(history.iter().any(|m| m.role == OrchestratorRole::User && m.text == "What is running?"));
    assert!(history.iter().any(|m| m.role == OrchestratorRole::Assistant && m.text == "No active workers."));
}

#[tokio::test]
async fn realtime_engine_refreshes_provider_configs_from_sqlite_on_connect() {
    let server = TestRealtimeServer::start().await;
    let store = Arc::new(Store::open_in_memory().unwrap());

    let mut cfg = AppConfig::defaults(
        std::path::PathBuf::from("mem.db"),
        std::path::PathBuf::from("mem.sock"),
    );
    cfg.elevenlabs_api_key = None;
    cfg.openai_api_key = None;
    cfg.gemini_api_key = None;
    store.save_settings(&cfg).unwrap();

    let el_cfg = ProviderEndpointConfig::from_app_config(&cfg, VoiceProvider::Elevenlabs);
    let oai_cfg = ProviderEndpointConfig::from_app_config(&cfg, VoiceProvider::Openai);
    let gemini_cfg = ProviderEndpointConfig::from_app_config(&cfg, VoiceProvider::Gemini);

    let mut engine =
        RealtimeVoiceEngine::new(VoiceProvider::Elevenlabs, el_cfg, oai_cfg, gemini_cfg, 50)
            .with_store(Arc::clone(&store));

    assert!(!engine.has_api_key(VoiceProvider::Elevenlabs));
    assert!(!engine.has_api_key(VoiceProvider::Gemini));

    // Update SQLite with live keys and custom model/voice pointing at mock server.
    cfg.elevenlabs_api_key = Some("el-sqlite-key".into());
    cfg.elevenlabs_api_base_url = server.http_base_url();
    cfg.elevenlabs_realtime_model = "el-sqlite-model".into();
    cfg.elevenlabs_realtime_voice = "aria".into();
    cfg.gemini_api_key = Some("gm-sqlite-key".into());
    cfg.gemini_live_voice = "Charon".into();
    store.save_settings(&cfg).unwrap();

    engine.refresh_config_from_store();
    assert!(engine.has_api_key(VoiceProvider::Elevenlabs));
    assert!(engine.has_api_key(VoiceProvider::Gemini));

    // Connect should pick up the updated SQLite config.
    engine.connect(false).await.unwrap();
    assert!(engine.is_connected());

    let msgs = wait_for_client_messages(&server.state, 1).await;
    assert_eq!(msgs[0]["type"], "session.update");
    {
        let st = server.state.lock().unwrap();
        assert_eq!(st.secret_requests.len(), 1);
        assert_eq!(
            st.secret_requests[0].body["session"]["model"],
            "el-sqlite-model"
        );
        assert_eq!(
            st.secret_requests[0].body["session"]["audio"]["output"]["voice"],
            "aria"
        );
        assert!(
            st.secret_requests[0]
                .headers
                .iter()
                .any(|(k, v)| k.eq_ignore_ascii_case("xi-api-key") && v == "el-sqlite-key")
        );
    }

    // Mutating SQLite while connected must NOT disrupt the active session.
    cfg.elevenlabs_api_key = Some("el-next-key".into());
    store.save_settings(&cfg).unwrap();
    engine.refresh_config_from_store();
    assert!(engine.is_connected());
}
