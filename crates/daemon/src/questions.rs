use chrono::Utc;
use hypersession_core::{TurnSource, Worker, WorkerCli, WorkerStatus};
use hypersession_terminal::{
    AnswerQuestionResult, WorkerTarget, answer_agy_question, answer_omp_question,
};

use crate::{DaemonError, DaemonRuntime};

fn resolve_question_worker(
    runtime: &DaemonRuntime,
    worker_id: Option<&str>,
) -> Result<Worker, DaemonError> {
    if let Some(id) = worker_id {
        let worker = runtime
            .store()
            .get_worker(id)?
            .ok_or_else(|| DaemonError::WorkerNotFound(id.to_string()))?;
        if worker.status != WorkerStatus::NeedsInput || worker.pending_question.is_none() {
            return Err(DaemonError::WorkerNotAwaitingInput(worker.id));
        }
        return Ok(worker);
    }

    if let Some(focused_id) = runtime.store().get_focus()?
        && let Some(focused) = runtime.store().get_worker(&focused_id)?
        && focused.status == WorkerStatus::NeedsInput
        && focused.pending_question.is_some()
    {
        return Ok(focused);
    }

    let waiting: Vec<Worker> = runtime
        .store()
        .list_workers(false)?
        .into_iter()
        .filter(|w| w.status == WorkerStatus::NeedsInput && w.pending_question.is_some())
        .collect();

    if waiting.len() == 1 {
        return Ok(waiting.into_iter().next().expect("checked len == 1"));
    }

    if waiting.is_empty() {
        let label = runtime
            .store()
            .get_focus()?
            .unwrap_or_else(|| "<none>".to_string());
        return Err(DaemonError::WorkerNotAwaitingInput(label));
    }

    Err(DaemonError::WorkerNotAwaitingInput(
        "multiple workers are awaiting input; specify worker_id".to_string(),
    ))
}

impl DaemonRuntime {
    /// Answers a structured clarifying question (`agy` `ask_question` or `omp` `ask`)
    /// on a `needs_input` Worker.
    ///
    /// When `worker_id` is `None`, prefers the focused Worker if it has a pending question,
    /// otherwise falls back to the sole `needs_input` Worker.
    pub async fn answer_worker_question(
        &self,
        worker_id: Option<&str>,
        answer: &str,
    ) -> Result<(Worker, AnswerQuestionResult), DaemonError> {
        let mut worker = resolve_question_worker(self, worker_id)?;
        let question = worker
            .pending_question
            .clone()
            .ok_or_else(|| DaemonError::WorkerNotAwaitingInput(worker.id.clone()))?;

        let target = WorkerTarget {
            pid: worker.pid,
            kitty_socket: worker.kitty_socket.as_deref(),
            kitty_window_id: worker.kitty_window_id,
        };

        let result = match worker.cli {
            WorkerCli::Agy => {
                answer_agy_question(self.transport().as_ref(), target, &question, answer).await?
            }
            WorkerCli::Omp => {
                answer_omp_question(self.transport().as_ref(), target, &question, answer).await?
            }
        };

        worker.pending_question = None;
        worker.needs_from_user = None;
        worker.status = WorkerStatus::Running;
        worker.last_turn_source = Some(TurnSource::Voice);
        worker.updated_at = Utc::now().to_rfc3339();
        self.store().upsert_worker(&worker)?;
        let _ = self.store().remove_attention_for_worker(&worker.id)?;
        self.notify_changed();

        Ok((worker, result))
    }
}
