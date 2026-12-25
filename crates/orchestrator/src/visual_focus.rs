use std::collections::VecDeque;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AgentRef {
    pub(crate) id: String,
    pub(crate) name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingVisualSwitch {
    due_at: tokio::time::Instant,
    agent_id: String,
}

/// Scans streaming assistant transcript deltas across chunk boundaries for
/// active (non-`Archived`) Agent names using case-insensitive word-boundary matching,
/// deduplicating consecutive mentions of the same Agent, and schedules visual-only
/// presentation switches aligned with local audio playback timing.
#[derive(Debug, Default)]
pub(crate) struct VisualFocusFollower {
    rolling: String,
    prev_was_word_char: bool,
    last_agent_id: Option<String>,
    pending_switches: VecDeque<PendingVisualSwitch>,
}

impl VisualFocusFollower {
    fn is_word_char(c: char) -> bool {
        c.is_alphanumeric() || c == '_'
    }

    pub(crate) fn push_delta(&mut self, delta: &str, active_agents: &[AgentRef]) -> Vec<String> {
        self.rolling.push_str(delta);
        self.scan(active_agents, false)
    }

    pub(crate) fn flush(&mut self, active_agents: &[AgentRef]) -> Vec<String> {
        let matched = self.scan(active_agents, true);
        self.reset_scanner();
        matched
    }

    pub(crate) fn schedule_switches(
        &mut self,
        agent_ids: Vec<String>,
        delay_ms: u64,
        now: tokio::time::Instant,
    ) {
        if agent_ids.is_empty() {
            return;
        }
        let base_due = now + Duration::from_millis(delay_ms);
        for agent_id in agent_ids {
            let due_at = self
                .pending_switches
                .back()
                .map_or(base_due, |prev| prev.due_at.max(base_due));
            self.pending_switches
                .push_back(PendingVisualSwitch { due_at, agent_id });
        }
    }

    pub(crate) fn drain_due_switches(&mut self, now: tokio::time::Instant) -> Vec<String> {
        let mut due = Vec::new();
        while self
            .pending_switches
            .front()
            .is_some_and(|item| item.due_at <= now)
        {
            if let Some(item) = self.pending_switches.pop_front() {
                due.push(item.agent_id);
            }
        }
        due
    }

    pub(crate) fn has_pending(&self) -> bool {
        !self.pending_switches.is_empty()
    }

    pub(crate) async fn sleep_until_next(&self) {
        if let Some(front) = self.pending_switches.front() {
            tokio::time::sleep_until(front.due_at).await;
        } else {
            std::future::pending::<()>().await;
        }
    }

    pub(crate) fn cancel(&mut self) {
        self.pending_switches.clear();
        self.reset_scanner();
    }

    fn reset_scanner(&mut self) {
        self.rolling.clear();
        self.prev_was_word_char = false;
        self.last_agent_id = None;
    }

    fn scan(&mut self, active_agents: &[AgentRef], flush: bool) -> Vec<String> {
        if self.rolling.is_empty() {
            return Vec::new();
        }

        let mut candidates: Vec<(&str, Vec<char>)> = active_agents
            .iter()
            .filter_map(|agent| {
                let trimmed = agent.name.trim();
                if trimmed.is_empty() {
                    return None;
                }
                let chars: Vec<char> = trimmed.to_lowercase().chars().collect();
                if chars.is_empty() {
                    None
                } else {
                    Some((agent.id.as_str(), chars))
                }
            })
            .collect();
        if candidates.is_empty() {
            if flush {
                self.rolling.clear();
                self.prev_was_word_char = false;
            }
            return Vec::new();
        }
        // Longest name first so e.g. "alpha-api" beats "alpha" at the same offset.
        candidates.sort_by(|a, b| b.1.len().cmp(&a.1.len()));
        let max_pat_chars = candidates[0].1.len();

        let mut lower: Vec<(char, usize, usize)> = Vec::with_capacity(self.rolling.len());
        for (orig_start, c) in self.rolling.char_indices() {
            let orig_end = orig_start + c.len_utf8();
            for lc in c.to_lowercase() {
                lower.push((lc, orig_start, orig_end));
            }
        }

        let mut emitted = Vec::new();
        let mut consumed_byte = 0usize;
        let mut i = 0usize;
        let mut pending_end_match_start: Option<usize> = None;

        while i < lower.len() {
            let start_ok = if i == 0 {
                !self.prev_was_word_char
            } else {
                !Self::is_word_char(lower[i - 1].0)
            };

            if start_ok {
                let mut matched_len = None;
                let mut matched_id = None;
                for (id, pat) in &candidates {
                    let plen = pat.len();
                    if i + plen <= lower.len()
                        && pat
                            .iter()
                            .enumerate()
                            .all(|(k, &pc)| lower[i + k].0 == pc)
                    {
                        if i + plen < lower.len() {
                            if !Self::is_word_char(lower[i + plen].0) {
                                matched_len = Some(plen);
                                matched_id = Some(*id);
                                break;
                            }
                        } else if flush {
                            matched_len = Some(plen);
                            matched_id = Some(*id);
                            break;
                        } else {
                            // Touching end of current delta without trailing delimiter;
                            // retain from here until more text or completion arrives.
                            pending_end_match_start = Some(lower[i].1);
                            break;
                        }
                    }
                }

                if let (Some(plen), Some(id)) = (matched_len, matched_id) {
                    if self.last_agent_id.as_deref() != Some(id) {
                        self.last_agent_id = Some(id.to_string());
                        emitted.push(id.to_string());
                    }
                    consumed_byte = lower[i + plen - 1].2;
                    i += plen;
                    continue;
                }
                if pending_end_match_start.is_some() {
                    break;
                }
            }
            i += 1;
        }

        if flush {
            self.rolling.clear();
            self.prev_was_word_char = false;
            return emitted;
        }

        let mut trim_to = consumed_byte;
        if let Some(pending_start) = pending_end_match_start {
            trim_to = trim_to.max(pending_start);
        } else if self.rolling.len().saturating_sub(trim_to) > max_pat_chars.saturating_mul(4) + 64
        {
            // Bound rolling buffer while keeping enough suffix for any cross-chunk Agent name.
            let keep_min = max_pat_chars.saturating_mul(4) + 8;
            let raw_target = self.rolling.len().saturating_sub(keep_min);
            if raw_target > trim_to {
                let safe_target = self
                    .rolling
                    .char_indices()
                    .map(|(idx, _)| idx)
                    .find(|&idx| idx >= raw_target)
                    .unwrap_or(self.rolling.len());
                trim_to = safe_target;
            }
        }

        if trim_to > 0 {
            if let Some(last_trimmed) = self.rolling[..trim_to].chars().next_back() {
                self.prev_was_word_char = Self::is_word_char(last_trimmed);
            }
            self.rolling.drain(..trim_to);
        }

        emitted
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agents() -> Vec<AgentRef> {
        vec![
            AgentRef {
                id: "id-alpha".to_string(),
                name: "alpha".to_string(),
            },
            AgentRef {
                id: "id-alpha-api".to_string(),
                name: "alpha-api".to_string(),
            },
            AgentRef {
                id: "id-beta".to_string(),
                name: "Beta".to_string(),
            },
        ]
    }

    #[test]
    fn matches_across_chunks_with_longest_name_and_dedups() {
        let mut follower = VisualFocusFollower::default();
        let list = agents();

        assert!(follower.push_delta("Checking al", &list).is_empty());
        assert_eq!(follower.push_delta("pha-api now, ", &list), vec!["id-alpha-api"]);
        // Consecutive mention of same agent is deduplicated.
        assert!(follower.push_delta("alpha-api finished. ", &list).is_empty());
        // Word boundary prevents partial match inside "alphabet".
        assert!(follower.push_delta("alphabet ", &list).is_empty());
        // Flush emits agent name touching end of stream.
        assert!(follower.push_delta("Switching to beta", &list).is_empty());
        assert_eq!(follower.flush(&list), vec!["id-beta"]);
    }

    #[test]
    fn schedules_and_drains_due_switches_in_order() {
        let mut follower = VisualFocusFollower::default();
        let start = tokio::time::Instant::now();
        follower.schedule_switches(vec!["a".to_string(), "b".to_string()], 50, start);
        assert!(follower.has_pending());
        assert!(follower.drain_due_switches(start + Duration::from_millis(10)).is_empty());
        assert_eq!(
            follower.drain_due_switches(start + Duration::from_millis(50)),
            vec!["a", "b"]
        );
        assert!(!follower.has_pending());
    }

    #[test]
    fn cancel_clears_pending_switches_and_scanner_state() {
        let mut follower = VisualFocusFollower::default();
        let list = agents();
        let start = tokio::time::Instant::now();
        assert_eq!(follower.push_delta("alpha ", &list), vec!["id-alpha"]);
        follower.schedule_switches(vec!["id-alpha".to_string()], 100, start);

        follower.cancel();
        assert!(!follower.has_pending());
        // After cancel, mentioning alpha again emits because dedup state was reset.
        assert_eq!(follower.push_delta("alpha ", &list), vec!["id-alpha"]);
    }
}
