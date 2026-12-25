use std::io;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::mpsc;

/// Maximum Native Messaging payload size enforced by Chrome when writing to the browser (1 MiB).
pub const MAX_NATIVE_MESSAGE_BYTES: usize = 1024 * 1024;

/// Default timeout for a daemon-to-extension bridge RPC request.
pub const DEFAULT_BRIDGE_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Short backoff between reconnect attempts when the daemon Unix socket is unavailable.
pub const DEFAULT_RECONNECT_BACKOFF: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BridgeAction {
    Open,
    List,
    Focus,
    Close,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeRequest {
    pub id: String,
    pub action: BridgeAction,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(rename = "newTab", skip_serializing_if = "Option::is_none")]
    pub new_tab: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reload: Option<bool>,
    #[serde(rename = "tabId", skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BridgeResponse {
    pub id: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Reads a single Chrome Native Messaging frame (4-byte little-endian `u32` length prefix
/// followed by payload bytes). Returns `Ok(None)` cleanly on EOF before a new frame starts.
pub async fn read_native_message<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> io::Result<Option<Vec<u8>>> {
    let mut len_buf = [0u8; 4];
    let mut offset = 0usize;
    while offset < 4 {
        let read = reader.read(&mut len_buf[offset..]).await?;
        if read == 0 {
            if offset == 0 {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated native messaging length header",
            ));
        }
        offset += read;
    }

    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_NATIVE_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("native messaging frame exceeds max size ({len} > {MAX_NATIVE_MESSAGE_BYTES})"),
        ));
    }

    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).await?;
    Ok(Some(payload))
}

/// Writes a single Chrome Native Messaging frame (4-byte little-endian `u32` length prefix
/// followed by payload bytes) and flushes the writer.
pub async fn write_native_message<W: AsyncWrite + Unpin>(
    writer: &mut W,
    payload: &[u8],
) -> io::Result<()> {
    if payload.len() > MAX_NATIVE_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "native messaging frame exceeds max size ({} > {MAX_NATIVE_MESSAGE_BYTES})",
                payload.len()
            ),
        ));
    }

    let len = payload.len() as u32;
    writer.write_all(&len.to_le_bytes()).await?;
    writer.write_all(payload).await?;
    writer.flush().await
}

fn compact_json_line(payload: &[u8]) -> io::Result<Vec<u8>> {
    let value: serde_json::Value = serde_json::from_slice(payload).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid JSON from Chrome native host stdin: {err}"),
        )
    })?;
    let mut bytes = serde_json::to_vec(&value).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("failed to serialize JSON line: {err}"),
        )
    })?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// Bridges Chrome Native Messaging stdio (4-byte LE length-prefixed JSON) to the daemon's
/// Unix domain socket (newline-delimited JSON).
///
/// Exits cleanly on stdin EOF. If the daemon socket is unavailable or drops, reconnects
/// with short backoff while keeping stdio open. Never writes anything except valid 4-byte
/// LE framed JSON messages to `stdout`.
pub async fn run_chrome_host_bridge<R, W>(
    socket_path: &Path,
    mut stdin: R,
    mut stdout: W,
) -> io::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send,
{
    let (stdin_tx, mut stdin_rx) = mpsc::channel::<io::Result<Option<Vec<u8>>>>(32);
    let stdin_task = tokio::spawn(async move {
        loop {
            match read_native_message(&mut stdin).await {
                Ok(Some(payload)) => {
                    if stdin_tx.send(Ok(Some(payload))).await.is_err() {
                        break;
                    }
                }
                Ok(None) => {
                    let _ = stdin_tx.send(Ok(None)).await;
                    break;
                }
                Err(err) => {
                    let _ = stdin_tx.send(Err(err)).await;
                    break;
                }
            }
        }
    });

    let result = run_bridge_loop(socket_path, &mut stdin_rx, &mut stdout).await;
    stdin_task.abort();
    result
}

async fn run_bridge_loop<W>(
    socket_path: &Path,
    stdin_rx: &mut mpsc::Receiver<io::Result<Option<Vec<u8>>>>,
    stdout: &mut W,
) -> io::Result<()>
where
    W: AsyncWrite + Unpin + Send,
{
    loop {
        let stream = tokio::select! {
            res = UnixStream::connect(socket_path) => match res {
                Ok(s) => s,
                Err(_) => {
                    let sleep = tokio::time::sleep(DEFAULT_RECONNECT_BACKOFF);
                    tokio::pin!(sleep);
                    tokio::select! {
                        _ = &mut sleep => continue,
                        msg = stdin_rx.recv() => match msg {
                            Some(Ok(Some(_))) => continue,
                            Some(Ok(None)) | None => return Ok(()),
                            Some(Err(err)) => return Err(err),
                        }
                    }
                }
            },
            msg = stdin_rx.recv() => match msg {
                Some(Ok(Some(_))) => continue,
                Some(Ok(None)) | None => return Ok(()),
                Some(Err(err)) => return Err(err),
            }
        };

        let (read_half, mut write_half) = stream.into_split();
        let mut lines = BufReader::new(read_half).lines();

        loop {
            tokio::select! {
                line_res = lines.next_line() => match line_res {
                    Ok(Some(line)) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if serde_json::from_str::<serde_json::Value>(trimmed).is_err() {
                            continue;
                        }
                        if let Err(err) = write_native_message(stdout, trimmed.as_bytes()).await {
                            if err.kind() == io::ErrorKind::BrokenPipe {
                                return Ok(());
                            }
                            return Err(err);
                        }
                    }
                    Ok(None) | Err(_) => {
                        // Daemon disconnected; wait briefly and reconnect while keeping stdio open.
                        tokio::time::sleep(DEFAULT_RECONNECT_BACKOFF).await;
                        break;
                    }
                },
                msg = stdin_rx.recv() => match msg {
                    Some(Ok(Some(payload))) => {
                        let line = match compact_json_line(&payload) {
                            Ok(bytes) => bytes,
                            Err(err) => {
                                tracing::warn!(%err, "ignoring invalid native messaging frame");
                                continue;
                            }
                        };
                        if write_half.write_all(&line).await.is_err() {
                            tokio::time::sleep(DEFAULT_RECONNECT_BACKOFF).await;
                            break;
                        }
                        if write_half.flush().await.is_err() {
                            tokio::time::sleep(DEFAULT_RECONNECT_BACKOFF).await;
                            break;
                        }
                    }
                    Some(Ok(None)) | None => return Ok(()),
                    Some(Err(err)) => return Err(err),
                }
            }
        }
    }
}
