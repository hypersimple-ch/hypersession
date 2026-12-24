---
status: accepted
---

# Backend LLM Summarizer and Turn-Boundary Attention Queue

A lightweight backend LLM summarizes each completed or blocked Worker turn into a compact structured update (`status`, `summary`, `needs_from_user`) instead of streaming raw transcripts into the Realtime session. Updates enter an Attention Queue drained only at a Turn Boundary so background Workers never interrupt mid-sentence.

## Considered Options

- **Backend summarizer + Turn-Boundary queue**: Keeps Realtime context small and latency low while giving the Orchestrator actionable summaries and on-demand deep reads.
- **Full raw transcripts in Realtime**: Blows up token budget and degrades voice latency across concurrent Workers.
- **Immediate voice interruption**: Disrupts active discussion and yanks UI Focus away from the current Worker.

## Consequences

- When one Worker waits at a Turn Boundary, the Orchestrator announces it and automatically shifts Focus to it.
- When multiple Workers wait, the Orchestrator delivers a Briefing of what each needs and shifts Focus only after the user chooses.
- Direct keyboard-initiated turns in a Worker sync silently to the Orchestrator's context when that Worker's terminal window is focused, and enter the Attention Queue only when unfocused, blocked on input, or failed.
