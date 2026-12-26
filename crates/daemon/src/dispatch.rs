use chrono::Utc;
use hypersession_core::{
    Agent, AgentCli, AgentStatus, AnswerQuestionResult, CliControlAction, DispatchMode,
    QuestionAnswerInput, ResolveMode,
};
use hypersession_terminal::{
    ResolvedSkillInvocation, SkillEntry, is_other_option, resolve_skill_invocation,
};
use serde::{Deserialize, Serialize};

pub use hypersession_core::AgentContext;

use crate::questions::apply_question_answers;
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
        agent: Box<Agent>,
        skill: String,
        #[serde(rename = "slashCommand")]
        slash_command: String,
        #[serde(rename = "dispatchedText")]
        dispatched_text: String,
        mode: DispatchMode,
    },
    Ambiguous {
        #[serde(rename = "agentId")]
        agent_id: String,
        cli: AgentCli,
        query: String,
        suggestions: Vec<SkillSuggestion>,
    },
    NotFound {
        #[serde(rename = "agentId")]
        agent_id: String,
        cli: AgentCli,
        query: String,
        suggestions: Vec<SkillSuggestion>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchResult {
    pub agent: Agent,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer_delivery: Option<AnswerQuestionResult>,
}

pub(crate) fn ensure_agent_live(agent: &Agent) -> Result<(), DaemonError> {
    if agent.status == AgentStatus::Interrupted {
        return Err(DaemonError::AgentInterrupted(agent.name.clone()));
    }
    Ok(())
}

impl DaemonRuntime {
    /// Updates logical Focus and calls `present_agent` when an explicit Agent ID
    /// differs from the current logical Focus. Keeps Attention Queue membership
    /// governed strictly by Agent status.
    pub(crate) async fn auto_focus_if_explicit(
        &self,
        explicit_agent_id: Option<&str>,
        agent: &Agent,
    ) -> Result<(), DaemonError> {
        if explicit_agent_id.is_none() {
            return Ok(());
        }
        if self.store().get_focus()?.as_deref() == Some(agent.id.as_str()) {
            return Ok(());
        }
        self.store().set_focus(Some(&agent.id))?;
        self.notify_changed();
        self.hide_browser_best_effort().await;
        self.backend().present_agent(agent).await?;
        Ok(())
    }

    /// Resolves a target Agent by optional exact ID, exact live name, unique
    /// live substring, or current Focus when omitted/blank.
    /// Delegates to the canonical [`hypersession_core::Store::resolve_agent`].
    pub fn find_target_agent(&self, agent_id: Option<&str>) -> Option<Agent> {
        let query = agent_id.map(str::trim).filter(|s| !s.is_empty());
        self.store().resolve_agent(query, ResolveMode::LiveOnly).ok()
    }

    /// Dispatches a message to an Agent (defaults to focused Agent).
    /// Marks `last_turn_source = Voice` and status `Running`, then delegates to the backend.
    ///
    /// When the target Agent is in `status == NeedsInput` with a `pending_question` and
    /// `mode != DispatchMode::Interrupt`, routes through `backend().answer_question(...)`
    /// so TUI options and free-text replies are delivered properly.
    pub async fn dispatch_to_agent(
        &self,
        agent_id: Option<&str>,
        message: &str,
        mode: DispatchMode,
    ) -> Result<Agent, DaemonError> {
        self.dispatch_to_agent_detailed(agent_id, message, mode, None)
            .await
            .map(|res| res.agent)
    }

    /// Dispatches a message (or answers a `NeedsInput` `pending_question` when `mode != Interrupt`).
    ///
    /// When `option` is a valid 1-based index pointing to a non-"Other" option on the pending
    /// question, that option index is forwarded to `backend().answer_question_steps(...)` so the
    /// TUI selector picks it deterministically instead of falling into free-text.
    pub async fn dispatch_to_agent_detailed(
        &self,
        agent_id: Option<&str>,
        message: &str,
        mode: DispatchMode,
        option: Option<usize>,
    ) -> Result<DispatchResult, DaemonError> {
        self.dispatch_to_agent_with_answers(agent_id, Some(message), mode, option, None, None)
            .await
    }

    /// Dispatches a message or answers one or more consecutive `NeedsInput` questions
    /// (`option` for single-select, `options` for multi-select, or `answers` for batch replies).
    pub async fn dispatch_to_agent_with_answers(
        &self,
        agent_id: Option<&str>,
        message: Option<&str>,
        mode: DispatchMode,
        option: Option<usize>,
        options: Option<Vec<usize>>,
        answers: Option<Vec<QuestionAnswerInput>>,
    ) -> Result<DispatchResult, DaemonError> {
        let mut agent = self.store().resolve_agent(agent_id, ResolveMode::Default)?;
        ensure_agent_live(&agent)?;
        if agent.status == AgentStatus::NeedsInput
            && let Some(mut question) = agent.pending_question.clone()
            && mode != DispatchMode::Interrupt
        {
            match self
                .backend()
                .inspect_pending_question_screen(&agent, &question)
                .await
            {
                Some(hypersession_terminal::ScreenQuestionState::ShowingItem(screen_idx))
                    if screen_idx != question.current_index =>
                {
                    question.sync_to_index(screen_idx);
                    let needs = question.current_item().map(|it| {
                        format!(
                            "Question {}/{}: {}",
                            question.current_index + 1,
                            question.total_questions(),
                            it.question
                        )
                    });
                    let now = Utc::now().to_rfc3339();
                    if let Some(updated) = self.store().sync_manual_question_progress(
                        &agent.id,
                        &question,
                        needs.as_deref(),
                        &now,
                    )? {
                        agent = updated;
                    }
                    self.notify_changed();
                }
                Some(hypersession_terminal::ScreenQuestionState::Dismissed) => {
                    let manual_summary = self
                        .format_manual_question_answer_summary(&agent, None)
                        .await;
                    let now = Utc::now().to_rfc3339();
                    self.store().record_question_answered_with_summary(
                        &agent.id,
                        manual_summary.as_deref(),
                        &now,
                    )?;
                    self.notify_changed();
                    let has_text = message.map(str::trim).is_some_and(|s| !s.is_empty());
                    if !has_text {
                        return Err(DaemonError::InvalidInput(
                            "pending question was already answered or dismissed manually in the terminal; Agent is now running".to_string(),
                        ));
                    }
                    if let Some(refreshed) = self.store().get_agent(&agent.id)? {
                        agent = refreshed;
                    }
                }
                _ => {}
            }
        }

        if agent.status == AgentStatus::NeedsInput
            && let Some(question) = agent.pending_question.clone()
            && mode != DispatchMode::Interrupt
        {
            let step_inputs = if let Some(list) = answers.filter(|l| !l.is_empty()) {
                list
            } else {
                let text = message.unwrap_or_default().to_string();
                let current_opts = question
                    .current_item()
                    .map(|it| it.options)
                    .unwrap_or_default();
                let resolved_options = if let Some(opts) = options.filter(|o| !o.is_empty()) {
                    opts
                } else if let Some(opt_idx) = option
                    && opt_idx >= 1
                    && current_opts
                        .get(opt_idx - 1)
                        .is_some_and(|opt| !is_other_option(opt))
                {
                    vec![opt_idx]
                } else {
                    Vec::new()
                };
                vec![QuestionAnswerInput {
                    text,
                    options: resolved_options,
                }]
            };

            self.auto_focus_if_explicit(agent_id, &agent).await?;
            let delivery =
                apply_question_answers(self, &mut agent, question, &step_inputs).await?;
            return Ok(DispatchResult {
                agent,
                answer_delivery: Some(delivery),
            });
        }

        let trimmed_message = message
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                DaemonError::InvalidInput("missing required 'message' for dispatch".to_string())
            })?;

        self.auto_focus_if_explicit(agent_id, &agent).await?;
        self.backend()
            .dispatch(&agent, trimmed_message, mode)
            .await?;
        let clear_question =
            mode == DispatchMode::Interrupt && agent.status == AgentStatus::NeedsInput;
        let now = Utc::now().to_rfc3339();
        let updated = self
            .store()
            .record_dispatch_started(&agent.id, clear_question, &now)?
            .ok_or_else(|| DaemonError::AgentNotFound(agent.id.clone()))?;
        self.notify_changed();
        Ok(DispatchResult {
            agent: updated,
            answer_delivery: None,
        })
    }

    /// Resolves a CLI skill or custom slash command by name for an Agent (defaults to Focus)
    /// and dispatches it via slash-command delivery when uniquely matched.
    /// Returns close suggestions without dispatching when ambiguous or not found.
    pub async fn call_skill(
        &self,
        agent_id: Option<&str>,
        skill_query: &str,
        prompt: Option<&str>,
        mode: DispatchMode,
    ) -> Result<CallSkillResult, DaemonError> {
        let agent = self.store().resolve_agent(agent_id, ResolveMode::Default)?;
        ensure_agent_live(&agent)?;
        self.auto_focus_if_explicit(agent_id, &agent).await?;
        let skills = self.backend().list_skills(&agent).await?;

        match resolve_skill_invocation(skill_query, prompt, &skills) {
            ResolvedSkillInvocation::Matched {
                skill,
                slash_command,
                dispatched_text,
                starts_turn,
                submit_with_enter,
            } => {
                if submit_with_enter {
                    self.backend()
                        .dispatch_instant_slash_command(&agent, &dispatched_text, mode)
                        .await?;
                } else {
                    self.backend()
                        .dispatch_slash_command(&agent, &dispatched_text, mode)
                        .await?;
                }

                let updated = if starts_turn {
                    let now = Utc::now().to_rfc3339();
                    let next = self
                        .store()
                        .record_dispatch_started(&agent.id, false, &now)?
                        .ok_or_else(|| DaemonError::AgentNotFound(agent.id.clone()))?;
                    self.notify_changed();
                    next
                } else {
                    agent
                };

                Ok(CallSkillResult::Dispatched {
                    agent: Box::new(updated),
                    skill,
                    slash_command,
                    dispatched_text,
                    mode,
                })
            }
            ResolvedSkillInvocation::Ambiguous { suggestions } => Ok(CallSkillResult::Ambiguous {
                agent_id: agent.id,
                cli: agent.cli,
                query: skill_query.to_string(),
                suggestions: suggestions.into_iter().map(SkillSuggestion::from).collect(),
            }),
            ResolvedSkillInvocation::NotFound { suggestions } => Ok(CallSkillResult::NotFound {
                agent_id: agent.id,
                cli: agent.cli,
                query: skill_query.to_string(),
                suggestions: suggestions.into_iter().map(SkillSuggestion::from).collect(),
            }),
        }
    }

    /// Cancels a running Agent turn (defaults to focused Agent).
    pub async fn cancel_agent(&self, agent_id: Option<&str>) -> Result<Agent, DaemonError> {
        let agent = self.store().resolve_agent(agent_id, ResolveMode::Default)?;
        ensure_agent_live(&agent)?;
        self.auto_focus_if_explicit(agent_id, &agent).await?;
        self.backend().cancel(&agent).await?;
        Ok(agent)
    }

    /// Reads recent Agent context via the `AgentBackend` seam.
    pub async fn read_agent_context(
        &self,
        agent_id: Option<&str>,
        max_turns: usize,
    ) -> Result<AgentContext, DaemonError> {
        let agent = self.store().resolve_agent(agent_id, ResolveMode::Default)?;
        self.auto_focus_if_explicit(agent_id, &agent).await?;
        Ok(self.backend().read_context(&agent, max_turns).await?)
    }

    /// Executes a CLI-native control action on an Agent (defaults to focused Agent).
    /// Updates stored `model` and/or `effort` when `SetModel` or `SetEffort` succeeds.
    pub async fn control_agent_cli(
        &self,
        agent_id: Option<&str>,
        action: CliControlAction,
    ) -> Result<Agent, DaemonError> {
        let agent = self.store().resolve_agent(agent_id, ResolveMode::Default)?;
        ensure_agent_live(&agent)?;
        self.auto_focus_if_explicit(agent_id, &agent).await?;
        self.backend().control(&agent, &action).await?;

        match action {
            CliControlAction::SetModel(model) => {
                let (probed_model, probed_effort) =
                    self.backend().probe_model_info(&agent).await.unwrap_or((None, None));
                let new_model = probed_model.unwrap_or(model);
                let new_effort = probed_effort
                    .or_else(|| hypersession_terminal::infer_effort_from_model_name(&new_model));
                let now = Utc::now().to_rfc3339();
                let updated = self
                    .store()
                    .update_agent_model_and_effort(
                        &agent.id,
                        Some(&new_model),
                        new_effort.as_deref(),
                        true,
                        &now,
                    )?
                    .ok_or_else(|| DaemonError::AgentNotFound(agent.id.clone()))?;
                self.notify_changed();
                return Ok(updated);
            }
            CliControlAction::SetEffort(raw_effort) => {
                let (probed_model, probed_effort) =
                    self.backend().probe_model_info(&agent).await.unwrap_or((None, None));
                let new_effort = probed_effort.unwrap_or_else(|| {
                    hypersession_terminal::format_updated_effort(agent.effort.as_deref(), &raw_effort)
                });
                let now = Utc::now().to_rfc3339();
                let updated = self
                    .store()
                    .update_agent_model_and_effort(
                        &agent.id,
                        probed_model.as_deref(),
                        Some(&new_effort),
                        false,
                        &now,
                    )?
                    .ok_or_else(|| DaemonError::AgentNotFound(agent.id.clone()))?;
                self.notify_changed();
                return Ok(updated);
            }
            _ => Ok(agent),
        }
    }
}
