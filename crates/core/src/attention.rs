use std::cmp::Ordering;
use std::collections::HashMap;

use crate::{
    Agent, AgentStatus, AttentionCandidate, AttentionItem, AttentionReason, PendingQuestion,
    PendingQuestionSummary, RunningAgentSummary, Store, StoreError, TurnBoundaryDecision,
    project_name,
};

/// Canonical display and urgency rank for an `AgentStatus` in unified Agent views
/// (`NeedsInput` < `Failed` < `Interrupted` < `Completed` < `Running` < `Idle` < `Archived`).
pub fn agent_priority_rank(status: AgentStatus) -> u8 {
    match status {
        AgentStatus::NeedsInput => 0,
        AgentStatus::Failed => 1,
        AgentStatus::Interrupted => 2,
        AgentStatus::Completed => 3,
        AgentStatus::Running => 4,
        AgentStatus::Idle => 5,
        AgentStatus::Archived => 6,
    }
}

/// Canonical attention-priority comparator for `Agent`s:
/// `NeedsInput` > `Failed` > `Interrupted` > `Completed` > `Running` > `Idle` > `Archived`,
/// breaking ties by `attention_since ASC` (falling back to `updated_at` for waiting Agents),
/// then `created_at ASC`, then `id ASC`.
pub fn cmp_agents_by_attention_priority(a: &Agent, b: &Agent) -> Ordering {
    let rank_cmp = agent_priority_rank(a.status).cmp(&agent_priority_rank(b.status));
    if rank_cmp != Ordering::Equal {
        return rank_cmp;
    }
    let waiting_a = attention_reason_for_status(a.status).is_some();
    let waiting_b = attention_reason_for_status(b.status).is_some();
    if waiting_a && waiting_b {
        let since_a = a
            .attention_since
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(a.updated_at.as_str());
        let since_b = b
            .attention_since
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(b.updated_at.as_str());
        let since_cmp = since_a.cmp(since_b);
        if since_cmp != Ordering::Equal {
            return since_cmp;
        }
    }
    a.created_at
        .cmp(&b.created_at)
        .then_with(|| a.id.cmp(&b.id))
}

/// Maps an `AgentStatus` to its Attention Queue reason, or `None` for `Running`/`Archived`.
pub fn attention_reason_for_status(status: AgentStatus) -> Option<AttentionReason> {
    match status {
        AgentStatus::Running | AgentStatus::Archived => None,
        AgentStatus::NeedsInput => Some(AttentionReason::NeedsInput),
        AgentStatus::Failed => Some(AttentionReason::Failed),
        AgentStatus::Interrupted => Some(AttentionReason::Interrupted),
        AgentStatus::Completed => Some(AttentionReason::Completed),
        AgentStatus::Idle => Some(AttentionReason::Idle),
    }
}

/// Synthesizes concise fallback Attention Queue summary text when `last_summary` is empty or blank.
pub fn default_attention_summary(agent_name: &str, reason: AttentionReason) -> String {
    match reason {
        AttentionReason::NeedsInput => format!("{agent_name} needs input to proceed."),
        AttentionReason::Failed => format!("{agent_name} failed its turn."),
        AttentionReason::Interrupted => format!("{agent_name} stopped unexpectedly."),
        AttentionReason::Completed => format!("{agent_name} completed its turn."),
        AttentionReason::Idle => format!("{agent_name} is idle and ready for instructions."),
    }
}

fn build_candidate(item: &AttentionItem, agent: Option<&Agent>) -> AttentionCandidate {
    let pending_question = if item.reason == AttentionReason::NeedsInput {
        agent
            .and_then(|a| a.pending_question.as_ref())
            .map(PendingQuestion::to_summary)
    } else {
        None
    };
    AttentionCandidate {
        agent_id: item.agent_id.clone(),
        agent_name: item.agent_name.clone(),
        session_name: agent.and_then(|a| a.session_name.clone()),
        project_name: agent
            .map(|a| project_name(&a.repo_path))
            .unwrap_or_else(|| item.agent_name.clone()),
        branch_name: agent.and_then(|a| a.branch_name.clone()),
        reason: item.reason,
        summary: item.summary.clone(),
        needs_from_user: item.needs_from_user.clone(),
        pending_question,
    }
}

fn build_running_summary(agent: &Agent) -> RunningAgentSummary {
    RunningAgentSummary {
        agent_id: agent.id.clone(),
        agent_name: agent.name.clone(),
        session_name: agent.session_name.clone(),
        project_name: project_name(&agent.repo_path),
        branch_name: agent.branch_name.clone(),
        summary: agent.last_summary.clone(),
    }
}

/// Derives the urgency-ordered Attention Queue directly from an `Agent` slice,
/// backed by [`cmp_agents_by_attention_priority`].
pub fn derive_attention_items(agents: &[Agent]) -> Vec<AttentionItem> {
    let mut waiting: Vec<(&Agent, AttentionReason)> = agents
        .iter()
        .filter_map(|a| attention_reason_for_status(a.status).map(|reason| (a, reason)))
        .collect();
    waiting.sort_by(|(a, _), (b, _)| cmp_agents_by_attention_priority(a, b));
    waiting
        .into_iter()
        .map(|(agent, reason)| {
            let queue_since = agent
                .attention_since
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(agent.updated_at.as_str())
                .to_string();
            let summary = agent
                .last_summary
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| default_attention_summary(&agent.name, reason));
            AttentionItem {
                id: format!("att-{}", agent.id),
                agent_id: agent.id.clone(),
                agent_name: agent.name.clone(),
                reason,
                summary,
                needs_from_user: agent.needs_from_user.clone(),
                created_at: queue_since,
                updated_at: agent.updated_at.clone(),
            }
        })
        .collect()
}

/// Evaluates the pull-based Attention Queue while excluding the currently focused
/// Agent from the "next" candidates (keeping it queued if unarchived and not `Running`):
/// - 0 other candidates -> `TurnBoundaryDecision::None` with running Agent summaries
///   and whether the currently focused Agent is still open and waiting
/// - 1 or more other candidates -> `TurnBoundaryDecision::FocusNext` with the
///   highest-priority (first) waiting Agent ordered by urgency
pub fn evaluate_turn_boundary(store: &Store) -> Result<TurnBoundaryDecision, StoreError> {
    let snapshot = store.snapshot(0)?;
    let focused_id = snapshot.focused_agent_id;
    let agents = snapshot.agents;
    let items = snapshot.attention;
    let agents_by_id: HashMap<&str, &Agent> = agents.iter().map(|a| (a.id.as_str(), a)).collect();

    let mut focused_candidate = None;
    let mut candidates = Vec::new();
    for item in &items {
        let candidate = build_candidate(item, agents_by_id.get(item.agent_id.as_str()).copied());
        if focused_id.as_deref() == Some(item.agent_id.as_str()) {
            focused_candidate = Some(candidate);
        } else {
            candidates.push(candidate);
        }
    }

    match candidates.into_iter().next() {
        None => {
            let running_agents = agents
                .iter()
                .filter(|a| a.status == AgentStatus::Running)
                .map(build_running_summary)
                .collect();
            Ok(TurnBoundaryDecision::None {
                running_agents,
                focused_agent_waiting: focused_candidate.is_some(),
                focused_agent: focused_candidate,
            })
        }
        Some(candidate) => Ok(TurnBoundaryDecision::FocusNext { candidate }),
    }
}

/// Formats a pull-based Turn Boundary decision into the Orchestrator prompt text.
pub fn format_turn_boundary_prompt(decision: &TurnBoundaryDecision) -> Option<String> {
    format_turn_boundary_prompt_with_questions(decision, &HashMap::new())
}

fn format_candidate_context(candidate: &AttentionCandidate) -> String {
    let mut ctx = vec![format!("project={}", candidate.project_name)];
    if let Some(session) = candidate
        .session_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        ctx.push(format!("session={session}"));
    }
    if let Some(branch) = candidate
        .branch_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        ctx.push(format!("branch={branch}"));
    }
    ctx.join(", ")
}

enum ResolvedQuestion<'a> {
    Full(&'a PendingQuestion),
    Summary(&'a PendingQuestionSummary),
}

impl ResolvedQuestion<'_> {
    fn format_detail(&self) -> String {
        match self {
            Self::Full(pq) => pq.format_remaining_for_context(),
            Self::Summary(pq) => {
                if pq.options.is_empty() {
                    pq.text.clone()
                } else {
                    let opts = pq
                        .options
                        .iter()
                        .enumerate()
                        .map(|(i, o)| format!("{}. {o}", i + 1))
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("{} | options: {opts}", pq.text)
                }
            }
        }
    }
}

fn resolve_pending_question<'a>(
    candidate: &'a AttentionCandidate,
    pending_by_agent: &'a HashMap<String, PendingQuestion>,
) -> Option<ResolvedQuestion<'a>> {
    if candidate.reason != AttentionReason::NeedsInput {
        return None;
    }
    pending_by_agent
        .get(&candidate.agent_id)
        .map(ResolvedQuestion::Full)
        .or_else(|| {
            candidate
                .pending_question
                .as_ref()
                .map(ResolvedQuestion::Summary)
        })
}

/// Formats a pull-based Turn Boundary decision into the Orchestrator prompt text,
/// embedding all remaining structured questions and numbered options for `NeedsInput`
/// Agents when provided.
pub fn format_turn_boundary_prompt_with_questions(
    decision: &TurnBoundaryDecision,
    pending_by_agent: &HashMap<String, PendingQuestion>,
) -> Option<String> {
    match decision {
        TurnBoundaryDecision::None {
            running_agents,
            focused_agent_waiting,
            focused_agent,
        } => {
            let mut lines = vec![
                "[PULL_NONE] Aucun autre Agent n'est en attente. Rapporte l'état en une seule réponse concise."
                    .to_string(),
            ];
            if *focused_agent_waiting {
                if let Some(f) = focused_agent {
                    lines.push(format!(
                        "- Focus actuel toujours ouvert et en attente : {} [{}] ({}) : {}",
                        f.agent_name,
                        f.reason.as_str(),
                        format_candidate_context(f),
                        f.summary,
                    ));
                } else {
                    lines.push("- Focus actuel toujours ouvert et en attente.".to_string());
                }
            }
            if running_agents.is_empty() {
                lines.push("- Aucun Agent en cours (running).".to_string());
            } else {
                lines.push("Agents en cours (running) :".to_string());
                for r in running_agents {
                    let summary = r
                        .summary
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|s| format!(" : {s}"))
                        .unwrap_or_default();
                    lines.push(format!("- {} ({}){}", r.agent_name, r.project_name, summary));
                }
            }
            Some(lines.join("\n"))
        }
        TurnBoundaryDecision::FocusNext { candidate } => {
            let needs = candidate
                .needs_from_user
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| format!(" Besoin : {s}."))
                .unwrap_or_default();
            let mut text = format!(
                "[PULL_FOCUS_NEXT] Focus logique et visuel déjà basculés vers \"{}\" ({}). Présente immédiatement son nom, son contexte de travail et son état \"{}\" ({}),{} sans demander la permission.",
                candidate.agent_name,
                format_candidate_context(candidate),
                candidate.reason.as_str(),
                candidate.summary,
                needs,
            );
            if let Some(pq) = resolve_pending_question(candidate, pending_by_agent) {
                text.push('\n');
                text.push_str(&pq.format_detail());
            }
            Some(text)
        }
    }
}

/// Convenience helper for converting an `AttentionItem` slice without mutating DB.
pub fn preview_turn_boundary(items: &[AttentionItem]) -> TurnBoundaryDecision {
    match items.first() {
        None => TurnBoundaryDecision::None {
            running_agents: Vec::new(),
            focused_agent_waiting: false,
            focused_agent: None,
        },
        Some(item) => TurnBoundaryDecision::FocusNext {
            candidate: build_candidate(item, None),
        },
    }
}
