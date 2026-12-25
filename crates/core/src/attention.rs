use std::collections::HashMap;

use crate::{
    Agent, AgentStatus, AttentionCandidate, AttentionItem, AttentionReason, PendingQuestion,
    PendingQuestionSummary, RunningAgentSummary, Store, StoreError, TurnBoundaryDecision,
    project_name,
};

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

/// Evaluates the pull-based Attention Queue while excluding the currently focused
/// Agent from the "next" candidates (keeping it queued if unarchived and not `Running`):
/// - 0 other candidates -> `TurnBoundaryDecision::None` with running Agent summaries
///   and whether the currently focused Agent is still open and waiting
/// - 1 other candidate -> `TurnBoundaryDecision::FocusNext` with enriched Agent context
/// - >1 other candidates -> `TurnBoundaryDecision::Briefing` ordered by urgency
pub fn evaluate_turn_boundary(store: &Store) -> Result<TurnBoundaryDecision, StoreError> {
    let items = store.list_attention()?;
    let focused_id = store.get_focus()?;
    let agents = store.list_agents(false)?;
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

    match candidates.len() {
        0 => {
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
        1 => {
            let candidate = candidates.into_iter().next().expect("len == 1");
            Ok(TurnBoundaryDecision::FocusNext { candidate })
        }
        _ => Ok(TurnBoundaryDecision::Briefing { candidates }),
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
    fn total_questions(&self) -> usize {
        match self {
            Self::Full(pq) => pq.total_questions(),
            Self::Summary(pq) => pq.total_questions,
        }
    }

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
        TurnBoundaryDecision::Briefing { candidates } => {
            let mut lines = Vec::with_capacity(candidates.len() + 1);
            lines.push(
                "[PULL_BRIEFING] Focus logique remis à none (aucun onglet basculé). Résume brièvement chaque Agent en attente par ordre de priorité (nom + contexte + état + besoin), puis attends le choix de l'utilisateur :"
                    .to_string(),
            );
            for candidate in candidates {
                let needs = candidate
                    .needs_from_user
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| format!(" — besoin : {s}"))
                    .unwrap_or_default();
                let count_note = resolve_pending_question(candidate, pending_by_agent)
                    .filter(|pq| pq.total_questions() > 1)
                    .map(|pq| format!(" ({} questions)", pq.total_questions()))
                    .unwrap_or_default();
                lines.push(format!(
                    "- {} [{}] ({}){}: {}{}",
                    candidate.agent_name,
                    candidate.reason.as_str(),
                    format_candidate_context(candidate),
                    count_note,
                    candidate.summary,
                    needs,
                ));
            }
            Some(lines.join("\n"))
        }
    }
}

/// Formats a silent context sync update for a keyboard-initiated normal completion
/// in a focused Kitty window (injected without triggering a voice response).
pub fn format_silent_context_sync(
    agent_name: &str,
    summary: &str,
    needs_from_user: Option<&str>,
) -> String {
    let needs = needs_from_user
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!(" (needs: {s})"))
        .unwrap_or_default();
    format!("[CONTEXT_SYNC] {agent_name} completed in focused window: {summary}{needs}")
}

/// Convenience helper for converting an `AttentionItem` slice without mutating DB.
pub fn preview_turn_boundary(items: &[AttentionItem]) -> TurnBoundaryDecision {
    match items.len() {
        0 => TurnBoundaryDecision::None {
            running_agents: Vec::new(),
            focused_agent_waiting: false,
            focused_agent: None,
        },
        1 => TurnBoundaryDecision::FocusNext {
            candidate: build_candidate(&items[0], None),
        },
        _ => TurnBoundaryDecision::Briefing {
            candidates: items.iter().map(|item| build_candidate(item, None)).collect(),
        },
    }
}
