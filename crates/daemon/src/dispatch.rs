use chrono::Utc;
use hypersession_core::{DispatchMode, TurnSource, Worker, WorkerCli, WorkerStatus};
use hypersession_terminal::{
    CliControlAction, TranscriptEntry, WorkerTarget, cancel_agy, cancel_omp, control_agy,
    control_omp, default_agy_transcript_path, default_omp_sessions_dir, dispatch_agy, dispatch_omp,
    read_transcript_tail, resolve_omp_transcript_path,
};

use crate::{DaemonError, DaemonRuntime};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerContext {
    Transcript {
        path: std::path::PathBuf,
        entries: Vec<TranscriptEntry>,
    },
    ScreenText {
        text: String,
    },
}

fn worker_target(worker: &Worker) -> WorkerTarget<'_> {
    WorkerTarget {
        pid: worker.pid,
        kitty_socket: worker.kitty_socket.as_deref(),
        kitty_window_id: worker.kitty_window_id,
    }
}

pub(crate) fn resolve_transcript_path(worker: &Worker) -> Option<std::path::PathBuf> {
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
            let home_dir = std::env::var_os("HOME").map(std::path::PathBuf::from);
            resolve_omp_transcript_path(
                &sessions_dir,
                cwd,
                worker.session_id.as_deref(),
                home_dir.as_deref(),
            )
        }
    }
}

impl DaemonRuntime {
    pub(crate) fn resolve_target_worker(&self, worker_id: Option<&str>) -> Result<Worker, DaemonError> {
        let target_id = match worker_id {
            Some(id) => id.to_string(),
            None => self
                .store()
                .get_focus()?
                .ok_or_else(|| DaemonError::WorkerNotFound("<focused>".to_string()))?,
        };
        self.store()
            .get_worker(&target_id)?
            .ok_or(DaemonError::WorkerNotFound(target_id))
    }

    /// Dispatches a message to a Worker (defaults to focused Worker).
    /// Marks `last_turn_source = Voice` and status `Running`, then delegates to the CLI adapter.
    pub async fn dispatch_to_worker(
        &self,
        worker_id: Option<&str>,
        message: &str,
        mode: DispatchMode,
    ) -> Result<Worker, DaemonError> {
        let mut worker = self.resolve_target_worker(worker_id)?;
        let target = worker_target(&worker);
        match worker.cli {
            WorkerCli::Omp => dispatch_omp(self.transport().as_ref(), target, message, mode).await?,
            WorkerCli::Agy => dispatch_agy(self.transport().as_ref(), target, message, mode).await?,
        }

        worker.last_turn_source = Some(TurnSource::Voice);
        worker.status = WorkerStatus::Running;
        worker.updated_at = Utc::now().to_rfc3339();
        self.store().upsert_worker(&worker)?;
        self.notify_changed();
        Ok(worker)
    }

    /// Cancels a running Worker turn (defaults to focused Worker).
    pub async fn cancel_worker(&self, worker_id: Option<&str>) -> Result<Worker, DaemonError> {
        let worker = self.resolve_target_worker(worker_id)?;
        let target = worker_target(&worker);
        match worker.cli {
            WorkerCli::Omp => cancel_omp(self.transport().as_ref(), target).await?,
            WorkerCli::Agy => cancel_agy(self.transport().as_ref(), target).await?,
        }
        Ok(worker)
    }

    /// Reads recent Worker context from the tail of its JSONL transcript,
    /// falling back to `TerminalTransport::get_text` when no transcript path exists yet.
    pub async fn read_worker_context(
        &self,
        worker_id: Option<&str>,
        max_turns: usize,
    ) -> Result<WorkerContext, DaemonError> {
        let worker = self.resolve_target_worker(worker_id)?;
        if let Some(path) = resolve_transcript_path(&worker) {
            let entries = read_transcript_tail(worker.cli, &path, max_turns).map_err(|err| {
                DaemonError::Io {
                    path: path.clone(),
                    source: err,
                }
            })?;
            return Ok(WorkerContext::Transcript { path, entries });
        }

        let (Some(sock), Some(wid)) = (&worker.kitty_socket, worker.kitty_window_id) else {
            return Err(DaemonError::Transport(
                hypersession_terminal::TransportError::SocketUnavailable(format!(
                    "no transcript or kitty target for worker {}",
                    worker.id
                )),
            ));
        };
        let lines = if max_turns == 0 { 100 } else { max_turns * 6 };
        let text = self.transport().get_text(sock, wid, lines).await?;
        Ok(WorkerContext::ScreenText { text })
    }

    /// Executes a CLI-native control action on a Worker (defaults to focused Worker).
    /// Updates stored `model` when `CliControlAction::SetModel` succeeds.
    pub async fn control_worker_cli(
        &self,
        worker_id: Option<&str>,
        action: CliControlAction,
    ) -> Result<Worker, DaemonError> {
        let mut worker = self.resolve_target_worker(worker_id)?;
        let target = worker_target(&worker);
        match worker.cli {
            WorkerCli::Omp => control_omp(self.transport().as_ref(), target, &action).await?,
            WorkerCli::Agy => control_agy(self.transport().as_ref(), target, &action).await?,
        }

        if let CliControlAction::SetModel(model) = action {
            worker.model = Some(model);
            worker.updated_at = Utc::now().to_rfc3339();
            self.store().upsert_worker(&worker)?;
            self.notify_changed();
        }
        Ok(worker)
    }
}
