use chrono::Utc;
use hypersession_core::{DispatchMode, TurnSource, Worker, WorkerStatus};
use hypersession_terminal::CliControlAction;

pub use hypersession_terminal::WorkerContext;

use crate::{DaemonError, DaemonRuntime};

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
    /// Marks `last_turn_source = Voice` and status `Running`, then delegates to the backend.
    pub async fn dispatch_to_worker(
        &self,
        worker_id: Option<&str>,
        message: &str,
        mode: DispatchMode,
    ) -> Result<Worker, DaemonError> {
        let mut worker = self.resolve_target_worker(worker_id)?;
        self.backend().dispatch(&worker, message, mode).await?;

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
        self.backend().cancel(&worker).await?;
        Ok(worker)
    }

    /// Reads recent Worker context via the `WorkerBackend` seam.
    pub async fn read_worker_context(
        &self,
        worker_id: Option<&str>,
        max_turns: usize,
    ) -> Result<WorkerContext, DaemonError> {
        let worker = self.resolve_target_worker(worker_id)?;
        Ok(self.backend().read_context(&worker, max_turns).await?)
    }

    /// Executes a CLI-native control action on a Worker (defaults to focused Worker).
    /// Updates stored `model` when `CliControlAction::SetModel` succeeds.
    pub async fn control_worker_cli(
        &self,
        worker_id: Option<&str>,
        action: CliControlAction,
    ) -> Result<Worker, DaemonError> {
        let mut worker = self.resolve_target_worker(worker_id)?;
        self.backend().control(&worker, &action).await?;

        if let CliControlAction::SetModel(model) = action {
            worker.model = Some(model);
            worker.updated_at = Utc::now().to_rfc3339();
            self.store().upsert_worker(&worker)?;
            self.notify_changed();
        }
        Ok(worker)
    }
}
