use chrono::Utc;
use hypersession_core::{DispatchMode, TurnSource, Worker, WorkerCli, WorkerStatus};
use hypersession_terminal::{
    CliControlAction, SkillEntry, SkillMatchOutcome, format_skill_invocation, match_skill,
};
use serde::{Deserialize, Serialize};

pub use hypersession_terminal::WorkerContext;

use crate::{DaemonError, DaemonRuntime};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillSuggestion {
    pub name: String,
    pub slash_command: String,
}

impl From<SkillEntry> for SkillSuggestion {
    fn from(entry: SkillEntry) -> Self {
        Self {
            name: entry.name,
            slash_command: entry.slash_command,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CallSkillResult {
    Dispatched {
        worker: Box<Worker>,
        skill: String,
        #[serde(rename = "slashCommand")]
        slash_command: String,
        #[serde(rename = "dispatchedText")]
        dispatched_text: String,
        mode: DispatchMode,
    },
    Ambiguous {
        #[serde(rename = "workerId")]
        worker_id: String,
        cli: WorkerCli,
        query: String,
        suggestions: Vec<SkillSuggestion>,
    },
    NotFound {
        #[serde(rename = "workerId")]
        worker_id: String,
        cli: WorkerCli,
        query: String,
        suggestions: Vec<SkillSuggestion>,
    },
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

    /// Resolves a CLI skill or custom slash command by name for a Worker (defaults to Focus)
    /// and dispatches it via slash-command delivery when uniquely matched.
    /// Returns close suggestions without dispatching when ambiguous or not found.
    pub async fn call_skill(
        &self,
        worker_id: Option<&str>,
        skill_query: &str,
        prompt: Option<&str>,
        mode: DispatchMode,
    ) -> Result<CallSkillResult, DaemonError> {
        let mut worker = self.resolve_target_worker(worker_id)?;
        let skills = self.backend().list_skills(&worker).await?;

        match match_skill(skill_query, &skills) {
            SkillMatchOutcome::Matched { entry, .. } => {
                let dispatched_text = format_skill_invocation(&entry, prompt);
                self.backend()
                    .dispatch_slash_command(&worker, &dispatched_text, mode)
                    .await?;

                worker.last_turn_source = Some(TurnSource::Voice);
                worker.status = WorkerStatus::Running;
                worker.updated_at = Utc::now().to_rfc3339();
                self.store().upsert_worker(&worker)?;
                self.notify_changed();

                Ok(CallSkillResult::Dispatched {
                    worker: Box::new(worker),
                    skill: entry.name,
                    slash_command: entry.slash_command,
                    dispatched_text,
                    mode,
                })
            }
            SkillMatchOutcome::Ambiguous { suggestions } => Ok(CallSkillResult::Ambiguous {
                worker_id: worker.id,
                cli: worker.cli,
                query: skill_query.to_string(),
                suggestions: suggestions.into_iter().map(SkillSuggestion::from).collect(),
            }),
            SkillMatchOutcome::NotFound { suggestions } => Ok(CallSkillResult::NotFound {
                worker_id: worker.id,
                cli: worker.cli,
                query: skill_query.to_string(),
                suggestions: suggestions.into_iter().map(SkillSuggestion::from).collect(),
            }),
        }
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
