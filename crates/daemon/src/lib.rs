use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use hypersession_core::{
    AppConfig, AttentionItem, CtlRequest, CtlResponse, DaemonStatus, OrchestratorMessage, Store,
    VoiceProvider, VoiceState, Worker,
};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

const LOG_HISTORY_LIMIT: usize = 50;

#[derive(Debug, Error)]
pub enum DaemonError {
    #[error("another hypersession instance is already running on {0}")]
    AlreadyRunning(PathBuf),
    #[error("failed to connect to control socket {path}: {source}")]
    Connect {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("control socket I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("empty response from control socket")]
    EmptyResponse,
    #[error("invalid control protocol JSON: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone)]
pub struct RuntimeSnapshot {
    pub status: DaemonStatus,
    pub workers: Vec<Worker>,
    pub attention: Vec<AttentionItem>,
    pub messages: Vec<OrchestratorMessage>,
}

struct RuntimeState {
    voice_enabled: bool,
    provider: VoiceProvider,
    muted: bool,
    ptt_active: bool,
    aec_enabled: bool,
    voice_state: VoiceState,
}

pub struct DaemonRuntime {
    socket_path: PathBuf,
    store: Arc<Store>,
    state: Mutex<RuntimeState>,
    revision_tx: watch::Sender<u64>,
}

impl DaemonRuntime {
    pub fn new(config: &AppConfig, store: Arc<Store>) -> Self {
        let (revision_tx, _) = watch::channel(0u64);
        Self {
            socket_path: config.socket_path.clone(),
            store,
            state: Mutex::new(RuntimeState {
                voice_enabled: true,
                provider: config.voice_provider,
                muted: false,
                ptt_active: false,
                aec_enabled: true,
                voice_state: VoiceState::Standby,
            }),
            revision_tx,
        }
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.revision_tx.subscribe()
    }

    pub fn store(&self) -> &Arc<Store> {
        &self.store
    }

    pub fn handle_request(&self, req: CtlRequest) -> CtlResponse {
        let mut changed = false;
        let message = {
            let mut st = self.state.lock().expect("runtime state mutex poisoned");
            match req {
                CtlRequest::Status => Some("ok".to_string()),
                CtlRequest::Mute => {
                    st.muted = true;
                    changed = true;
                    Some("muted".to_string())
                }
                CtlRequest::Unmute => {
                    st.muted = false;
                    changed = true;
                    Some("unmuted".to_string())
                }
                CtlRequest::ToggleMute => {
                    st.muted = !st.muted;
                    changed = true;
                    Some(if st.muted { "muted" } else { "unmuted" }.to_string())
                }
                CtlRequest::PttDown => {
                    st.ptt_active = true;
                    if st.voice_enabled {
                        st.voice_state = VoiceState::Listening;
                    }
                    changed = true;
                    Some("ptt_down".to_string())
                }
                CtlRequest::PttUp => {
                    st.ptt_active = false;
                    if st.voice_enabled && st.voice_state == VoiceState::Listening {
                        st.voice_state = VoiceState::Standby;
                    }
                    changed = true;
                    Some("ptt_up".to_string())
                }
                CtlRequest::PttToggle => {
                    st.ptt_active = !st.ptt_active;
                    if st.voice_enabled {
                        st.voice_state = if st.ptt_active {
                            VoiceState::Listening
                        } else {
                            VoiceState::Standby
                        };
                    }
                    changed = true;
                    Some(if st.ptt_active { "ptt_down" } else { "ptt_up" }.to_string())
                }
                CtlRequest::ToggleVoice => {
                    st.voice_enabled = !st.voice_enabled;
                    if st.voice_enabled {
                        st.voice_state = VoiceState::Standby;
                    } else {
                        st.ptt_active = false;
                        st.voice_state = VoiceState::Off;
                    }
                    changed = true;
                    Some(
                        if st.voice_enabled {
                            "voice_on"
                        } else {
                            "voice_off"
                        }
                        .to_string(),
                    )
                }
                CtlRequest::SwitchProvider { provider } => {
                    let next = provider.unwrap_or_else(|| st.provider.other());
                    st.provider = next;
                    changed = true;
                    Some(format!("provider={}", next.as_str()))
                }
                CtlRequest::WorkerEvent { event } => {
                    // Placeholder accepted/acked until issue #7 wires Worker event ingestion.
                    debug!(?event, "received worker_event (placeholder ack)");
                    Some("worker_event_accepted".to_string())
                }
            }
        };

        if changed {
            self.revision_tx.send_modify(|rev| *rev += 1);
        }

        CtlResponse::Ok {
            message,
            status: Some(self.status()),
        }
    }

    pub fn status(&self) -> DaemonStatus {
        let st = self.state.lock().expect("runtime state mutex poisoned");
        let focused_worker_id = self.store.get_focus().unwrap_or(None);
        let worker_count = self.store.list_workers(false).map(|w| w.len()).unwrap_or(0);
        let attention_count = self.store.list_attention().map(|a| a.len()).unwrap_or(0);

        DaemonStatus {
            pid: std::process::id(),
            socket_path: self.socket_path.clone(),
            voice_state: st.voice_state,
            voice_enabled: st.voice_enabled,
            provider: st.provider,
            muted: st.muted,
            ptt_active: st.ptt_active,
            aec_enabled: st.aec_enabled,
            focused_worker_id,
            worker_count,
            attention_count,
        }
    }

    pub fn snapshot(&self) -> RuntimeSnapshot {
        let status = self.status();
        let workers = self.store.list_workers(false).unwrap_or_default();
        let attention = self.store.list_attention().unwrap_or_default();
        let messages = self
            .store
            .list_orchestrator_messages(LOG_HISTORY_LIMIT)
            .unwrap_or_default();
        RuntimeSnapshot {
            status,
            workers,
            attention,
            messages,
        }
    }
}

pub struct CtlServerHandle {
    socket_path: PathBuf,
    shutdown_tx: Option<watch::Sender<bool>>,
    task: Option<JoinHandle<()>>,
    unlinked: bool,
}

impl CtlServerHandle {
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
        self.cleanup_socket();
    }

    fn cleanup_socket(&mut self) {
        if !self.unlinked {
            if let Err(err) = std::fs::remove_file(&self.socket_path)
                && err.kind() != ErrorKind::NotFound
            {
                warn!(path = %self.socket_path.display(), %err, "failed to unlink control socket");
            }
            self.unlinked = true;
        }
    }
}

impl Drop for CtlServerHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        self.cleanup_socket();
    }
}

/// Binds the Unix control socket after checking for a live instance and
/// automatically unlinking any stale socket file on `ConnectionRefused`.
pub async fn start_ctl_server(
    socket_path: PathBuf,
    runtime: Arc<DaemonRuntime>,
) -> Result<CtlServerHandle, DaemonError> {
    if let Some(parent) = socket_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|source| DaemonError::Io {
            path: socket_path.clone(),
            source,
        })?;
    }

    if socket_path.exists() {
        match UnixStream::connect(&socket_path).await {
            Ok(_stream) => return Err(DaemonError::AlreadyRunning(socket_path)),
            Err(err)
                if err.kind() == ErrorKind::ConnectionRefused
                    || err.kind() == ErrorKind::NotFound =>
            {
                if let Err(rm_err) = std::fs::remove_file(&socket_path)
                    && rm_err.kind() != ErrorKind::NotFound
                {
                    return Err(DaemonError::Io {
                        path: socket_path,
                        source: rm_err,
                    });
                }
            }
            Err(source) => {
                return Err(DaemonError::Connect {
                    path: socket_path,
                    source,
                });
            }
        }
    }

    let listener = UnixListener::bind(&socket_path).map_err(|source| DaemonError::Io {
        path: socket_path.clone(),
        source,
    })?;

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                accept_res = listener.accept() => {
                    match accept_res {
                        Ok((stream, _addr)) => {
                            let rt = runtime.clone();
                            tokio::spawn(async move {
                                if let Err(err) = handle_connection(stream, rt).await {
                                    warn!(%err, "control socket client error");
                                }
                            });
                        }
                        Err(err) => {
                            warn!(%err, "control socket accept error");
                        }
                    }
                }
            }
        }
    });

    Ok(CtlServerHandle {
        socket_path,
        shutdown_tx: Some(shutdown_tx),
        task: Some(task),
        unlinked: false,
    })
}

async fn handle_connection(
    stream: UnixStream,
    runtime: Arc<DaemonRuntime>,
) -> Result<(), DaemonError> {
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();

    while let Some(line) = lines.next_line().await.map_err(|source| DaemonError::Io {
        path: runtime.socket_path.clone(),
        source,
    })? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<CtlRequest>(trimmed) {
            Ok(req) => runtime.handle_request(req),
            Err(err) => CtlResponse::Err {
                error: format!("invalid request: {err}"),
            },
        };
        let mut encoded = serde_json::to_string(&response)?;
        encoded.push('\n');
        writer
            .write_all(encoded.as_bytes())
            .await
            .map_err(|source| DaemonError::Io {
                path: runtime.socket_path.clone(),
                source,
            })?;
        writer.flush().await.map_err(|source| DaemonError::Io {
            path: runtime.socket_path.clone(),
            source,
        })?;
    }

    Ok(())
}

/// Sends a single NDJSON `CtlRequest` over the Unix control socket and reads the response line.
pub async fn send_ctl_request(
    socket_path: &Path,
    request: &CtlRequest,
) -> Result<CtlResponse, DaemonError> {
    let stream = UnixStream::connect(socket_path)
        .await
        .map_err(|source| DaemonError::Connect {
            path: socket_path.to_path_buf(),
            source,
        })?;

    let (reader, mut writer) = stream.into_split();
    let mut encoded = serde_json::to_string(request)?;
    encoded.push('\n');
    writer
        .write_all(encoded.as_bytes())
        .await
        .map_err(|source| DaemonError::Io {
            path: socket_path.to_path_buf(),
            source,
        })?;
    writer.flush().await.map_err(|source| DaemonError::Io {
        path: socket_path.to_path_buf(),
        source,
    })?;
    drop(writer);

    let mut line = String::new();
    let n = BufReader::new(reader)
        .read_line(&mut line)
        .await
        .map_err(|source| DaemonError::Io {
            path: socket_path.to_path_buf(),
            source,
        })?;
    if n == 0 {
        return Err(DaemonError::EmptyResponse);
    }
    Ok(serde_json::from_str(line.trim())?)
}
