use crate::{AttentionItem, Store, StoreError, TurnBoundaryDecision};

/// Evaluates the SQLite Attention Queue at a Turn Boundary:
/// - 0 waiting -> `TurnBoundaryDecision::None`
/// - 1 waiting -> sets Focus to that Worker, removes it from the queue, returns `AutoFocus`
/// - >1 waiting -> keeps Focus unchanged, returns `Briefing`
pub fn evaluate_turn_boundary(store: &Store) -> Result<TurnBoundaryDecision, StoreError> {
    let items = store.list_attention()?;
    match items.len() {
        0 => Ok(TurnBoundaryDecision::None),
        1 => {
            let item = items.into_iter().next().expect("len == 1");
            store.set_focus(Some(&item.worker_id))?;
            let _ = store.remove_attention_for_worker(&item.worker_id)?;
            Ok(TurnBoundaryDecision::AutoFocus { item })
        }
        _ => Ok(TurnBoundaryDecision::Briefing { items }),
    }
}

/// Formats a Turn Boundary decision into the Orchestrator prompt text.
/// Returns `None` for `TurnBoundaryDecision::None`.
pub fn format_turn_boundary_prompt(decision: &TurnBoundaryDecision) -> Option<String> {
    match decision {
        TurnBoundaryDecision::None => None,
        TurnBoundaryDecision::AutoFocus { item } => {
            let needs = item
                .needs_from_user
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| format!(" Besoin pour avancer : {s}."))
                .unwrap_or_default();
            Some(format!(
                "[TURN_BOUNDARY:AUTO_FOCUS] Focus basculé sur \"{}\" ({}). Résumé : {}.{} Annonce-le en 1 phrase très courte (max 15 mots), sans préambule.",
                item.worker_name,
                item.reason.as_str(),
                item.summary,
                needs,
            ))
        }
        TurnBoundaryDecision::Briefing { items } => {
            let mut lines = Vec::with_capacity(items.len() + 1);
            lines.push(
                "[TURN_BOUNDARY:BRIEFING] Plusieurs Workers attendent (Focus inchangé). Briefing ultra-court : 1 bribe par Worker (nom + besoin), puis demande en 3-5 mots sur lequel passer :"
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
                lines.push(format!(
                    "- {} [{}]: {}{}",
                    item.worker_name,
                    item.reason.as_str(),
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
    worker_name: &str,
    summary: &str,
    needs_from_user: Option<&str>,
) -> String {
    let needs = needs_from_user
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!(" (needs: {s})"))
        .unwrap_or_default();
    format!("[CONTEXT_SYNC] {worker_name} completed in focused window: {summary}{needs}")
}

/// Convenience helper for converting an `AttentionItem` slice without mutating DB.
pub fn preview_turn_boundary(items: &[AttentionItem]) -> TurnBoundaryDecision {
    match items.len() {
        0 => TurnBoundaryDecision::None,
        1 => TurnBoundaryDecision::AutoFocus {
            item: items[0].clone(),
        },
        _ => TurnBoundaryDecision::Briefing {
            items: items.to_vec(),
        },
    }
}
