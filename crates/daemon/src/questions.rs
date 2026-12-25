use chrono::Utc;
use hypersession_core::{Agent, AgentStatus, PendingQuestion, TurnSource};
use hypersession_terminal::{
    AnswerQuestionResult, QuestionAnswerInput, is_other_option, match_item_multi_options,
    match_item_option,
};

use crate::{DaemonError, DaemonRuntime};

fn format_step_label(
    item: &hypersession_core::QuestionItem,
    input: &QuestionAnswerInput,
) -> String {
    let multi = match_item_multi_options(item, input);
    if !multi.is_empty() {
        return multi
            .iter()
            .map(|m| m.option.label.clone())
            .collect::<Vec<_>>()
            .join(", ");
    }
    if !item.multi_select
        && let Some(idx) = input.options.first().copied()
        && let Some(opt) = idx.checked_sub(1).and_then(|i| item.options.get(i))
        && !is_other_option(opt)
    {
        return opt.label.clone();
    }
    if let Some(m) = match_item_option(item, &input.text)
        && !is_other_option(&m.option)
    {
        return m.option.label;
    }
    input.text.trim().to_string()
}

pub(crate) async fn apply_question_answers(
    runtime: &DaemonRuntime,
    agent: &mut Agent,
    mut question: PendingQuestion,
    answers: &[QuestionAnswerInput],
) -> Result<AnswerQuestionResult, DaemonError> {
    if answers.is_empty() {
        return Err(DaemonError::InvalidInput(
            "at least one answer is required".to_string(),
        ));
    }
    let remaining = question.remaining_count();
    if answers.len() > remaining {
        return Err(DaemonError::InvalidInput(format!(
            "too many answers ({}) for {remaining} remaining question(s)",
            answers.len()
        )));
    }

    let items = question.effective_questions();
    let result = runtime
        .backend()
        .answer_question_steps(agent, &question, answers)
        .await?;

    if result.used_fallback || result.remaining_count == 0 {
        agent.pending_question = None;
        agent.needs_from_user = None;
        agent.status = AgentStatus::Running;
    } else {
        let count = result.answered_count.min(answers.len());
        for (offset, ans) in answers.iter().take(count).enumerate() {
            let idx = question.current_index;
            let label = items
                .get(idx)
                .map(|it| format_step_label(it, ans))
                .unwrap_or_else(|| {
                    let _ = offset;
                    ans.text.trim().to_string()
                });
            let _ = question.advance(label);
        }
        agent.needs_from_user = question.current_item().map(|it| {
            format!(
                "Question {}/{}: {}",
                question.current_index + 1,
                question.total_questions(),
                it.question
            )
        });
        agent.pending_question = Some(question);
        agent.status = AgentStatus::NeedsInput;
    }

    agent.last_turn_source = Some(TurnSource::Voice);
    agent.updated_at = Utc::now().to_rfc3339();
    runtime.store().upsert_agent(agent)?;
    crate::events::sync_attention_for_agent_status(runtime.store(), agent)?;
    runtime.notify_changed();

    Ok(result)
}

fn resolve_question_agent(
    runtime: &DaemonRuntime,
    agent_id: Option<&str>,
) -> Result<Agent, DaemonError> {
    if let Some(id) = agent_id {
        let agent = runtime
            .store()
            .get_agent(id)?
            .ok_or_else(|| DaemonError::AgentNotFound(id.to_string()))?;
        crate::dispatch::ensure_agent_live(&agent)?;
        if agent.status != AgentStatus::NeedsInput || agent.pending_question.is_none() {
            return Err(DaemonError::AgentNotAwaitingInput(agent.id));
        }
        return Ok(agent);
    }

    if let Some(focused_id) = runtime.store().get_focus()?
        && let Some(focused) = runtime.store().get_agent(&focused_id)?
        && focused.status == AgentStatus::NeedsInput
        && focused.pending_question.is_some()
    {
        return Ok(focused);
    }

    let waiting: Vec<Agent> = runtime
        .store()
        .list_agents(false)?
        .into_iter()
        .filter(|w| w.status == AgentStatus::NeedsInput && w.pending_question.is_some())
        .collect();

    if waiting.len() == 1 {
        return Ok(waiting.into_iter().next().expect("checked len == 1"));
    }

    if waiting.is_empty() {
        let label = runtime
            .store()
            .get_focus()?
            .unwrap_or_else(|| "<none>".to_string());
        return Err(DaemonError::AgentNotAwaitingInput(label));
    }

    Err(DaemonError::AgentNotAwaitingInput(
        "multiple agents are awaiting input; specify agent_id".to_string(),
    ))
}

impl DaemonRuntime {
    /// Answers a structured clarifying question (`agy` `ask_question` or `omp` `ask`)
    /// on a `needs_input` Agent.
    ///
    /// When `agent_id` is `None`, prefers the focused Agent if it has a pending question,
    /// otherwise falls back to the sole `needs_input` Agent.
    pub async fn answer_agent_question(
        &self,
        agent_id: Option<&str>,
        answer: &str,
    ) -> Result<(Agent, AnswerQuestionResult), DaemonError> {
        let mut agent = resolve_question_agent(self, agent_id)?;
        crate::dispatch::ensure_agent_live(&agent)?;
        let question = agent
            .pending_question
            .clone()
            .ok_or_else(|| DaemonError::AgentNotAwaitingInput(agent.id.clone()))?;

        let input = [QuestionAnswerInput::text(answer)];
        let result = apply_question_answers(self, &mut agent, question, &input).await?;
        Ok((agent, result))
    }
}
