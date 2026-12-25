use std::collections::HashMap;

use crate::{AttentionItem, AttentionReason, PendingQuestion, Store, StoreError, TurnBoundaryDecision};

/// Evaluates the SQLite Attention Queue at a Turn Boundary:
/// - 0 waiting -> `TurnBoundaryDecision::None`
/// - 1 waiting -> keeps Focus unchanged, keeps item queued, returns `ConfirmNext`
/// - >1 waiting -> keeps Focus unchanged, keeps queue intact, returns `Briefing`
pub fn evaluate_turn_boundary(store: &Store) -> Result<TurnBoundaryDecision, StoreError> {
    let items = store.list_attention()?;
    match items.len() {
        0 => Ok(TurnBoundaryDecision::None),
        1 => {
            let item = items.into_iter().next().expect("len == 1");
            Ok(TurnBoundaryDecision::ConfirmNext { item })
        }
        _ => Ok(TurnBoundaryDecision::Briefing { items }),
    }
}

/// Formats a Turn Boundary decision into the Orchestrator prompt text.
/// Returns `None` for `TurnBoundaryDecision::None`.
pub fn format_turn_boundary_prompt(decision: &TurnBoundaryDecision) -> Option<String> {
    format_turn_boundary_prompt_with_questions(decision, &HashMap::new())
}

/// Formats a Turn Boundary decision into the Orchestrator prompt text, embedding all
/// remaining structured questions and numbered options for `NeedsInput` Agents when provided.
pub fn format_turn_boundary_prompt_with_questions(
    decision: &TurnBoundaryDecision,
    pending_by_agent: &HashMap<String, PendingQuestion>,
) -> Option<String> {
    match decision {
        TurnBoundaryDecision::None => None,
        TurnBoundaryDecision::ConfirmNext { item } => {
            let needs = item
                .needs_from_user
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| format!(" Besoin : {s}."))
                .unwrap_or_default();
            let mut text = format!(
                "[TURN_BOUNDARY:CONFIRM_NEXT] Focus inchangé (aucune bascule ni enchaînement automatique). Attends la fin de l'échange en cours sans interrompre, signale brièvement que l'Agent \"{}\" est maintenant \"{}\" ({}),{} puis demande confirmation avant de passer à la suite. Une fois confirmé, appelle `switch_focus` et redonne le contexte (nom de l'Agent et état actuel) avant d'aborder le point.",
                item.agent_name,
                item.reason.as_str(),
                item.summary,
                needs,
            );
            if item.reason == AttentionReason::NeedsInput
                && let Some(pq) = pending_by_agent.get(&item.agent_id)
            {
                text.push('\n');
                text.push_str(&pq.format_remaining_for_context());
            }
            Some(text)
        }
        TurnBoundaryDecision::Briefing { items } => {
            let mut lines = Vec::with_capacity(items.len() + 1);
            lines.push(
                "[TURN_BOUNDARY:BRIEFING] Focus inchangé (aucune bascule ni enchaînement automatique). Attends la fin de l'échange en cours sans interrompre. Résume brièvement chaque Agent en attente (nom + état actuel + besoin), puis demande confirmation pour passer à la suite et lequel traiter. Avant d'aborder le point choisi, appelle `switch_focus` et redonne le contexte (nom de l'Agent et état actuel) :"
                    .to_string(),
            );
            for item in items {
                let needs = item
                    .needs_from_user
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| format!(" — besoin : {s}"))
                    .unwrap_or_default();
                let count_note = if item.reason == AttentionReason::NeedsInput
                    && let Some(pq) = pending_by_agent.get(&item.agent_id)
                    && pq.total_questions() > 1
                {
                    format!(" ({} questions)", pq.total_questions())
                } else {
                    String::new()
                };
                lines.push(format!(
                    "- {} [{}]{}: {}{}",
                    item.agent_name,
                    item.reason.as_str(),
                    count_note,
                    item.summary,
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
        0 => TurnBoundaryDecision::None,
        1 => TurnBoundaryDecision::ConfirmNext {
            item: items[0].clone(),
        },
        _ => TurnBoundaryDecision::Briefing {
            items: items.to_vec(),
        },
    }
}
