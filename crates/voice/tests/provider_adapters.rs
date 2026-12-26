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
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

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

type CloseSpec = Option<(u16, String)>;
type SharedCloseRx = Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<CloseSpec>>>;

struct MockRealtimeServer {
    addr: SocketAddr,
    state: Arc<Mutex<ServerState>>,
    script_tx: mpsc::UnboundedSender<Value>,
    close_tx: mpsc::UnboundedSender<CloseSpec>,
    _handle: tokio::task::JoinHandle<()>,
}

impl MockRealtimeServer {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(ServerState::default()));
        let (script_tx, script_rx) = mpsc::unbounded_channel::<Value>();
        let (close_tx, close_rx) = mpsc::unbounded_channel::<CloseSpec>();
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
        let _ = self.close_tx.send(None);
    }

    fn close_ws_with_code(&self, code: u16, reason: &str) {
        let _ = self.close_tx.send(Some((code, reason.to_string())));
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
    close_rx: SharedCloseRx,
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
            Some(close_spec) = crx.recv() => {
                drop(crx);
                drop(srx);
                let frame = close_spec.map(|(code, reason)| CloseFrame {
                    code: CloseCode::from(code),
                    reason: reason.into(),
                });
                let _ = writer.send(Message::Close(frame)).await;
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
        elevenlabs_turn_eagerness: "low".into(),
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
    server.push_event(json!({
        "type": "session.created",
        "session": { "type": "realtime", "model": "eleven_realtime_v1_max" }
    }));
    let mut session = model.connect(&session_cfg, true).await.unwrap();
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::Connected {
            provider: VoiceProvider::Elevenlabs,
            resumed: true,
        })
    );

    // connect() must NOT send a redundant initial session.update; full config is seeded via client_secrets.
    {
        let st = server.state.lock().unwrap();
        assert!(
            st.ws_client_messages.is_empty(),
            "connect() should not send redundant initial session.update: {:?}",
            st.ws_client_messages
        );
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
            st.secret_requests[0].body["session"]["max_duration_seconds"],
            7_200
        );
        assert_eq!(
            st.secret_requests[0].body["session"]["audio"]["output"]["format"],
            json!({ "type": "audio/pcm" })
        );
        assert!(
            st.secret_requests[0].body["session"]["audio"]["output"]["format"]
                .get("rate")
                .is_none()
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
        assert_eq!(
            st.secret_requests[0].body["session"]["tools"][0]["response_timeout_secs"],
            60
        );
        assert_eq!(
            st.secret_requests[0].body["session"]["tools"][1]["response_timeout_secs"],
            60
        );
        assert_eq!(st.ws_connections[0].path, "/v1/convai/realtime");
        let sub = st.ws_connections[0]
            .subprotocol_header
            .as_deref()
            .unwrap();
        assert!(sub.contains("openai-insecure-api-key.ek_el_adapter_secret"));
    }

    // Audio, silent context, tool output, and trimmed in-place update_session.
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

    let msgs = wait_for_messages(&server.state, 5).await;
    assert_eq!(msgs[0]["type"], "input_audio_buffer.append");
    assert_eq!(msgs[1]["type"], "conversation.item.create");
    assert_eq!(msgs[2]["type"], "conversation.item.create");
    assert_eq!(msgs[2]["item"]["type"], "function_call_output");
    assert_eq!(msgs[3]["type"], "response.create");
    assert_eq!(msgs[4]["type"], "session.update");
    assert_eq!(msgs[4]["session"]["type"], "realtime");
    assert_eq!(msgs[4]["session"]["instructions"], "EL updated.");
    assert_eq!(msgs[4]["session"]["tool_choice"], "auto");
    assert!(
        msgs[4]["session"].get("model").is_none(),
        "mid-session update_session must not resend connect-time model"
    );
    assert!(
        msgs[4]["session"].get("audio").is_none(),
        "mid-session update_session must not resend connect-time audio"
    );
    assert_eq!(msgs[4]["session"]["tools"].as_array().unwrap().len(), 1);
    assert_eq!(msgs[4]["session"]["tools"][0]["response_timeout_secs"], 60);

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
    el_server.push_event(json!({
        "type": "session.created",
        "session": { "type": "realtime" }
    }));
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
    let el_msgs = wait_for_messages(&el_server.state, 1).await;
    assert_eq!(el_msgs[0]["type"], "session.update");
    assert!(el_msgs[0]["session"].get("instructions").is_none());
    assert_eq!(el_msgs[0]["session"]["tools"].as_array().unwrap().len(), 1);
    assert_eq!(el_msgs[0]["session"]["tools"][0]["response_timeout_secs"], 60);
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

#[tokio::test]
async fn elevenlabs_payloads_apply_turn_eagerness_max_duration_live_reload_and_output_format() {
    use hypersession_core::AppConfig;
    use hypersession_voice::providers::elevenlabs::{
        ELEVENLABS_MAX_DURATION_SECONDS, build_elevenlabs_client_secret_payload,
        build_elevenlabs_mid_session_update_event,
    };
    use std::path::PathBuf;

    assert_eq!(ELEVENLABS_MAX_DURATION_SECONDS, 7_200);

    // ProviderEndpointConfig::from_app_config preserves elevenlabs_turn_eagerness and trims language.
    let mut app_cfg = AppConfig::defaults(PathBuf::from("/tmp/el.db"), PathBuf::from("/tmp/el.sock"));
    app_cfg.elevenlabs_api_key = Some("el_live_key".into());
    app_cfg.elevenlabs_turn_eagerness = "medium".into();
    app_cfg.elevenlabs_language = Some("  fr  ".into());
    let mut endpoint_cfg =
        ProviderEndpointConfig::from_app_config(&app_cfg, VoiceProvider::Elevenlabs);
    assert_eq!(endpoint_cfg.elevenlabs_turn_eagerness, "medium");

    let session_cfg = SessionConfig {
        instructions: "Test EL".into(),
        tools: sample_tools(),
    };

    let initial_payload = build_elevenlabs_client_secret_payload(&endpoint_cfg, &session_cfg);
    assert_eq!(initial_payload["session"]["max_duration_seconds"], 7_200);
    assert_eq!(
        initial_payload["session"]["audio"]["input"]["turn_detection"]["eagerness"],
        "medium"
    );
    assert_eq!(
        initial_payload["session"]["audio"]["input"]["transcription"]["language"],
        "fr"
    );
    assert_eq!(
        initial_payload["session"]["audio"]["output"]["format"],
        json!({ "type": "audio/pcm" })
    );
    assert!(
        initial_payload["session"]["audio"]["output"]["format"]
            .get("rate")
            .is_none()
    );

    // Mid-session update event only sends mutable fields without model/audio.
    let mid_update = build_elevenlabs_mid_session_update_event(&session_cfg);
    assert_eq!(mid_update["type"], "session.update");
    assert_eq!(mid_update["session"]["type"], "realtime");
    assert_eq!(mid_update["session"]["instructions"], "Test EL");
    assert_eq!(mid_update["session"]["tool_choice"], "auto");
    assert!(mid_update["session"].get("model").is_none());
    assert!(mid_update["session"].get("audio").is_none());
    assert_eq!(mid_update["session"]["tools"].as_array().unwrap().len(), 2);

    // Live reload via ElevenLabsRealtimeModel::apply_settings_entries propagates into subsequent connect().
    let server = MockRealtimeServer::start().await;
    endpoint_cfg.api_base_url = server.http_base_url();
    endpoint_cfg.ws_url_override = Some(server.ws_url("/v1/convai/realtime"));
    endpoint_cfg.language = Some("   ".into()); // whitespace-only language must be omitted
    let model = ElevenLabsRealtimeModel::new(endpoint_cfg);

    let mut entries = std::collections::HashMap::new();
    entries.insert("elevenlabs_turn_eagerness".into(), Some(" HIGH ".into()));
    model.apply_settings_entries(&entries);
    entries.insert("elevenlabs_turn_eagerness".into(), Some("auto".into()));
    model.apply_settings_entries(&entries);

    server.push_event(json!({
        "type": "session.created",
        "session": { "type": "realtime" }
    }));
    let mut session = model.connect(&session_cfg, false).await.unwrap();
    {
        let st = server.state.lock().unwrap();
        assert_eq!(st.secret_requests.len(), 1);
        assert_eq!(
            st.secret_requests[0].body["session"]["audio"]["input"]["turn_detection"]["eagerness"],
            "high",
            "live apply_settings_entries must propagate into connect() and ignore invalid values"
        );
        assert!(
            st.secret_requests[0].body["session"]["audio"]["input"]
                .get("transcription")
                .is_none(),
            "whitespace-only language must be omitted"
        );
    }

    // Empty close reason formats cleanly without trailing colon.
    server.close_ws_with_code(1000, "");
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::Connected {
            provider: VoiceProvider::Elevenlabs,
            resumed: false,
        })
    );
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::Disconnected {
            provider: VoiceProvider::Elevenlabs,
            reason: "closed by server (code 1000)".into(),
        })
    );
}

#[tokio::test]
async fn elevenlabs_handshake_fails_on_timeout_error_frame_and_ws_close_codes() {
    let session_cfg = SessionConfig {
        instructions: "Handshake test.".into(),
        tools: Vec::new(),
    };

    // 1. Handshake timeout when server never sends session.created.
    let server_timeout = MockRealtimeServer::start().await;
    let model_timeout = ElevenLabsRealtimeModel::new(make_cfg(
        VoiceProvider::Elevenlabs,
        server_timeout.http_base_url(),
        server_timeout.ws_url("/v1/convai/realtime"),
        false,
    ))
    .with_setup_timeout(Duration::from_millis(80));
    let err = model_timeout
        .connect(&session_cfg, false)
        .await
        .err()
        .expect("expected handshake timeout error");
    assert!(
        err.to_string().contains("session.created"),
        "unexpected timeout error: {err}"
    );

    // 2. Pre-session.created error frame fails connect() cleanly with code/type.
    let server_err = MockRealtimeServer::start().await;
    let model_err = ElevenLabsRealtimeModel::new(make_cfg(
        VoiceProvider::Elevenlabs,
        server_err.http_base_url(),
        server_err.ws_url("/v1/convai/realtime"),
        false,
    ));
    server_err.push_event(json!({
        "type": "error",
        "error": {
            "type": "invalid_request_error",
            "code": "invalid_audio_format",
            "message": "Unsupported sample rate"
        }
    }));
    let err = model_err
        .connect(&session_cfg, false)
        .await
        .err()
        .expect("expected pre-session.created error");
    let msg = err.to_string();
    assert!(msg.contains("invalid_audio_format"), "unexpected error: {msg}");
    assert!(msg.contains("Unsupported sample rate"), "unexpected error: {msg}");

    // 3. Pre-session.created WS close frames (4001 / 4003) surface close code & reason without double parens.
    for (code, reason) in [(4001u16, "expired client secret"), (4003u16, "realtime access denied")] {
        let server_close = MockRealtimeServer::start().await;
        let model_close = ElevenLabsRealtimeModel::new(make_cfg(
            VoiceProvider::Elevenlabs,
            server_close.http_base_url(),
            server_close.ws_url("/v1/convai/realtime"),
            false,
        ));
        server_close.close_ws_with_code(code, reason);
        let err = model_close
            .connect(&session_cfg, false)
            .await
            .err()
            .expect("expected close error before session.created");
        let msg = err.to_string();
        assert!(msg.contains(&code.to_string()), "missing code {code}: {msg}");
        assert!(msg.contains(reason), "missing reason {reason}: {msg}");
        assert!(!msg.contains("))"), "unexpected nested parens: {msg}");
    }
}

#[tokio::test]
async fn elevenlabs_interrupt_transcript_finalization_usage_errors_failed_status_and_close_codes() {
    use hypersession_voice::{ElevenLabsUsageMetadata, parse_elevenlabs_usage_metadata};

    // Unit check for usage metadata parser + cumulative add.
    let parsed = parse_elevenlabs_usage_metadata(&json!({
        "input_tokens": 420,
        "output_tokens": 130,
        "total_tokens": 800,
        "input_token_details": {
            "text_tokens": 220,
            "audio_tokens": 200,
            "cached_tokens": 100
        },
        "output_token_details": {
            "text_tokens": 30,
            "audio_tokens": 100
        }
    }));
    assert_eq!(
        parsed,
        ElevenLabsUsageMetadata {
            input_tokens: 420,
            input_text_tokens: 220,
            input_audio_tokens: 200,
            input_cached_tokens: 100,
            output_tokens: 130,
            output_text_tokens: 30,
            output_audio_tokens: 100,
            total_tokens: 800,
        }
    );
    let mut cum = ElevenLabsUsageMetadata::default();
    cum.add(&parsed);
    cum.add(&parsed);
    assert_eq!(cum.input_tokens, 840);
    assert_eq!(cum.input_cached_tokens, 200);
    assert_eq!(cum.output_audio_tokens, 200);
    assert_eq!(cum.total_tokens, 1600);

    let server = MockRealtimeServer::start().await;
    let model = ElevenLabsRealtimeModel::new(make_cfg(
        VoiceProvider::Elevenlabs,
        server.http_base_url(),
        server.ws_url("/v1/convai/realtime"),
        false,
    ));
    server.push_event(json!({
        "type": "session.created",
        "session": { "type": "realtime" }
    }));
    let mut session = model
        .connect(
            &SessionConfig {
                instructions: "Runtime checks.".into(),
                tools: Vec::new(),
            },
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::Connected {
            provider: VoiceProvider::Elevenlabs,
            resumed: false,
        })
    );

    // 1. Normal turn with .done + response.done does NOT emit duplicate AssistantTranscriptCompleted.
    server.push_event(json!({
        "type": "response.output_audio_transcript.delta",
        "delta": "Hello "
    }));
    server.push_event(json!({
        "type": "response.output_audio_transcript.delta",
        "delta": "world."
    }));
    server.push_event(json!({
        "type": "response.output_audio_transcript.done",
        "transcript": "Hello world."
    }));
    server.push_event(json!({
        "type": "response.done",
        "response": {
            "id": "r1",
            "status": "completed",
            "output": [{ "type": "message" }],
            "usage": {
                "input_tokens": 420,
                "output_tokens": 130,
                "total_tokens": 800,
                "input_token_details": {
                    "text_tokens": 220,
                    "audio_tokens": 200,
                    "cached_tokens": 100
                },
                "output_token_details": {
                    "text_tokens": 30,
                    "audio_tokens": 100
                }
            }
        }
    }));
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::AssistantTranscriptDelta {
            delta: "Hello ".into()
        })
    );
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::AssistantTranscriptDelta {
            delta: "world.".into()
        })
    );
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::AssistantTranscriptCompleted {
            transcript: "Hello world.".into()
        })
    );
    // used_tokens uses input + output (550), avoiding hidden reasoning inflation in total_tokens (800).
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::UsageUpdated {
            used_tokens: 550,
            limit_tokens: None,
            prompt_tokens: 420,
            response_tokens: 130,
            total_tokens: 800,
        })
    );
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::TurnBoundary {
            provider: VoiceProvider::Elevenlabs,
            response_id: Some("r1".into()),
        })
    );

    // 2. Empty .done transcript falls back to buffered deltas instead of dropping text;
    //    "usage": null must NOT emit a zero-token UsageUpdated.
    server.push_event(json!({
        "type": "response.created"
    }));
    server.push_event(json!({
        "type": "response.output_audio_transcript.delta",
        "delta": "Buffered fallback"
    }));
    server.push_event(json!({
        "type": "response.output_audio_transcript.done",
        "transcript": ""
    }));
    server.push_event(json!({
        "type": "response.done",
        "response": {
            "id": "r-null-usage",
            "status": "completed",
            "output": [{ "type": "message" }],
            "usage": null
        }
    }));
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::AssistantResponseStarted)
    );
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::AssistantTranscriptDelta {
            delta: "Buffered fallback".into()
        })
    );
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::AssistantTranscriptCompleted {
            transcript: "Buffered fallback".into()
        })
    );
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::TurnBoundary {
            provider: VoiceProvider::Elevenlabs,
            response_id: Some("r-null-usage".into()),
        })
    );

    // 3. Interrupted turn where output_audio_transcript.done is omitted finalizes on response.done.
    server.push_event(json!({
        "type": "response.output_audio_transcript.delta",
        "delta": "Partial "
    }));
    server.push_event(json!({
        "type": "response.output_audio_transcript.delta",
        "delta": "reply"
    }));
    server.push_event(json!({
        "type": "response.done",
        "response": {
            "id": "r2",
            "status": "cancelled",
            "output": [{ "type": "message" }],
            "usage": {
                "total_tokens": 250
            }
        }
    }));
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::AssistantTranscriptDelta {
            delta: "Partial ".into()
        })
    );
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::AssistantTranscriptDelta {
            delta: "reply".into()
        })
    );
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::AssistantTranscriptCompleted {
            transcript: "Partial reply".into()
        })
    );
    // Falls back to total_tokens when both input_tokens and output_tokens are 0.
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::UsageUpdated {
            used_tokens: 250,
            limit_tokens: None,
            prompt_tokens: 0,
            response_tokens: 0,
            total_tokens: 250,
        })
    );
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::TurnBoundary {
            provider: VoiceProvider::Elevenlabs,
            response_id: Some("r2".into()),
        })
    );

    // 4. Barge-in speech_started flushes pending assistant transcript once;
    //    subsequent .done AND response.done do NOT emit duplicates.
    server.push_event(json!({
        "type": "response.created"
    }));
    server.push_event(json!({
        "type": "response.output_audio_transcript.delta",
        "delta": "Cut off mid-sentence"
    }));
    server.push_event(json!({
        "type": "input_audio_buffer.speech_started"
    }));
    server.push_event(json!({
        "type": "response.output_audio_transcript.done",
        "transcript": "Cut off mid-sentence"
    }));
    server.push_event(json!({
        "type": "response.done",
        "response": {
            "id": "r3",
            "status": "cancelled",
            "output": []
        }
    }));
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::AssistantResponseStarted)
    );
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::AssistantTranscriptDelta {
            delta: "Cut off mid-sentence".into()
        })
    );
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::AssistantTranscriptCompleted {
            transcript: "Cut off mid-sentence".into()
        })
    );
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::SpeechStarted)
    );
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::TurnBoundary {
            provider: VoiceProvider::Elevenlabs,
            response_id: Some("r3".into()),
        })
    );

    // 5. Error frames preserve error.code and error.type (deduping when equal).
    server.push_event(json!({
        "type": "error",
        "error": {
            "type": "server_error",
            "code": "session_idle_timeout",
            "message": "Session timed out after inactivity"
        }
    }));
    server.push_event(json!({
        "type": "error",
        "error": {
            "type": "session_idle_timeout",
            "code": "session_idle_timeout",
            "message": "Idle timeout"
        }
    }));
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::Error {
            message: "[server_error/session_idle_timeout] Session timed out after inactivity".into(),
        })
    );
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::Error {
            message: "[session_idle_timeout] Idle timeout".into(),
        })
    );

    // 6. response.done with status == "failed" emits Error (handling nested error, error: null -> reason,
    //    and missing status_details) and does NOT emit TurnBoundary (so VoiceState::Error is preserved).
    server.push_event(json!({
        "type": "response.done",
        "response": {
            "id": "r-failed-obj",
            "status": "failed",
            "status_details": {
                "type": "failed",
                "error": {
                    "type": "server_error",
                    "code": "rate_limit_exceeded",
                    "message": "Too many requests"
                }
            },
            "output": []
        }
    }));
    server.push_event(json!({
        "type": "response.done",
        "response": {
            "id": "r-failed-reason",
            "status": "failed",
            "status_details": {
                "type": "failed",
                "error": null,
                "reason": "content_filter"
            },
            "output": []
        }
    }));
    server.push_event(json!({
        "type": "response.done",
        "response": {
            "id": "r-failed-empty",
            "status": "failed",
            "output": []
        }
    }));
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::Error {
            message: "response failed: [server_error/rate_limit_exceeded] Too many requests".into(),
        })
    );
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::Error {
            message: "response failed: content_filter".into(),
        })
    );
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::Error {
            message: "response failed: unknown failure".into(),
        })
    );

    // 7. Server WS close frame surfaces close code & reason in Disconnected.
    server.close_ws_with_code(1000, "max duration reached");
    assert_eq!(
        session.next_event().await.unwrap(),
        Some(ModelEvent::Disconnected {
            provider: VoiceProvider::Elevenlabs,
            reason: "closed by server (code 1000: max duration reached)".into(),
        })
    );
    assert_eq!(session.next_event().await.unwrap(), None);
}
