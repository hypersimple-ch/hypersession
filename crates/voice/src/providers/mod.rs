pub mod elevenlabs;
pub mod gemini;
pub mod openai;

use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

use crate::realtime::{ClientSecret, VoiceError};

pub use elevenlabs::{
    ElevenLabsRealtimeModel, ElevenLabsRealtimeSession, ElevenLabsUsageMetadata,
    parse_elevenlabs_usage_metadata,
};
pub use gemini::{
    GeminiLiveModel, GeminiLiveSession, GeminiUsageMetadata, parse_gemini_usage_metadata,
};
pub use openai::{OpenAiRealtimeModel, OpenAiRealtimeSession};

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;
type WsWriter = SplitSink<WsStream, Message>;
type WsReader = SplitStream<WsStream>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WsCloseInfo {
    pub code: u16,
    pub reason: String,
}

impl WsCloseInfo {
    pub(crate) fn format_reason(close: Option<&Self>) -> String {
        match close {
            Some(info) => {
                let reason = info.reason.trim();
                if reason.is_empty() {
                    format!("closed by server (code {})", info.code)
                } else {
                    format!("closed by server (code {}: {})", info.code, reason)
                }
            }
            None => "closed by server".to_string(),
        }
    }
}

#[derive(Debug)]
pub(crate) enum WsIncoming {
    Json(Value),
    Closed(Option<WsCloseInfo>),
}

pub(crate) fn json_u64(value: &Value, key: &str) -> u64 {
    match value.get(key) {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<u64>().unwrap_or(0),
        _ => 0,
    }
}

/// Minimal shared WebSocket JSON frame transport used by isolated provider adapters.
/// Contains no provider protocol logic, no SQLite access, and no Orchestrator prompts.
pub(crate) struct WsJsonStream {
    writer: WsWriter,
    reader: WsReader,
}

impl WsJsonStream {
    pub(crate) async fn connect(
        request: impl IntoClientRequest + Unpin,
    ) -> Result<Self, VoiceError> {
        let (stream, _resp) = connect_async(request)
            .await
            .map_err(|e| VoiceError::WebSocket(e.to_string()))?;
        let (writer, reader) = stream.split();
        Ok(Self { writer, reader })
    }

    pub(crate) async fn send_json(&mut self, value: &Value) -> Result<(), VoiceError> {
        let text = serde_json::to_string(value)?;
        self.writer
            .send(Message::Text(text.into()))
            .await
            .map_err(|e| VoiceError::WebSocket(e.to_string()))
    }

    pub(crate) async fn recv_json(&mut self) -> Result<WsIncoming, VoiceError> {
        loop {
            match self.reader.next().await {
                Some(Ok(Message::Text(text))) => {
                    let val: Value = serde_json::from_str(&text)?;
                    return Ok(WsIncoming::Json(val));
                }
                Some(Ok(Message::Binary(bytes))) => {
                    let val: Value = serde_json::from_slice(&bytes)?;
                    return Ok(WsIncoming::Json(val));
                }
                Some(Ok(Message::Ping(data))) => {
                    let _ = self.writer.send(Message::Pong(data)).await;
                }
                Some(Ok(Message::Close(Some(frame)))) => {
                    return Ok(WsIncoming::Closed(Some(WsCloseInfo {
                        code: u16::from(frame.code),
                        reason: frame.reason.to_string(),
                    })));
                }
                Some(Ok(Message::Close(None))) | None => return Ok(WsIncoming::Closed(None)),
                Some(Ok(_)) => continue,
                Some(Err(e)) => return Err(VoiceError::WebSocket(e.to_string())),
            }
        }
    }

    pub(crate) async fn close(&mut self) -> Result<(), VoiceError> {
        self.writer
            .send(Message::Close(None))
            .await
            .map_err(|e| VoiceError::WebSocket(e.to_string()))
    }
}

/// Parses an ephemeral client secret response body returned by OpenAI or ElevenLabs.
pub(crate) fn parse_client_secret_response(text: &str) -> Result<ClientSecret, VoiceError> {
    let payload: Value = serde_json::from_str(text)
        .map_err(|e| VoiceError::InvalidClientSecretResponse(e.to_string()))?;

    let value = payload
        .get("value")
        .and_then(Value::as_str)
        .or_else(|| {
            payload
                .get("client_secret")
                .and_then(|cs| cs.get("value"))
                .and_then(Value::as_str)
        })
        .map(str::to_string)
        .ok_or_else(|| {
            VoiceError::InvalidClientSecretResponse("missing 'value' or 'client_secret.value'".into())
        })?;

    let expires_at = payload
        .get("expires_at")
        .and_then(Value::as_u64)
        .or_else(|| {
            payload
                .get("client_secret")
                .and_then(|cs| cs.get("expires_at"))
                .and_then(Value::as_u64)
        });

    Ok(ClientSecret { value, expires_at })
}
