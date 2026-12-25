use chrono::Utc;
use hypersession_core::{DispatchMode, TurnSource, Worker, WorkerCli, WorkerStatus};
use hypersession_terminal::{
    AnswerQuestionResult, CliControlAction, SkillEntry, SkillMatchOutcome,
    format_skill_invocation, is_other_option, match_skill,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchResult {
    pub worker: Worker,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer_delivery: Option<AnswerQuestionResult>,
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

    /// Resolves a target Worker by optional exact ID, exact live name, unique
    /// live substring, or current Focus when omitted/blank.
    pub fn find_target_worker(&self, worker_id: Option<&str>) -> Option<Worker> {
        let trimmed = worker_id.map(str::trim).filter(|s| !s.is_empty());
        let Some(query) = trimmed else {
            return self.resolve_target_worker(None).ok();
        };
        if let Ok(Some(exact)) = self.store().get_worker(query) {
            return Some(exact);
        }
        let lower = query.to_lowercase();
        let workers = self.store().list_workers(false).ok()?;
        if let Some(w) = workers.iter().find(|w| w.name.to_lowercase() == lower) {
            return Some(w.clone());
        }
        let mut matches = workers.into_iter().filter(|w| {
            w.id.to_lowercase().contains(&lower) || w.name.to_lowercase().contains(&lower)
        });
        let first = matches.next()?;
        if matches.next().is_some() {
            None
        } else {
            Some(first)
        }
    }

    /// Dispatches a message to a Worker (defaults to focused Worker).
    /// Marks `last_turn_source = Voice` and status `Running`, then delegates to the backend.
    ///
    /// When the target Worker is in `status == NeedsInput` with a `pending_question` and
    /// `mode != DispatchMode::Interrupt`, routes through `backend().answer_question(...)`
    /// so TUI options and free-text replies are delivered properly.
    pub async fn dispatch_to_worker(
        &self,
        worker_id: Option<&str>,
        message: &str,
        mode: DispatchMode,
    ) -> Result<Worker, DaemonError> {
        self.dispatch_to_worker_detailed(worker_id, message, mode, None)
            .await
            .map(|res| res.worker)
    }

    /// Dispatches a message (or answers a `NeedsInput` `pending_question` when `mode != Interrupt`).
    ///
    /// When `option` is a valid 1-based index pointing to a non-"Other" option on the pending
    /// question, that option index is forwarded to `backend().answer_question(...)` so the TUI
    /// selector picks it deterministically instead of falling into free-text.
    pub async fn dispatch_to_worker_detailed(
        &self,
        worker_id: Option<&str>,
        message: &str,
        mode: DispatchMode,
        option: Option<usize>,
    ) -> Result<DispatchResult, DaemonError> {
        let mut worker = self.resolve_target_worker(worker_id)?;
        if worker.status == WorkerStatus::NeedsInput
            && let Some(question) = worker.pending_question.clone()
            && mode != DispatchMode::Interrupt
        {
            let answer_input = match option {
                Some(opt_idx)
                    if opt_idx >= 1
                        && question
                            .options
                            .get(opt_idx - 1)
                            .is_some_and(|opt| !is_other_option(opt)) =>
                {
                    opt_idx.to_string()
                }
                _ => message.to_string(),
            };
            let delivery = self
                .backend()
                .answer_question(&worker, &question, &answer_input)
                .await?;

            worker.pending_question = None;
            worker.needs_from_user = None;
            worker.status = WorkerStatus::Running;
            worker.last_turn_source = Some(TurnSource::Voice);
            worker.updated_at = Utc::now().to_rfc3339();
            self.store().upsert_worker(&worker)?;
            let _ = self.store().remove_attention_for_worker(&worker.id)?;
            self.notify_changed();
            return Ok(DispatchResult {
                worker,
                answer_delivery: Some(delivery),
            });
        }

        self.backend().dispatch(&worker, message, mode).await?;
        if mode == DispatchMode::Interrupt && worker.status == WorkerStatus::NeedsInput {
            worker.pending_question = None;
            worker.needs_from_user = None;
            let _ = self.store().remove_attention_for_worker(&worker.id)?;
        }

        worker.last_turn_source = Some(TurnSource::Voice);
        worker.status = WorkerStatus::Running;
        worker.updated_at = Utc::now().to_rfc3339();
        self.store().upsert_worker(&worker)?;
        self.notify_changed();
        Ok(DispatchResult {
            worker,
            answer_delivery: None,
        })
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
