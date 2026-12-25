use chrono::Utc;
use hypersession_core::{TurnSource, Agent, AgentStatus};
use hypersession_terminal::AnswerQuestionResult;

use crate::{DaemonError, DaemonRuntime};

fn resolve_question_agent(
    runtime: &DaemonRuntime,
    agent_id: Option<&str>,
) -> Result<Agent, DaemonError> {
    if let Some(id) = agent_id {
        let agent = runtime
            .store()
            .get_agent(id)?
            .ok_or_else(|| DaemonError::AgentNotFound(id.to_string()))?;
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
        let question = agent
            .pending_question
            .clone()
            .ok_or_else(|| DaemonError::AgentNotAwaitingInput(agent.id.clone()))?;

        let result = self
            .backend()
            .answer_question(&agent, &question, answer)
            .await?;

        agent.pending_question = None;
        agent.needs_from_user = None;
        agent.status = AgentStatus::Running;
        agent.last_turn_source = Some(TurnSource::Voice);
        agent.updated_at = Utc::now().to_rfc3339();
        self.store().upsert_agent(&agent)?;
        let _ = self.store().remove_attention_for_agent(&agent.id)?;
        self.notify_changed();

        Ok((agent, result))
    }
}
