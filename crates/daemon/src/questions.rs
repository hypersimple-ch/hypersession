use chrono::Utc;
use hypersession_core::{Agent, AgentStatus, PendingQuestion};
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

    let (next_status, next_question, next_needs) =
        if result.used_fallback || result.remaining_count == 0 {
            (AgentStatus::Running, None, None)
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
            let needs = question.current_item().map(|it| {
                format!(
                    "Question {}/{}: {}",
                    question.current_index + 1,
                    question.total_questions(),
                    it.question
                )
            });
            (AgentStatus::NeedsInput, Some(question), needs)
        };

    let now = Utc::now().to_rfc3339();
    if let Some(updated) = runtime.store().apply_question_progress(
        &agent.id,
        next_status,
        next_question.as_ref(),
        next_needs.as_deref(),
        &now,
    )? {
        *agent = updated;
    }
    runtime.notify_changed();

    Ok(result)
}
