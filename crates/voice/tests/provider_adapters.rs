use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use futures_util::{SinkExt, StreamExt};
use hypersession_core::{ToolSpec, VoiceProvider};
use hypersession_voice::{
    ElevenLabsRealtimeModel, GeminiLiveModel, ModelEvent, OpenAiRealtimeModel,
    ProviderEndpointConfig, RealtimeModel, SessionConfig, SessionUpdateSupport,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::accept_hdr_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

#[derive(Debug, Default)]
struct ServerState {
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

struct MockRealtimeServer {
    addr: SocketAddr,
    state: Arc<Mutex<ServerState>>,
    script_tx: mpsc::UnboundedSender<Value>,
    close_tx: mpsc::UnboundedSender<()>,
    _handle: tokio::task::JoinHandle<()>,
}

impl MockRealtimeServer {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(ServerState::default()));
        let (script_tx, script_rx) = mpsc::unbounded_channel::<Value>();
        let (close_tx, close_rx) = mpsc::unbounded_channel::<()>();
        let script_rx = Arc::new(tokio::sync::Mutex::new(script_rx));
        let close_rx = Arc::new(tokio::sync::Mutex::new(close_rx));

        let state_bg = Arc::clone(&state);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let state_conn = Arc::clone(&state_bg);
                let script_rx_conn = Arc::clone(&script_rx);
                let close_rx_conn = Arc::clone(&close_rx);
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
                        handle_ws(stream, state_conn, script_rx_conn, close_rx_conn).await;
                    }
                });
            }
        });

        Self {
            addr,
            state,
            script_tx,
            close_tx,
            _handle: handle,
        }
    }

    fn http_base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn ws_url(&self, path: &str) -> String {
        format!("ws://{}{}", self.addr, path)
    }

    fn push_event(&self, event: Value) {
        let _ = self.script_tx.send(event);
    }

    fn close_ws(&self) {
        let _ = self.close_tx.send(());
    }
}

async fn handle_http_post(stream: &mut TcpStream, state: Arc<Mutex<ServerState>>) {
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
    let path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("")
        .to_string();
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
        "ek_el_adapter_secret"
    } else {
        "ek_oai_adapter_secret"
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
    state: Arc<Mutex<ServerState>>,
    script_rx: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<Value>>>,
    close_rx: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<()>>>,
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

        if subprotocol_header.is_some() {
            response
                .headers_mut()
                .insert("Sec-WebSocket-Protocol", "realtime".parse().unwrap());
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
        let mut srx = script_rx.lock().await;
        let mut crx = close_rx.lock().await;
        tokio::select! {
            Some(ev) = srx.recv() => {
                drop(crx);
                drop(srx);
                if writer.send(Message::Text(ev.to_string().into())).await.is_err() {
                    break;
                }
            }
            Some(()) = crx.recv() => {
                drop(crx);
                drop(srx);
                let _ = writer.send(Message::Close(None)).await;
                break;
            }
            msg = reader.next() => {
                drop(crx);
                drop(srx);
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

async fn wait_for_messages(state: &Arc<Mutex<ServerState>>, min_count: usize) -> Vec<Value> {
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

fn sample_tools() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: "ping_agent".into(),
            group: "agents.read".into(),
            description: "Check whether an agent is alive.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "agent": { "type": "string", "description": "Agent id" }
                },
                "required": ["agent"]
            }),
        },
        ToolSpec {
            name: "list_projects".into(),
            group: "agents.read".into(),
            description: "List available projects.".into(),
            parameters: json!({
                "type": "object",
                "properties": {},
                "required": []
            }),
        },
    ]
}

fn make_cfg(
    provider: VoiceProvider,
    base_url: String,
    ws_url: String,
    direct_bearer: bool,
) -> ProviderEndpointConfig {
    ProviderEndpointConfig {
        provider,
        api_key: Some(match provider {
            VoiceProvider::Openai => "sk_test_oai".into(),
            VoiceProvider::Elevenlabs => "el_test_key".into(),
            VoiceProvider::Gemini => "gm_test_key".into(),
        }),
        api_base_url: base_url,
        ws_url_override: Some(ws_url),
        model: match provider {
            VoiceProvider::Openai => "gpt-realtime".into(),
            VoiceProvider::Elevenlabs => "eleven_realtime_v1_max".into(),
            VoiceProvider::Gemini => "gemini-live-1".into(),
        },
        voice: match provider {
            VoiceProvider::Openai => "marin".into(),
            VoiceProvider::Elevenlabs => "brian".into(),
            VoiceProvider::Gemini => "Kore".into(),
        },
        language: Some("fr".into()),
        speed: 1.2,
        thinking_level: Some("low".into()),
        vad_silence_duration_ms: 1_000,
        custom_vocabulary: Vec::new(),
        compression_trigger_tokens: 24_000,
        compression_target_tokens: 12_000,
        openai_direct_bearer: direct_bearer,
    }
}

#[tokio::test]
async fn openai_adapter_mints_secret_formats_tools_updates_in_place_and_disconnects() {
    let server = MockRealtimeServer::start().await;
    let cfg = make_cfg(
        VoiceProvider::Openai,
        server.http_base_url(),
        server.ws_url("/v1/realtime?model=gpt-realtime"),
        false,
    );
    let model = OpenAiRealtimeModel::new(cfg);

    assert_eq!(model.provider(), VoiceProvider::Openai);
    assert!(model.has_api_key());
    assert_eq!(model.update_support(), SessionUpdateSupport::InPlace);

    let session_cfg = SessionConfig {
        instructions: "Initial prompt.".into(),
        tools: sample_tools(),
    };
    let mut session = model.connect(&session_cfg, false).await.unwrap();
    assert_eq!(session.provider(), VoiceProvider::Openai);
    assert_eq!(session.update_support(), SessionUpdateSupport::InPlace);

    // First event is normalized Connected.
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::Connected {
            provider: VoiceProvider::Openai,
            resumed: false,
        })
    );

    // Verify secret minting and initial session.update wire format.
    let msgs = wait_for_messages(&server.state, 1).await;
    assert_eq!(msgs[0]["type"], "session.update");
    assert_eq!(msgs[0]["session"]["instructions"], "Initial prompt.");
    assert_eq!(
        msgs[0]["session"]["audio"]["input"]["turn_detection"]["type"],
        "semantic_vad"
    );
    assert_eq!(
        msgs[0]["session"]["audio"]["input"]["turn_detection"]["eagerness"],
        "low"
    );
    let tools = msgs[0]["session"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["type"], "function");
    assert_eq!(tools[0]["name"], "ping_agent");
    assert!(tools[0].get("response_timeout_secs").is_none());

    {
        let st = server.state.lock().unwrap();
        assert_eq!(st.secret_requests.len(), 1);
        assert_eq!(st.secret_requests[0].path, "/v1/realtime/client_secrets");
        assert!(
            st.secret_requests[0]
                .headers
                .iter()
                .any(|(k, v)| k == "authorization" && v == "Bearer sk_test_oai")
        );
        assert_eq!(
            st.secret_requests[0].body["session"]["audio"]["input"]["turn_detection"]["type"],
            "semantic_vad"
        );
        assert_eq!(
            st.secret_requests[0].body["session"]["audio"]["input"]["turn_detection"]["eagerness"],
            "low"
        );
        assert_eq!(
            st.secret_requests[0].body["session"]["tools"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(st.ws_connections[0].path, "/v1/realtime");
        assert_eq!(
            st.ws_connections[0].auth_header.as_deref(),
            Some("Bearer ek_oai_adapter_secret")
        );
    }

    // Audio, silent context, user text + respond.
    session.send_audio_pcm16(&[1, 2, 3, 4]).await.unwrap();
    session.send_silent_context("silent note").await.unwrap();
    session.send_user_text_and_respond("hello").await.unwrap();
    let msgs = wait_for_messages(&server.state, 5).await;
    assert_eq!(msgs[1]["type"], "input_audio_buffer.append");
    assert_eq!(msgs[1]["audio"], BASE64.encode([1, 2, 3, 4]));
    assert_eq!(msgs[2]["type"], "conversation.item.create");
    assert_eq!(msgs[2]["item"]["content"][0]["text"], "silent note");
    assert_eq!(msgs[3]["type"], "conversation.item.create");
    assert_eq!(msgs[3]["item"]["content"][0]["text"], "hello");
    assert_eq!(msgs[4]["type"], "response.create");

    // Tool call request + output + TurnBoundary suppression/emission.
    server.push_event(json!({
        "type": "response.function_call_arguments.done",
        "call_id": "c1",
        "name": "ping_agent",
        "arguments": "{\"agent\":\"w1\"}"
    }));
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::ToolCallRequested {
            call_id: "c1".into(),
            name: "ping_agent".into(),
            arguments: json!({ "agent": "w1" }),
        })
    );
    session
        .send_tool_output("c1", "ping_agent", &json!({ "ok": true }))
        .await
        .unwrap();
    let msgs = wait_for_messages(&server.state, 7).await;
    assert_eq!(msgs[5]["type"], "conversation.item.create");
    assert_eq!(msgs[5]["item"]["type"], "function_call_output");
    assert_eq!(msgs[6]["type"], "response.create");

    server.push_event(json!({
        "type": "response.done",
        "response": { "id": "r-tool", "output": [{ "type": "function_call" }] }
    }));
    server.push_event(json!({
        "type": "response.done",
        "response": { "id": "r-final", "output": [{ "type": "message" }] }
    }));
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::TurnBoundary {
            provider: VoiceProvider::Openai,
            response_id: Some("r-final".into()),
        })
    );

    // In-place update_session replaces instructions & active tools.
    let updated_cfg = SessionConfig {
        instructions: "Updated prompt.".into(),
        tools: vec![sample_tools()[1].clone()],
    };
    session.update_session(&updated_cfg).await.unwrap();
    let msgs = wait_for_messages(&server.state, 8).await;
    assert_eq!(msgs[7]["type"], "session.update");
    assert_eq!(
        msgs[7]["session"]["audio"]["input"]["turn_detection"]["type"],
        "semantic_vad"
    );
    assert_eq!(
        msgs[7]["session"]["audio"]["input"]["turn_detection"]["eagerness"],
        "low"
    );
    assert_eq!(msgs[7]["session"]["instructions"], "Updated prompt.");
    assert_eq!(msgs[7]["session"]["tools"].as_array().unwrap().len(), 1);
    assert_eq!(msgs[7]["session"]["tools"][0]["name"], "list_projects");

    // Server-initiated close yields Disconnected once, then None.
    server.close_ws();
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::Disconnected {
            provider: VoiceProvider::Openai,
            reason: "closed by server".into(),
        })
    );
    assert_eq!(session.next_event().await.unwrap(), None);
}

#[tokio::test]
async fn openai_adapter_direct_bearer_skips_secret_minting() {
    let server = MockRealtimeServer::start().await;
    let cfg = make_cfg(
        VoiceProvider::Openai,
        server.http_base_url(),
        server.ws_url("/v1/realtime?model=gpt-realtime"),
        true,
    );
    let model = OpenAiRealtimeModel::new(cfg);
    let mut session = model
        .connect(
            &SessionConfig {
                instructions: "Direct bearer.".into(),
                tools: sample_tools(),
            },
            false,
        )
        .await
        .unwrap();

    let _ = wait_for_messages(&server.state, 1).await;
    {
        let st = server.state.lock().unwrap();
        assert!(st.secret_requests.is_empty());
        assert_eq!(
            st.ws_connections[0].auth_header.as_deref(),
            Some("Bearer sk_test_oai")
        );
    }
    session.close().await.unwrap();
}

#[tokio::test]
async fn elevenlabs_adapter_mints_secret_adds_timeout_updates_in_place_and_disconnects() {
    let server = MockRealtimeServer::start().await;
    let cfg = make_cfg(
        VoiceProvider::Elevenlabs,
        server.http_base_url(),
        server.ws_url("/v1/convai/realtime"),
        false,
    );
    let model = ElevenLabsRealtimeModel::new(cfg);

    assert_eq!(model.provider(), VoiceProvider::Elevenlabs);
    assert!(model.has_api_key());
    assert_eq!(model.update_support(), SessionUpdateSupport::InPlace);

    let session_cfg = SessionConfig {
        instructions: "EL prompt.".into(),
        tools: sample_tools(),
    };
    let mut session = model.connect(&session_cfg, true).await.unwrap();
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::Connected {
            provider: VoiceProvider::Elevenlabs,
            resumed: true,
        })
    );

    let msgs = wait_for_messages(&server.state, 1).await;
    assert_eq!(msgs[0]["type"], "session.update");
    assert_eq!(msgs[0]["session"]["instructions"], "EL prompt.");
    assert_eq!(
        msgs[0]["session"]["audio"]["input"]["turn_detection"]["type"],
        "semantic_vad"
    );
    assert_eq!(
        msgs[0]["session"]["audio"]["input"]["turn_detection"]["eagerness"],
        "low"
    );
    let tools = msgs[0]["session"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["response_timeout_secs"], 60);
    assert_eq!(tools[1]["response_timeout_secs"], 60);

    {
        let st = server.state.lock().unwrap();
        assert_eq!(st.secret_requests.len(), 1);
        assert_eq!(
            st.secret_requests[0].path,
            "/v1/convai/realtime/client_secrets"
        );
        assert!(
            st.secret_requests[0]
                .headers
                .iter()
                .any(|(k, v)| k == "xi-api-key" && v == "el_test_key")
        );
        assert_eq!(
            st.secret_requests[0].body["session"]["audio"]["input"]["turn_detection"]["type"],
            "semantic_vad"
        );
        assert_eq!(
            st.secret_requests[0].body["session"]["audio"]["input"]["turn_detection"]["eagerness"],
            "low"
        );
        assert_eq!(
            st.secret_requests[0].body["session"]["tools"][0]["response_timeout_secs"],
            60
        );
        assert_eq!(st.ws_connections[0].path, "/v1/convai/realtime");
        let sub = st.ws_connections[0]
            .subprotocol_header
            .as_deref()
            .unwrap();
        assert!(sub.contains("openai-insecure-api-key.ek_el_adapter_secret"));
    }

    // Audio, silent context, tool output, and in-place update_session.
    session.send_audio_pcm16(&[5, 6, 7, 8]).await.unwrap();
    session.send_silent_context("bg update").await.unwrap();
    session
        .send_tool_output("el-c1", "ping_agent", &json!({ "alive": true }))
        .await
        .unwrap();
    session
        .update_session(&SessionConfig {
            instructions: "EL updated.".into(),
            tools: vec![sample_tools()[0].clone()],
        })
        .await
        .unwrap();

    let msgs = wait_for_messages(&server.state, 6).await;
    assert_eq!(msgs[1]["type"], "input_audio_buffer.append");
    assert_eq!(msgs[2]["type"], "conversation.item.create");
    assert_eq!(msgs[3]["type"], "conversation.item.create");
    assert_eq!(msgs[3]["item"]["type"], "function_call_output");
    assert_eq!(msgs[4]["type"], "response.create");
    assert_eq!(msgs[5]["type"], "session.update");
    assert_eq!(msgs[5]["session"]["instructions"], "EL updated.");
    assert_eq!(
        msgs[5]["session"]["audio"]["input"]["turn_detection"]["type"],
        "semantic_vad"
    );
    assert_eq!(
        msgs[5]["session"]["audio"]["input"]["turn_detection"]["eagerness"],
        "low"
    );
    assert_eq!(msgs[5]["session"]["tools"].as_array().unwrap().len(), 1);
    assert_eq!(msgs[5]["session"]["tools"][0]["response_timeout_secs"], 60);

    server.push_event(json!({
        "type": "input_audio_buffer.speech_started"
    }));
    server.push_event(json!({
        "type": "response.output_audio.delta",
        "delta": BASE64.encode([9u8, 0, 8, 0])
    }));
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::SpeechStarted)
    );
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::AssistantAudioDelta {
            pcm16_24k: vec![9, 0, 8, 0],
        })
    );

    server.close_ws();
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::Disconnected {
            provider: VoiceProvider::Elevenlabs,
            reason: "closed by server".into(),
        })
    );
    assert_eq!(session.next_event().await.unwrap(), None);
}

#[tokio::test]
async fn gemini_adapter_setup_tools_audio_turn_boundary_no_in_place_update_and_disconnect() {
    let server = MockRealtimeServer::start().await;
    let cfg = make_cfg(
        VoiceProvider::Gemini,
        server.http_base_url(),
        server.ws_url("/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent"),
        false,
    );
    let model = GeminiLiveModel::new(cfg);

    assert_eq!(model.provider(), VoiceProvider::Gemini);
    assert!(model.has_api_key());
    assert_eq!(
        model.update_support(),
        SessionUpdateSupport::InPlace
    );
    assert!(model.update_support().supports_in_place());

    server.push_event(json!({ "setupComplete": {} }));
    let mut session = model
        .connect(
            &SessionConfig {
                instructions: "Gemini prompt.".into(),
                tools: sample_tools(),
            },
            false,
        )
        .await
        .unwrap();

    assert_eq!(
        session.update_support(),
        SessionUpdateSupport::InPlace
    );
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::Connected {
            provider: VoiceProvider::Gemini,
            resumed: false,
        })
    );

    let msgs = wait_for_messages(&server.state, 1).await;
    assert_eq!(msgs[0]["setup"]["model"], "models/gemini-live-1");
    assert_eq!(
        msgs[0]["setup"]["systemInstruction"]["parts"][0]["text"],
        "Gemini prompt."
    );
    assert_eq!(
        msgs[0]["setup"]["generationConfig"]["thinkingConfig"]["thinkingLevel"],
        "LOW"
    );
    assert_eq!(
        msgs[0]["setup"]["contextWindowCompression"]["triggerTokens"],
        24_000
    );
    assert_eq!(
        msgs[0]["setup"]["contextWindowCompression"]["slidingWindow"]["targetTokens"],
        12_000
    );
    assert_eq!(
        msgs[0]["setup"]["realtimeInputConfig"]["automaticActivityDetection"],
        json!({
            "disabled": false,
            "endOfSpeechSensitivity": "END_SENSITIVITY_LOW",
            "silenceDurationMs": 1_000
        })
    );
    assert!(
        msgs[0]["setup"].get("sessionResumption").is_none(),
        "Standby wakes must not enable sessionResumption"
    );
    let decls = msgs[0]["setup"]["tools"][0]["functionDeclarations"]
        .as_array()
        .unwrap();
    assert_eq!(decls.len(), 2);
    assert_eq!(decls[0]["name"], "ping_agent");
    assert!(decls[0].get("parameters").is_some());
    assert_eq!(decls[1]["name"], "list_projects");
    assert!(
        decls[1].get("parameters").is_none(),
        "empty properties must be omitted for Gemini functionDeclarations"
    );

    {
        let st = server.state.lock().unwrap();
        assert!(st.secret_requests.is_empty());
        assert_eq!(
            st.ws_connections[0].path,
            "/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent"
        );
        assert_eq!(st.ws_connections[0].query.as_deref(), Some("key=gm_test_key"));
    }

    // In-place update_session and update_tools emit contextUpdate (including empty tool array).
    session
        .update_session(&SessionConfig {
            instructions: "New prompt.".into(),
            tools: vec![],
        })
        .await
        .unwrap();
    session.update_tools(&sample_tools()[..1]).await.unwrap();
    session.update_tools(&[]).await.unwrap();

    // Audio, silent context, user text + respond.
    session.send_audio_pcm16(&[10, 20, 30, 40]).await.unwrap();
    session.send_silent_context("silent gemini").await.unwrap();
    session.send_user_text_and_respond("status?").await.unwrap();

    let msgs = wait_for_messages(&server.state, 7).await;
    assert_eq!(
        msgs[1]["contextUpdate"]["systemInstruction"]["parts"][0]["text"],
        "New prompt."
    );
    assert_eq!(msgs[1]["contextUpdate"]["tools"]["tools"], json!([]));
    assert!(msgs[2]["contextUpdate"].get("systemInstruction").is_none());
    assert_eq!(
        msgs[2]["contextUpdate"]["tools"]["tools"][0]["functionDeclarations"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(msgs[3]["contextUpdate"]["tools"]["tools"], json!([]));
    assert_eq!(
        msgs[4]["realtimeInput"]["audio"]["mimeType"],
        "audio/pcm;rate=24000"
    );
    assert_eq!(msgs[5]["clientContent"]["turnComplete"], false);
    assert_eq!(msgs[6]["clientContent"]["turnComplete"], true);

    // Tool call + tool response roundtrip.
    server.push_event(json!({
        "toolCall": {
            "functionCalls": [{
                "id": "g-fc-1",
                "name": "ping_agent",
                "args": { "agent": "w2" }
            }]
        }
    }));
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::ToolCallRequested {
            call_id: "g-fc-1".into(),
            name: "ping_agent".into(),
            arguments: json!({ "agent": "w2" }),
        })
    );
    session
        .send_tool_output("g-fc-1", "ping_agent", &json!({ "ok": true }))
        .await
        .unwrap();
    let msgs = wait_for_messages(&server.state, 8).await;
    assert_eq!(msgs[7]["toolResponse"]["functionResponses"][0]["id"], "g-fc-1");

    // IN_PROGRESS suppresses TurnBoundary; IDLE emits TurnBoundary.
    server.push_event(json!({
        "serverContent": {
            "inputTranscription": { "text": "Hi " },
            "outputTranscription": { "text": "Done." },
            "modelTurn": {
                "parts": [{
                    "inlineData": {
                        "mimeType": "audio/pcm;rate=24000",
                        "data": BASE64.encode([1, 2, 3, 4])
                    }
                }]
            },
            "turnComplete": true,
            "interactionStatus": "IN_PROGRESS"
        }
    }));
    let mut batch = Vec::new();
    for _ in 0..5 {
        batch.push(session.next_event().await.unwrap().unwrap());
    }
    assert!(batch.contains(&ModelEvent::UserTranscriptDelta {
        item_id: None,
        delta: "Hi ".into(),
    }));
    assert!(batch.contains(&ModelEvent::UserTranscriptCompleted {
        item_id: None,
        transcript: "Hi".into(),
    }));
    assert!(batch.contains(&ModelEvent::AssistantAudioDelta {
        pcm16_24k: vec![1, 2, 3, 4],
    }));
    assert!(batch.contains(&ModelEvent::AssistantTranscriptDelta {
        delta: "Done.".into(),
    }));
    assert!(batch.contains(&ModelEvent::AssistantTranscriptCompleted {
        transcript: "Done.".into(),
    }));

    server.push_event(json!({
        "serverContent": {
            "turnComplete": true,
            "interactionStatus": "IDLE"
        }
    }));
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::TurnBoundary {
            provider: VoiceProvider::Gemini,
            response_id: None,
        })
    );

    server.close_ws();
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::Disconnected {
            provider: VoiceProvider::Gemini,
            reason: "closed by server".into(),
        })
    );
    assert_eq!(session.next_event().await.unwrap(), None);
}

#[test]
fn provider_models_apply_settings_entries_live() {
    use hypersession_core::AppConfig;
    use std::collections::HashMap;
    use std::path::PathBuf;

    let base_cfg = AppConfig::defaults(PathBuf::from("/tmp/hs.db"), PathBuf::from("/tmp/hs.sock"));

    let openai = OpenAiRealtimeModel::new(ProviderEndpointConfig::from_app_config(
        &base_cfg,
        VoiceProvider::Openai,
    ));
    let el = ElevenLabsRealtimeModel::new(ProviderEndpointConfig::from_app_config(
        &base_cfg,
        VoiceProvider::Elevenlabs,
    ));
    let gemini = GeminiLiveModel::new(ProviderEndpointConfig::from_app_config(
        &base_cfg,
        VoiceProvider::Gemini,
    ));

    assert!(!openai.has_api_key());
    assert!(!el.has_api_key());
    assert!(!gemini.has_api_key());

    let mut entries = std::collections::HashMap::new();
    entries.insert("openai_api_key".into(), Some("sk-oa-live".into()));
    entries.insert("elevenlabs_api_key".into(), Some("sk-el-live".into()));
    entries.insert("gemini_api_key".into(), Some("sk-gem-live".into()));
    entries.insert("voice_speed".into(), Some("1.25".into()));
    entries.insert("gemini_thinking_level".into(), Some("low".into()));

    openai.apply_settings_entries(&entries);
    el.apply_settings_entries(&entries);
    gemini.apply_settings_entries(&entries);

    assert!(openai.has_api_key());
    assert!(el.has_api_key());
    assert!(gemini.has_api_key());

    // Clearing a key removes it cleanly.
    let mut cleared = HashMap::new();
    cleared.insert("openai_api_key".into(), Some("".into()));
    cleared.insert("gemini_api_key".into(), None);
    openai.apply_settings_entries(&cleared);
    gemini.apply_settings_entries(&cleared);
    assert!(!openai.has_api_key());
    assert!(el.has_api_key());
    assert!(!gemini.has_api_key());
}

#[test]
fn gemini_setup_configures_relaxed_automatic_activity_detection() {
    use hypersession_voice::providers::gemini::build_gemini_setup_event;

    let cfg = make_cfg(
        VoiceProvider::Gemini,
        "https://generativelanguage.googleapis.com".into(),
        "ws://127.0.0.1:1/ws".into(),
        false,
    );
    let session_cfg = SessionConfig {
        instructions: "Test".into(),
        tools: Vec::new(),
    };

    let setup = build_gemini_setup_event(&cfg, &session_cfg);
    assert_eq!(
        setup["setup"]["realtimeInputConfig"]["activityHandling"],
        "START_OF_ACTIVITY_INTERRUPTS"
    );
    assert_eq!(
        setup["setup"]["realtimeInputConfig"]["automaticActivityDetection"],
        json!({
            "disabled": false,
            "endOfSpeechSensitivity": "END_SENSITIVITY_LOW",
            "silenceDurationMs": 1_000
        })
    );
}

#[test]
fn gemini_setup_includes_custom_vocabulary_only_when_non_empty() {
    use hypersession_voice::providers::gemini::build_gemini_setup_event;

    let mut cfg = make_cfg(
        VoiceProvider::Gemini,
        "https://generativelanguage.googleapis.com".into(),
        "ws://127.0.0.1:1/ws".into(),
        false,
    );
    let session_cfg = SessionConfig {
        instructions: "Test".into(),
        tools: Vec::new(),
    };

    let empty_setup = build_gemini_setup_event(&cfg, &session_cfg);
    assert_eq!(empty_setup["setup"]["inputAudioTranscription"], json!({}));

    cfg.custom_vocabulary = vec!["Kubernetes".into(), "Hypersession".into()];
    let vocab_setup = build_gemini_setup_event(&cfg, &session_cfg);
    assert_eq!(
        vocab_setup["setup"]["inputAudioTranscription"],
        json!({ "customVocabulary": ["Kubernetes", "Hypersession"] })
    );

    let mut entries = std::collections::HashMap::new();
    entries.insert(
        "gemini_custom_vocabulary".into(),
        Some("OAuth2, FastAPI, OAuth2".into()),
    );
    cfg.apply_settings_entries(&entries);
    assert_eq!(cfg.custom_vocabulary, vec!["OAuth2", "FastAPI"]);
}

#[tokio::test]
async fn openai_and_elevenlabs_update_tools_omit_instructions() {
    let oai_server = MockRealtimeServer::start().await;
    let oai = OpenAiRealtimeModel::new(make_cfg(
        VoiceProvider::Openai,
        oai_server.http_base_url(),
        oai_server.ws_url("/v1/realtime?model=gpt-realtime"),
        true,
    ));
    let mut oai_session = oai
        .connect(
            &SessionConfig {
                instructions: "Keep me.".into(),
                tools: sample_tools(),
            },
            false,
        )
        .await
        .unwrap();
    oai_session.update_tools(&sample_tools()[..1]).await.unwrap();
    let oai_msgs = wait_for_messages(&oai_server.state, 2).await;
    assert_eq!(oai_msgs[1]["type"], "session.update");
    assert!(oai_msgs[1]["session"].get("instructions").is_none());
    assert_eq!(oai_msgs[1]["session"]["tools"].as_array().unwrap().len(), 1);

    let el_server = MockRealtimeServer::start().await;
    let el = ElevenLabsRealtimeModel::new(make_cfg(
        VoiceProvider::Elevenlabs,
        el_server.http_base_url(),
        el_server.ws_url("/v1/convai/realtime"),
        false,
    ));
    let mut el_session = el
        .connect(
            &SessionConfig {
                instructions: "Keep EL.".into(),
                tools: sample_tools(),
            },
            false,
        )
        .await
        .unwrap();
    el_session.update_tools(&sample_tools()[..1]).await.unwrap();
    let el_msgs = wait_for_messages(&el_server.state, 2).await;
    assert_eq!(el_msgs[1]["type"], "session.update");
    assert!(el_msgs[1]["session"].get("instructions").is_none());
    assert_eq!(el_msgs[1]["session"]["tools"].as_array().unwrap().len(), 1);
    assert_eq!(el_msgs[1]["session"]["tools"][0]["response_timeout_secs"], 60);
}

#[test]
fn gemini_setup_compression_clamps_target_and_omits_when_zero() {
    use hypersession_voice::providers::gemini::build_gemini_setup_event;

    let mut cfg = make_cfg(
        VoiceProvider::Gemini,
        "https://generativelanguage.googleapis.com".into(),
        "ws://127.0.0.1:1/ws".into(),
        false,
    );
    let session_cfg = SessionConfig {
        instructions: "Test".into(),
        tools: Vec::new(),
    };

    // targetTokens is clamped to <= triggerTokens.
    cfg.compression_trigger_tokens = 5_000;
    cfg.compression_target_tokens = 9_000;
    let clamped = build_gemini_setup_event(&cfg, &session_cfg);
    assert_eq!(
        clamped["setup"]["contextWindowCompression"]["triggerTokens"],
        5_000
    );
    assert_eq!(
        clamped["setup"]["contextWindowCompression"]["slidingWindow"]["targetTokens"],
        5_000
    );

    // triggerTokens == 0 omits contextWindowCompression; thinking_level == None omits thinkingConfig.
    cfg.compression_trigger_tokens = 0;
    cfg.thinking_level = None;
    let disabled = build_gemini_setup_event(&cfg, &session_cfg);
    assert!(disabled["setup"].get("contextWindowCompression").is_none());
    assert!(disabled["setup"]["generationConfig"].get("thinkingConfig").is_none());
    assert!(disabled["setup"].get("sessionResumption").is_none());

    // Live settings update updates compression thresholds and VAD silence duration.
    let mut entries = std::collections::HashMap::new();
    entries.insert("gemini_compression_trigger_tokens".into(), Some("20000".into()));
    entries.insert("gemini_compression_target_tokens".into(), Some("10000".into()));
    entries.insert("gemini_vad_silence_duration_ms".into(), Some("700".into()));
    cfg.apply_settings_entries(&entries);
    assert_eq!(cfg.compression_trigger_tokens, 20_000);
    assert_eq!(cfg.compression_target_tokens, 10_000);
    assert_eq!(cfg.vad_silence_duration_ms, 700);
    let updated_setup = build_gemini_setup_event(&cfg, &session_cfg);
    assert_eq!(
        updated_setup["setup"]["realtimeInputConfig"]["automaticActivityDetection"]["silenceDurationMs"],
        700
    );
}

#[tokio::test]
async fn gemini_usage_metadata_parses_numbers_and_strings_without_disrupting_events() {
    use hypersession_voice::providers::gemini::{
        GeminiUsageMetadata, parse_gemini_usage_metadata,
    };

    let parsed = parse_gemini_usage_metadata(&json!({
        "promptTokenCount": "1200",
        "responseTokenCount": 350,
        "thoughtsTokenCount": "45",
        "totalTokenCount": 1595,
        "promptTokensDetails": [
            { "modality": "TEXT", "tokenCount": "900" },
            { "modality": "AUDIO", "tokenCount": 300 }
        ],
        "responseTokensDetails": [
            { "modality": "TEXT", "tokenCount": 50 },
            { "modality": "AUDIO", "tokenCount": "300" }
        ]
    }));
    assert_eq!(
        parsed,
        GeminiUsageMetadata {
            prompt_tokens: 1200,
            prompt_text_tokens: 900,
            prompt_audio_tokens: 300,
            response_tokens: 350,
            response_text_tokens: 50,
            response_audio_tokens: 300,
            thoughts_tokens: 45,
            total_tokens: 1595,
        }
    );

    let mut total = GeminiUsageMetadata::default();
    total.add(&parsed);
    total.add(&parsed);
    assert_eq!(total.prompt_tokens, 2400);
    assert_eq!(total.prompt_audio_tokens, 600);
    assert_eq!(total.response_audio_tokens, 600);
    assert_eq!(total.thoughts_tokens, 90);
    assert_eq!(total.total_tokens, 3190);

    // Ensure a live WebSocket usageMetadata frame does not disrupt normal ModelEvent flow.
    let server = MockRealtimeServer::start().await;
    let cfg = make_cfg(
        VoiceProvider::Gemini,
        server.http_base_url(),
        server.ws_url("/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent"),
        false,
    );
    let model = GeminiLiveModel::new(cfg);
    server.push_event(json!({ "setupComplete": {} }));
    let mut session = model
        .connect(
            &SessionConfig {
                instructions: "Usage test.".into(),
                tools: Vec::new(),
            },
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::Connected {
            provider: VoiceProvider::Gemini,
            resumed: false,
        })
    );

    // Standalone usageMetadata frame + turnComplete with embedded usageMetadata.
    server.push_event(json!({
        "usageMetadata": {
            "promptTokenCount": 500,
            "responseTokenCount": 100,
            "totalTokenCount": 600,
            "promptTokensDetails": [{ "modality": "AUDIO", "tokenCount": 500 }],
            "responseTokensDetails": [{ "modality": "AUDIO", "tokenCount": 100 }]
        }
    }));
    server.push_event(json!({
        "serverContent": {
            "turnComplete": true,
            "interactionStatus": "IDLE"
        },
        "usageMetadata": {
            "promptTokenCount": "600",
            "responseTokenCount": "150",
            "thoughtsTokenCount": 25,
            "totalTokenCount": "775",
            "promptTokensDetails": [{ "modality": "TEXT", "tokenCount": "600" }],
            "responseTokensDetails": [{ "modality": "TEXT", "tokenCount": "150" }]
        }
    }));
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::UsageUpdated {
            used_tokens: 600,
            limit_tokens: Some(128_000),
            prompt_tokens: 500,
            response_tokens: 100,
            total_tokens: 600,
        })
    );
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::UsageUpdated {
            used_tokens: 750,
            limit_tokens: Some(128_000),
            prompt_tokens: 600,
            response_tokens: 150,
            total_tokens: 775,
        })
    );
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::TurnBoundary {
            provider: VoiceProvider::Gemini,
            response_id: None,
        })
    );

    server.close_ws();
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::Disconnected {
            provider: VoiceProvider::Gemini,
            reason: "closed by server".into(),
        })
    );
    assert_eq!(session.next_event().await.unwrap(), None);
}

#[tokio::test]
async fn gemini_usage_suppresses_tool_response_prompt_spike_while_preserving_steady_updates() {
    let server = MockRealtimeServer::start().await;
    let cfg = make_cfg(
        VoiceProvider::Gemini,
        server.http_base_url(),
        server.ws_url("/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent"),
        false,
    );
    let model = GeminiLiveModel::new(cfg);
    server.push_event(json!({ "setupComplete": {} }));
    let mut session = model
        .connect(
            &SessionConfig {
                instructions: "Spike filter test.".into(),
                tools: Vec::new(),
            },
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::Connected {
            provider: VoiceProvider::Gemini,
            resumed: false,
        })
    );

    // 1. Normal turn usageMetadata establishes steady baseline.
    server.push_event(json!({
        "usageMetadata": {
            "promptTokenCount": 2500,
            "responseTokenCount": 50,
            "thoughtsTokenCount": 30,
            "totalTokenCount": 2580
        }
    }));
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::UsageUpdated {
            used_tokens: 2550,
            limit_tokens: Some(128_000),
            prompt_tokens: 2500,
            response_tokens: 50,
            total_tokens: 2580,
        })
    );

    // 2. Model requests a tool call; client sends toolResponse.
    server.push_event(json!({
        "toolCall": {
            "functionCalls": [{
                "id": "call_1",
                "name": "create_agent",
                "args": {}
            }]
        }
    }));
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::ToolCallRequested {
            call_id: "call_1".into(),
            name: "create_agent".into(),
            arguments: json!({}),
        })
    );
    session
        .send_tool_output("call_1", "create_agent", &json!({ "ok": true }))
        .await
        .unwrap();

    // 3. Delayed normal usageMetadata from the toolCall turn (no turnComplete) is preserved.
    server.push_event(json!({
        "usageMetadata": {
            "promptTokenCount": 2900,
            "responseTokenCount": 80,
            "thoughtsTokenCount": 2400,
            "totalTokenCount": 5380
        }
    }));
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::UsageUpdated {
            used_tokens: 2980,
            limit_tokens: Some(128_000),
            prompt_tokens: 2900,
            response_tokens: 80,
            total_tokens: 5380,
        })
    );

    // 4. Inflated toolResponse turn usageMetadata is suppressed before TurnBoundary.
    server.push_event(json!({
        "serverContent": {
            "turnComplete": true,
            "interactionStatus": "IDLE"
        },
        "usageMetadata": {
            "promptTokenCount": 17000,
            "responseTokenCount": 100,
            "thoughtsTokenCount": 2800,
            "totalTokenCount": 19900
        }
    }));
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::TurnBoundary {
            provider: VoiceProvider::Gemini,
            response_id: None,
        })
    );

    // 5. Subsequent normal turn resumes reporting steady context usage.
    server.push_event(json!({
        "serverContent": {
            "turnComplete": true,
            "interactionStatus": "IDLE"
        },
        "usageMetadata": {
            "promptTokenCount": 3400,
            "responseTokenCount": 60,
            "totalTokenCount": 3460
        }
    }));
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::UsageUpdated {
            used_tokens: 3460,
            limit_tokens: Some(128_000),
            prompt_tokens: 3400,
            response_tokens: 60,
            total_tokens: 3460,
        })
    );
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::TurnBoundary {
            provider: VoiceProvider::Gemini,
            response_id: None,
        })
    );

    server.close_ws();
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::Disconnected {
            provider: VoiceProvider::Gemini,
            reason: "closed by server".into(),
        })
    );
    assert_eq!(session.next_event().await.unwrap(), None);
}

#[tokio::test]
async fn gemini_zero_tools_non_minimal_thinking_requires_reconnect_to_add_tools() {
    for level in ["low", "medium", "high"] {
        let server = MockRealtimeServer::start().await;
        let mut cfg = make_cfg(
            VoiceProvider::Gemini,
            server.http_base_url(),
            server.ws_url("/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent"),
            false,
        );
        cfg.thinking_level = Some(level.into());
        let model = GeminiLiveModel::new(cfg);

        server.push_event(json!({ "setupComplete": {} }));
        let mut session = model
            .connect(
                &SessionConfig {
                    instructions: "Zero tools non-minimal.".into(),
                    tools: Vec::new(),
                },
                false,
            )
            .await
            .unwrap();

        assert_eq!(
            session.update_support(),
            SessionUpdateSupport::ReconnectRequired,
            "level={level} with 0 initial tools must require reconnect"
        );
        assert!(matches!(
            session.update_tools(&sample_tools()[..1]).await,
            Err(hypersession_voice::VoiceError::UnsupportedSessionUpdate("gemini"))
        ));
        assert!(matches!(
            session
                .update_session(&SessionConfig {
                    instructions: "Try adding tool.".into(),
                    tools: sample_tools()[..1].to_vec(),
                })
                .await,
            Err(hypersession_voice::VoiceError::UnsupportedSessionUpdate("gemini"))
        ));

        // Clearing tools (empty array) still works in place via contextUpdate.
        session.update_tools(&[]).await.unwrap();
        let msgs = wait_for_messages(&server.state, 2).await;
        assert_eq!(msgs[1]["contextUpdate"]["tools"]["tools"], json!([]));

        session.close().await.unwrap();
    }
}

#[tokio::test]
async fn gemini_zero_tools_minimal_thinking_updates_in_place() {
    let server = MockRealtimeServer::start().await;
    let mut cfg = make_cfg(
        VoiceProvider::Gemini,
        server.http_base_url(),
        server.ws_url("/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent"),
        false,
    );
    cfg.thinking_level = Some("minimal".into());
    let model = GeminiLiveModel::new(cfg);

    server.push_event(json!({ "setupComplete": {} }));
    let mut session = model
        .connect(
            &SessionConfig {
                instructions: "Zero tools minimal.".into(),
                tools: Vec::new(),
            },
            false,
        )
        .await
        .unwrap();

    assert_eq!(session.update_support(), SessionUpdateSupport::InPlace);
    session.update_tools(&sample_tools()[..1]).await.unwrap();
    let msgs = wait_for_messages(&server.state, 2).await;
    assert_eq!(
        msgs[1]["contextUpdate"]["tools"]["tools"][0]["functionDeclarations"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    session.update_tools(&[]).await.unwrap();
    let msgs = wait_for_messages(&server.state, 3).await;
    assert_eq!(msgs[2]["contextUpdate"]["tools"]["tools"], json!([]));

    session.close().await.unwrap();
}
