use hypersession_core::{PromptDialogueRole, PromptDialogueTurn};

/// Snapshot cursor identifying how much of the buffered spoken dialogue a tool
/// call consumed when it started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TranscriptWatermark {
    last_turn_id: u64,
    pending_delta_turn_id: Option<u64>,
    pending_delta_len: usize,
}

/// Buffers recent user and Orchestrator speech turns so tool calls can run
/// backend prompt refinement against fresh dialogue and clear only the portion
/// they consumed without dropping speech spoken while the tool ran.
#[derive(Debug)]
pub(crate) struct TranscriptBuffer {
    next_turn_id: u64,
    completed_turns: Vec<(u64, PromptDialogueTurn)>,
    pending_user_deltas: String,
    pending_delta_turn_id: Option<u64>,
}

impl Default for TranscriptBuffer {
    fn default() -> Self {
        Self {
            next_turn_id: 1,
            completed_turns: Vec::new(),
            pending_user_deltas: String::new(),
            pending_delta_turn_id: None,
        }
    }
}

impl TranscriptBuffer {
    fn alloc_turn_id(&mut self) -> u64 {
        let id = self.next_turn_id;
        self.next_turn_id = self.next_turn_id.saturating_add(1);
        id
    }

    pub(crate) fn has_user_speech(&self) -> bool {
        self.completed_turns
            .iter()
            .any(|(_, turn)| turn.role == PromptDialogueRole::User)
            || !self.pending_user_deltas.trim().is_empty()
    }

    pub(crate) fn push_user_delta(&mut self, delta: &str) {
        self.pending_user_deltas.push_str(delta);
        if self.pending_delta_turn_id.is_none() && !self.pending_user_deltas.trim().is_empty() {
            self.pending_delta_turn_id = Some(self.alloc_turn_id());
        }
    }

    pub(crate) fn complete_user_turn(&mut self, transcript: &str) {
        self.pending_user_deltas.clear();
        let pending_id = self.pending_delta_turn_id.take();
        if !transcript.trim().is_empty() {
            let id = pending_id.unwrap_or_else(|| self.alloc_turn_id());
            self.completed_turns.push((
                id,
                PromptDialogueTurn {
                    role: PromptDialogueRole::User,
                    text: transcript.to_string(),
                },
            ));
        }
    }

    pub(crate) fn complete_assistant_turn(&mut self, transcript: &str) {
        if !transcript.trim().is_empty() && self.has_user_speech() {
            let id = self.alloc_turn_id();
            self.completed_turns.push((
                id,
                PromptDialogueTurn {
                    role: PromptDialogueRole::Orchestrator,
                    text: transcript.to_string(),
                },
            ));
        }
    }

    pub(crate) fn snapshot(&self) -> (Vec<PromptDialogueTurn>, TranscriptWatermark) {
        let mut turns = Vec::with_capacity(self.completed_turns.len() + 1);
        let mut last_turn_id = 0u64;
        for (id, turn) in &self.completed_turns {
            last_turn_id = last_turn_id.max(*id);
            turns.push(turn.clone());
        }
        let (pending_delta_turn_id, pending_delta_len) =
            if !self.pending_user_deltas.trim().is_empty() {
                if let Some(pid) = self.pending_delta_turn_id {
                    last_turn_id = last_turn_id.max(pid);
                }
                turns.push(PromptDialogueTurn {
                    role: PromptDialogueRole::User,
                    text: self.pending_user_deltas.trim().to_string(),
                });
                (self.pending_delta_turn_id, self.pending_user_deltas.len())
            } else {
                (None, 0)
            };
        (
            turns,
            TranscriptWatermark {
                last_turn_id,
                pending_delta_turn_id,
                pending_delta_len,
            },
        )
    }

    pub(crate) fn clear_up_to(&mut self, wm: TranscriptWatermark) {
        self.completed_turns.retain(|(id, _)| *id > wm.last_turn_id);
        if wm.pending_delta_turn_id.is_some()
            && self.pending_delta_turn_id == wm.pending_delta_turn_id
        {
            if self.pending_user_deltas.len() <= wm.pending_delta_len {
                self.pending_user_deltas.clear();
                self.pending_delta_turn_id = None;
            } else if self.pending_user_deltas.is_char_boundary(wm.pending_delta_len) {
                let remaining = self.pending_user_deltas[wm.pending_delta_len..]
                    .trim_start()
                    .to_string();
                if remaining.is_empty() {
                    self.pending_user_deltas.clear();
                    self.pending_delta_turn_id = None;
                } else {
                    self.pending_user_deltas = remaining;
                    self.pending_delta_turn_id = Some(self.alloc_turn_id());
                }
            }
        }
        if let Some(first_user_idx) = self
            .completed_turns
            .iter()
            .position(|(_, turn)| turn.role == PromptDialogueRole::User)
        {
            self.completed_turns.drain(..first_user_idx);
        } else {
            self.completed_turns.clear();
        }
    }

    pub(crate) fn clear(&mut self) {
        self.completed_turns.clear();
        self.pending_user_deltas.clear();
        self.pending_delta_turn_id = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assistant_turns_ignored_without_user_speech() {
        let mut buf = TranscriptBuffer::default();
        buf.complete_assistant_turn("Hello, how can I help?");
        assert!(!buf.has_user_speech());
        let (turns, _) = buf.snapshot();
        assert!(turns.is_empty());
    }

    #[test]
    fn clear_up_to_preserves_subsequent_user_and_assistant_turns() {
        let mut buf = TranscriptBuffer::default();
        buf.push_user_delta("first request");
        buf.complete_user_turn("first request");
        buf.complete_assistant_turn("dispatching now");

        let (snap, wm) = buf.snapshot();
        assert_eq!(snap.len(), 2);

        buf.push_user_delta("second request");
        buf.complete_user_turn("second request");
        buf.clear_up_to(wm);

        let (after, _) = buf.snapshot();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].role, PromptDialogueRole::User);
        assert_eq!(after[0].text, "second request");
    }

    #[test]
    fn clear_up_to_trims_only_consumed_pending_delta_prefix() {
        let mut buf = TranscriptBuffer::default();
        buf.push_user_delta("fix the bug");
        let (snap, wm) = buf.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].text, "fix the bug");

        buf.push_user_delta(" and add tests");
        buf.clear_up_to(wm);

        let (after, _) = buf.snapshot();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].text, "and add tests");
    }

    #[test]
    fn clear_up_to_drops_leading_orphan_assistant_turns() {
        let mut buf = TranscriptBuffer::default();
        buf.complete_user_turn("run tests");
        let (_, wm) = buf.snapshot();
        buf.complete_assistant_turn("running them");
        buf.clear_up_to(wm);

        assert!(!buf.has_user_speech());
        assert!(buf.snapshot().0.is_empty());
    }
}
