---
status: partially superseded by ADR-0008
---

# Backend LLM Summarizer and Turn-Boundary Attention Queue

> **Superseding note**: [ADR-0008](0008-pull-based-attention-and-visual-focus.md) partially supersedes this decision. The backend LLM `TurnSummarizer` (producing compact `status`, `summary`, and `needs_from_user` updates) is **retained**. The automatic Turn Boundary drain, keyboard-focused Attention Queue exemption, and unchanged-Focus confirmation rules below are **superseded** by the pull-based, state-derived Attention Queue and audio-synchronized visual Focus model in ADR-0008.

A lightweight backend LLM summarizes each completed or blocked Worker turn into a compact structured update (`status`, `summary`, `needs_from_user`) instead of streaming raw transcripts into the Realtime session. Updates enter an Attention Queue drained only at a Turn Boundary so background Workers never interrupt mid-sentence.

## Considered Options

- **Backend summarizer + Turn-Boundary queue**: Keeps Realtime context small and latency low while giving the Orchestrator actionable summaries and on-demand deep reads.
- **Full raw transcripts in Realtime**: Blows up token budget and degrades voice latency across concurrent Workers.
- **Immediate voice interruption**: Disrupts active discussion and yanks UI Focus away from the current Worker.

## Consequences

- When one or more Workers wait at a Turn Boundary, the Orchestrator keeps Focus unchanged, names the waiting Worker(s) and their current state, asks for confirmation before moving on, and shifts Focus only after user confirmation.
- Direct keyboard-initiated turns in a Worker sync silently to the Orchestrator's context when that Worker's terminal window is focused, and enter the Attention Queue only when unfocused, blocked on input, or failed.
