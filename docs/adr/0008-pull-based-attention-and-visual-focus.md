---
status: accepted
---

# Pull-Based Attention Queue, State-Derived Membership, and Audio-Synchronized Visual Focus

Hypersession replaces automatic Turn Boundary announcements with a strictly pull-based Attention Queue derived directly from Agent status, paired with on-demand move-on evaluation, single-Agent auto focus, relaxed server-side VAD defaults, and audio-synchronized visual presentation that follows the Agent currently spoken about aloud.

This decision **partially supersedes ADR-0003**: it retains the backend LLM `TurnSummarizer` (which compacts each completed or blocked Agent turn into `status`, `summary`, and `needs_from_user`) while superseding ADR-0003's automatic Turn Boundary drain, keyboard-focused Attention Queue exemption, and unchanged-Focus confirmation rules.

## Decision

1. **100% pull-based voice updates**: The Orchestrator never speaks proactively on `RuntimeEvent::AttentionEnqueued` or `ModelEvent::TurnBoundary`, and never wakes from standby because an Agent finished, failed, or needs input. Instead, it refreshes session instructions silently when voice is idle so it stays aware of live Attention Queue state without interrupting active multi-turn dialogue.
2. **State-derived Attention Queue with urgency ordering**: Every active Agent whose status is neither `Running` nor `Archived` belongs to the Attention Queue, ordered by urgency tier (`NeedsInput`, then `Failed`, then `Completed`, then `Idle`) and FIFO (`created_at`, then `rowid`) within each tier. An `upsert_attention` refresh preserves `created_at` when the reason tier is unchanged. An Agent leaves the queue only when it transitions back to `Running` or is `Archived`, never simply because `switch_focus` inspected it or because a keyboard-initiated turn ran while its terminal window was focused.
3. **On-demand move-on pull evaluation (`drain_attention_queue`)**: When the user asks to move on or check waiting work, `drain_attention_queue` evaluates the Attention Queue while excluding the currently focused Agent (leaving it queued if still unarchived and not `Running`):
   - **0 other candidates (`TurnBoundaryDecision::None`)**: Reports running Agent summaries and whether the currently focused Agent is still open and waiting.
   - **1 other candidate (`TurnBoundaryDecision::FocusNext`)**: Shifts both logical Focus and visual presentation immediately to that Agent so the Orchestrator can discuss or address it directly.
   - **More than 1 other candidate (`TurnBoundaryDecision::Briefing`)**: Clears logical Focus to `None` without shifting terminal tabs, and returns the urgency-ordered candidate list for a concise spoken Briefing.
4. **Logical Focus vs. audio-synchronized visual Focus**: `DaemonRuntime::present_agent_visual` switches the terminal tab to an Agent without modifying logical Focus, the Attention Queue, or subscriber notifications. During Orchestrator speech, the harness aligns visual presentation with local playback timing (using `PlaybackRingBuffer::buffered_ms`) whenever an active Agent is named aloud, and cancels pending visual switches on barge-in, disconnect, sleep, error, or EOF.
5. **Single-Agent auto focus on targeted tools**: Targeted single-Agent operations (`read_agent_context`, `dispatch_to_agent`, `call_skill`, `cancel_agent`, `reset_agent_branch`, `control_agent_cli`) update both logical Focus and visual presentation via `switch_focus` so the user's view and the Orchestrator's target remain aligned.
6. **Patient server-side VAD defaults**: Across voice providers, turn detection defaults favor patience so natural thinking pauses do not trigger premature responses: OpenAI and ElevenLabs set `semantic_vad` with `eagerness: "low"`, and Gemini Live uses `END_SENSITIVITY_LOW` with `silenceDurationMs: 1800`.

## Considered Options

- **Pull-based queue + state-derived membership + visual Focus following (chosen)**: Eliminates mid-thought interruptions and unexpected standby wakes, guarantees the Attention Queue matches real Agent state, makes "move on" a single conversational step, and keeps terminal tabs visually aligned with spoken context.
- **Keep automatic Turn Boundary draining (ADR-0003)**: Conflates spoken reply boundaries with topic completion, repeatedly interrupts multi-turn exchanges, and lets queue state drift away from actual Agent status.
- **Manual snooze/acknowledge voice tools**: Adds unnecessary surface area when queue membership can stay strictly derived from Agent status (finish an Agent by archiving it or dispatching new work).

## Consequences

- **Partially supersedes ADR-0003**:
  - **Retained from ADR-0003**: Backend LLM `TurnSummarizer` producing compact structured turn updates (`status`, `summary`, `needs_from_user`) instead of streaming raw transcripts into Realtime.
  - **Superseded from ADR-0003**: Automatic draining at every spoken Turn Boundary, exempting focused keyboard-initiated turns from the Attention Queue, and keeping Focus unchanged while asking for confirmation when a single waiting Agent is evaluated.
- **Single source of truth for waiting work**: Newly created `Idle` Agents, adopted `Idle` Agents, `Completed`, `Failed`, and `NeedsInput` Agents all remain visible in the Attention Queue until they become `Running` or `Archived`.
- **Clear separation of presentation and targeting**: A multi-Agent Briefing can visually walk through each named Agent without corrupting logical Focus, while explicit single-Agent tools update both.
- **Cross-reference**: See [ADR-0003](0003-backend-summarizer-and-turn-boundary-queue.md) for the original decision and [ADR-0007](0007-modular-workspace-and-seams.md) for the workspace seams that host these behaviors.
