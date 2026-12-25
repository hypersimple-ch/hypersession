use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use hypersession_core::{DispatchMode, PendingQuestion, Worker, WorkerCli};
use tracing::{debug, warn};

use crate::adapters::{
    CliControlAction, WorkerTarget, cancel_agy, cancel_omp, control_agy, control_omp, dispatch_agy,
    dispatch_omp,
};
use crate::discovery::{DiscoveredWorker, DiscoveryPaths, discover_workers};
use crate::installer::{default_agy_settings_path, ensure_agy_workspace_trusted};
use crate::proc::is_pid_alive_with_start_time;
use crate::questions::{AnswerQuestionResult, answer_agy_question, answer_omp_question};
use crate::skills::{SkillEntry, SkillSearchPaths, discover_skills};
use crate::transcripts::{
    TranscriptEntry, default_agy_transcript_path, default_omp_sessions_dir, read_transcript_tail,
    resolve_omp_transcript_path,
};
use crate::transport::{KittyWindowInfo, OmpIpcRequest, TerminalTransport, TransportError};

/// Recent Worker context returned by `WorkerBackend::read_context`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerContext {
    Transcript {
        path: PathBuf,
        entries: Vec<TranscriptEntry>,
    },
    ScreenText {
        text: String,
    },
}

/// Request payload for spawning a new Worker through a `WorkerBackend`.
#[derive(Debug, Clone)]
pub struct SpawnWorkerRequest {
    pub cli: WorkerCli,
    pub cwd: PathBuf,
    pub name: Option<String>,
    pub model: Option<String>,
    pub prompt: Option<String>,
}

/// Backend handle metadata produced when spawning a new Worker.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpawnedWorkerHandle {
    pub pid: u32,
    pub proc_start_time: Option<u64>,
    pub kitty_socket: Option<String>,
    pub kitty_window_id: Option<u64>,
    pub session_id: Option<String>,
    pub transcript_path: Option<PathBuf>,
}

/// Discovery and liveness metadata returned for a single reconciliation pass.
#[derive(Debug, Clone, Default)]
pub struct WorkerLivenessReport {
    pub discovered: Vec<DiscoveredWorker>,
    /// IDs from the provided `existing` Workers that are confirmed dead
    /// (e.g., exited process, reused PID, or closed host window).
    pub dead_worker_ids: Vec<String>,
}

/// Async seam separating the Worker control plane from Kitty and CLI-specific mechanics.
#[async_trait::async_trait]
pub trait WorkerBackend: Send + Sync {
    async fn discover_for_reconcile(
        &self,
        existing: &[Worker],
    ) -> Result<WorkerLivenessReport, TransportError>;

    async fn spawn_worker(
        &self,
        request: &SpawnWorkerRequest,
    ) -> Result<SpawnedWorkerHandle, TransportError>;

    async fn dispatch(
        &self,
        worker: &Worker,
        message: &str,
        mode: DispatchMode,
    ) -> Result<(), TransportError>;

    async fn list_skills(&self, _worker: &Worker) -> Result<Vec<SkillEntry>, TransportError> {
        Ok(Vec::new())
    }

    async fn dispatch_slash_command(
        &self,
        worker: &Worker,
        command_text: &str,
        mode: DispatchMode,
    ) -> Result<(), TransportError> {
        self.dispatch(worker, command_text, mode).await
    }

    async fn answer_question(
        &self,
        worker: &Worker,
        question: &PendingQuestion,
        answer: &str,
    ) -> Result<AnswerQuestionResult, TransportError>;

    async fn cancel(&self, worker: &Worker) -> Result<(), TransportError>;

    async fn control(
        &self,
        worker: &Worker,
        action: &CliControlAction,
    ) -> Result<(), TransportError>;

    async fn list_models(&self, workers: &[Worker]) -> Result<Vec<String>, TransportError>;

    async fn read_context(
        &self,
        worker: &Worker,
        max_turns: usize,
    ) -> Result<WorkerContext, TransportError>;

    /// Optional visual presentation for logical Focus (e.g., focusing a Kitty window).
    /// Implementations without a visual surface succeed as a no-op.
    async fn present_worker(&self, worker: &Worker) -> Result<(), TransportError>;

    /// Optional teardown of the Worker's underlying session/window when archived.
    /// Implementations without a managed surface succeed as a no-op.
    async fn close_worker(&self, worker: &Worker) -> Result<(), TransportError>;

    /// Optional check for whether the Worker's UI surface currently has user focus
    /// (used for ADR-0003 silent keyboard-completion routing).
    async fn is_worker_focused(&self, worker: &Worker) -> Option<bool>;
}

fn worker_target(worker: &Worker) -> WorkerTarget<'_> {
    WorkerTarget {
        pid: worker.pid,
        kitty_socket: worker.kitty_socket.as_deref(),
        kitty_window_id: worker.kitty_window_id,
    }
}

fn build_worker_command(
    cli: WorkerCli,
    model: Option<&str>,
    prompt: Option<&str>,
) -> Vec<String> {
    let mut cmd = vec![cli.as_str().to_string()];
    if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
        cmd.push("--model".to_string());
        cmd.push(m.to_string());
    }
    if let Some(p) = prompt.map(str::trim).filter(|s| !s.is_empty()) {
        match cli {
            WorkerCli::Agy => {
                cmd.push("--prompt-interactive".to_string());
                cmd.push(p.to_string());
            }
            WorkerCli::Omp => {
                cmd.push(p.to_string());
            }
        }
    }
    cmd
}

/// Resolves the JSONL transcript file path for an `agy` or `omp` Worker if it exists.
pub fn resolve_transcript_path(worker: &Worker) -> Option<PathBuf> {
    if let Some(path) = &worker.transcript_path
        && path.is_file()
    {
        return Some(path.clone());
    }
    match worker.cli {
        WorkerCli::Agy => {
            let conv_id = worker.session_id.as_deref()?;
            let path = default_agy_transcript_path(conv_id)?;
            path.is_file().then_some(path)
        }
        WorkerCli::Omp => {
            let sessions_dir = default_omp_sessions_dir()?;
            let cwd = worker.worktree_path.as_deref().unwrap_or(&worker.repo_path);
            let home_dir = std::env::var_os("HOME").map(PathBuf::from);
            resolve_omp_transcript_path(
                &sessions_dir,
                cwd,
                worker.session_id.as_deref(),
                home_dir.as_deref(),
            )
        }
    }
}

/// `WorkerBackend` adapter for Kitty-hosted `omp` and `agy` CLI Workers over `TerminalTransport`.
pub struct KittyWorkerBackend {
    transport: Arc<dyn TerminalTransport>,
    discovery_paths: DiscoveryPaths,
    agy_settings_path: Option<PathBuf>,
    skill_paths: SkillSearchPaths,
}

impl KittyWorkerBackend {
    pub fn new(transport: Arc<dyn TerminalTransport>, discovery_paths: DiscoveryPaths) -> Self {
        Self {
            transport,
            discovery_paths,
            agy_settings_path: default_agy_settings_path(),
            skill_paths: SkillSearchPaths::default_paths(),
        }
    }

    /// Overrides the AGY `settings.json` path used to auto-trust new Worker workspaces.
    /// Pass `None` to disable automatic `trustedWorkspaces` updates.
    pub fn with_agy_settings_path(mut self, path: Option<PathBuf>) -> Self {
        self.agy_settings_path = path;
        self
    }

    /// Overrides the search paths used when discovering CLI skills and custom commands.
    pub fn with_skill_paths(mut self, paths: SkillSearchPaths) -> Self {
        self.skill_paths = paths;
        self
    }

    pub fn transport(&self) -> &Arc<dyn TerminalTransport> {
        &self.transport
    }

    pub fn discovery_paths(&self) -> &DiscoveryPaths {
        &self.discovery_paths
    }
}

#[async_trait::async_trait]
impl WorkerBackend for KittyWorkerBackend {
    async fn discover_for_reconcile(
        &self,
        existing: &[Worker],
    ) -> Result<WorkerLivenessReport, TransportError> {
        let sockets = match self.transport.discover_sockets().await {
            Ok(s) => s,
            Err(err) => {
                warn!(%err, "kitty socket discovery failed during reconciliation");
                Vec::new()
            }
        };

        let mut kitty_windows: Vec<KittyWindowInfo> = Vec::new();
        let mut reachable_sockets = HashSet::new();
        for sock in &sockets {
            match self.transport.list_windows(sock).await {
                Ok(wins) => {
                    reachable_sockets.insert(sock.clone());
                    kitty_windows.extend(wins);
                }
                Err(err) => {
                    debug!(socket = %sock, %err, "skipping unreachable kitty socket during reconciliation");
                }
            }
        }

        let is_window_closed = |socket: &Option<String>, window_id: Option<u64>| match (
            socket,
            window_id,
        ) {
            (Some(sock), Some(wid)) if reachable_sockets.contains(sock) => !kitty_windows
                .iter()
                .any(|w| w.socket == *sock && w.window_id == wid),
            _ => false,
        };

        let discovered = discover_workers(&self.discovery_paths, &kitty_windows)
            .into_iter()
            .filter(|item| !is_window_closed(&item.kitty_socket, item.kitty_window_id))
            .collect();

        let mut dead_worker_ids = Vec::new();
        for current in existing {
            let pid_alive = is_pid_alive_with_start_time(
                &self.discovery_paths.proc_root,
                current.pid,
                current.proc_start_time,
            );
            let window_closed = is_window_closed(&current.kitty_socket, current.kitty_window_id);
            if !pid_alive || window_closed {
                dead_worker_ids.push(current.id.clone());
            }
        }

        Ok(WorkerLivenessReport {
            discovered,
            dead_worker_ids,
        })
    }

    async fn spawn_worker(
        &self,
        request: &SpawnWorkerRequest,
    ) -> Result<SpawnedWorkerHandle, TransportError> {
        if request.cli == WorkerCli::Agy
            && let Some(settings_path) = &self.agy_settings_path
        {
            match ensure_agy_workspace_trusted(settings_path, &request.cwd) {
                Ok(true) => {
                    debug!(
                        cwd = %request.cwd.display(),
                        settings = %settings_path.display(),
                        "added workspace to agy trustedWorkspaces"
                    );
                }
                Ok(false) => {}
                Err(err) => {
                    warn!(
                        %err,
                        cwd = %request.cwd.display(),
                        settings = %settings_path.display(),
                        "failed to auto-trust workspace in agy settings.json"
                    );
                }
            }
        }

        let sockets = self.transport.discover_sockets().await?;
        let socket = sockets.into_iter().next().ok_or_else(|| {
            TransportError::SocketUnavailable("no kitty socket found".to_string())
        })?;

        let cmd = build_worker_command(
            request.cli,
            request.model.as_deref(),
            request.prompt.as_deref(),
        );
        let window_id = self
            .transport
            .launch_tab(&socket, &request.cwd, request.name.as_deref(), &cmd)
            .await?;

        // Best-effort lookup of the spawned foreground process PID from Kitty.
        let pid = self
            .transport
            .list_windows(&socket)
            .await
            .ok()
            .and_then(|wins| {
                wins.into_iter()
                    .find(|w| w.window_id == window_id)
                    .map(|w| {
                        w.foreground_processes
                            .iter()
                            .find(|fp| {
                                fp.cmdline
                                    .first()
                                    .and_then(|c| Path::new(c).file_name())
                                    .is_some_and(|n| n.to_string_lossy() == request.cli.as_str())
                            })
                            .map(|fp| fp.pid)
                            .unwrap_or(w.pid)
                    })
            })
            .unwrap_or(0);

        Ok(SpawnedWorkerHandle {
            pid,
            proc_start_time: None,
            kitty_socket: Some(socket),
            kitty_window_id: Some(window_id),
            session_id: None,
            transcript_path: None,
        })
    }

    async fn dispatch(
        &self,
        worker: &Worker,
        message: &str,
        mode: DispatchMode,
    ) -> Result<(), TransportError> {
        let target = worker_target(worker);
        match worker.cli {
            WorkerCli::Omp => dispatch_omp(self.transport.as_ref(), target, message, mode).await,
            WorkerCli::Agy => dispatch_agy(self.transport.as_ref(), target, message, mode).await,
        }
    }

    async fn list_skills(&self, worker: &Worker) -> Result<Vec<SkillEntry>, TransportError> {
        let cwd = worker.worktree_path.as_deref().unwrap_or(&worker.repo_path);
        Ok(discover_skills(worker.cli, cwd, &self.skill_paths))
    }

    async fn dispatch_slash_command(
        &self,
        worker: &Worker,
        command_text: &str,
        mode: DispatchMode,
    ) -> Result<(), TransportError> {
        crate::adapters::dispatch_slash_command(
            self.transport.as_ref(),
            worker_target(worker),
            command_text,
            mode,
        )
        .await
    }

    async fn answer_question(
        &self,
        worker: &Worker,
        question: &PendingQuestion,
        answer: &str,
    ) -> Result<AnswerQuestionResult, TransportError> {
        let target = worker_target(worker);
        match worker.cli {
            WorkerCli::Agy => {
                answer_agy_question(self.transport.as_ref(), target, question, answer).await
            }
            WorkerCli::Omp => {
                answer_omp_question(self.transport.as_ref(), target, question, answer).await
            }
        }
    }

    async fn cancel(&self, worker: &Worker) -> Result<(), TransportError> {
        let target = worker_target(worker);
        match worker.cli {
            WorkerCli::Omp => cancel_omp(self.transport.as_ref(), target).await,
            WorkerCli::Agy => cancel_agy(self.transport.as_ref(), target).await,
        }
    }

    async fn control(
        &self,
        worker: &Worker,
        action: &CliControlAction,
    ) -> Result<(), TransportError> {
        let target = worker_target(worker);
        match worker.cli {
            WorkerCli::Omp => control_omp(self.transport.as_ref(), target, action).await,
            WorkerCli::Agy => control_agy(self.transport.as_ref(), target, action).await,
        }
    }

    async fn list_models(&self, workers: &[Worker]) -> Result<Vec<String>, TransportError> {
        let mut models = Vec::new();
        for worker in workers
            .iter()
            .filter(|w| w.cli == WorkerCli::Omp && w.pid > 0)
        {
            if let Ok(resp) = self
                .transport
                .omp_ipc_request(worker.pid, &OmpIpcRequest::ListModels)
                .await
                && resp.ok
                && let Some(found) = resp.models
            {
                for model in found {
                    let trimmed = model.trim();
                    if !trimmed.is_empty() {
                        models.push(trimmed.to_string());
                    }
                }
            }
        }
        Ok(models)
    }

    async fn read_context(
        &self,
        worker: &Worker,
        max_turns: usize,
    ) -> Result<WorkerContext, TransportError> {
        if let Some(path) = resolve_transcript_path(worker) {
            let entries = read_transcript_tail(worker.cli, &path, max_turns).map_err(|err| {
                TransportError::Other(format!(
                    "failed to read transcript {}: {err}",
                    path.display()
                ))
            })?;
            return Ok(WorkerContext::Transcript { path, entries });
        }

        let (Some(sock), Some(wid)) = (&worker.kitty_socket, worker.kitty_window_id) else {
            return Err(TransportError::SocketUnavailable(format!(
                "no transcript or kitty target for worker {}",
                worker.id
            )));
        };
        let lines = if max_turns == 0 { 100 } else { max_turns * 6 };
        let text = self.transport.get_text(sock, wid, lines).await?;
        Ok(WorkerContext::ScreenText { text })
    }

    async fn present_worker(&self, worker: &Worker) -> Result<(), TransportError> {
        if let (Some(sock), Some(wid)) = (&worker.kitty_socket, worker.kitty_window_id) {
            self.transport.focus_window(sock, wid).await?;
        }
        Ok(())
    }

    async fn close_worker(&self, worker: &Worker) -> Result<(), TransportError> {
        if let (Some(sock), Some(wid)) = (&worker.kitty_socket, worker.kitty_window_id) {
            match self.transport.close_window(sock, wid).await {
                Ok(())
                | Err(TransportError::WindowClosed { .. })
                | Err(TransportError::SocketUnavailable(_)) => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    async fn is_worker_focused(&self, worker: &Worker) -> Option<bool> {
        let (Some(sock), Some(wid)) = (&worker.kitty_socket, worker.kitty_window_id) else {
            return None;
        };
        let windows = self.transport.list_windows(sock).await.ok()?;
        windows
            .into_iter()
            .find(|w| w.window_id == wid)
            .map(|w| w.is_focused)
    }
}
