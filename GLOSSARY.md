# Hypersession

Voice-first coordination layer that lets a user steer multiple concurrent coding agents through a single spoken conversation.

## Language

**Hypersession**:
A voice-led working session that coordinates multiple concurrent Agents from a single conversation.
_Avoid_: voice layer, main session

**Orchestrator**:
The conversational voice coordinator the user speaks with to discuss progress, dispatch requests to Agents, and receive updates without editing code directly.
_Avoid_: voice agent, agent de discussion, router

**Agent**:
An external coding agent, either adopted from an already-running session or spawned for a new task, that works autonomously and escalates only when finished, blocked on clarification, or failed. Lifecycle states are `Idle`, `Running`, `NeedsInput`, `Completed`, `Failed`, `Interrupted` (stopped unexpectedly without a clean exit, retaining its identity, `previous_status`, and reserved git worktree until restored or archived), and `Archived`.
_Avoid_: worker, subagent, session, tab

**Focus**:
The logical Agent currently targeted by the Orchestrator as the active subject of conversation. Logical Focus updates when the user asks to switch Focus, moves on to a single waiting Agent, or targets a specific Agent with a query or tool call, and clears to none during a multi-Agent Briefing. Visual presentation can follow an Agent being spoken about aloud (via audio-synchronized terminal switching) without changing logical Focus; browsing other Agents directly does not shift logical Focus.
_Avoid_: active chat, selected window, active tab

## Coordination

**Dispatch**:
An autonomous request or follow-up sent by the Orchestrator to an Agent whenever the Orchestrator lacks context to answer or the user issues a directive.
_Avoid_: forward, prompt relay

**Attention Queue**:
The state-derived, urgency-ordered list of every active Agent that is neither `Running` nor `Archived` (`NeedsInput`, then `Failed`, then `Interrupted`, then `Completed`, then `Idle`, and FIFO within each tier). An Agent leaves the Attention Queue only when it transitions back to `Running` or is `Archived`, never merely because Focus shifted to inspect it.
_Avoid_: notification queue, inbox, event buffer

**Turn Boundary**:
A user-initiated pull point (such as asking to move on or check waiting work) where the Orchestrator explicitly evaluates the Attention Queue, excluding the currently focused Agent while keeping it queued. Automatic spoken-reply draining is no longer used.
_Avoid_: pause, idle window, automatic drain

**Briefing**:
A concise, urgency-ordered spoken summary of every waiting Agent returned by an on-demand pull evaluation when multiple other Agents wait in the Attention Queue. Logical Focus clears to none while visual presentation follows each Agent as it is named aloud so the user can pick the next Focus.
_Avoid_: digest, status dump
