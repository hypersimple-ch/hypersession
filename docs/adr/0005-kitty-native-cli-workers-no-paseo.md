---
status: accepted
---

# Terminal-Native CLI Workers via Kitty and Hybrid I/O (No Paseo or ACP)

Hypersession drives `agy` and `omp` coding-agent Workers directly in Kitty (`unix:/tmp/kitty-*`) instead of routing through Paseo or ACP, adopting already-running CLI sessions and spawning new git-worktree Workers in Kitty tabs. Removing the Paseo/ACP abstraction unlocks CLI-native controls (`/model`, `/effort`, `plan` mode, `/compact`, `/clear`) and eliminates external daemon dependencies.

## Considered Options

- **Kitty-first + hybrid native I/O (chosen)**: Observe state and context via self-contained `agy` hooks, an `omp` extension, and on-disk JSONL transcripts (with `kitty @ get-text` fallback). Write to `agy` via Kitty (`send-text` bracketed paste, `Esc`, slash commands) and to `omp` via a lightweight Unix-socket IPC in its extension (with Kitty fallback).
- **Paseo sidecar / direct ACP**: Uniform protocol, but hides CLI-native commands and duplicates session lifecycle.
- **100% Kitty terminal I/O for both CLIs**: Single injection path, but makes answering structured `omp` `ask` forms and mid-flight steering brittle.
- **Managed PTY multiplexer (terminal-agnostic)**: Decouples from Kitty, but forces reimplementing terminal multiplexing and loses native Kitty window/tab control.

## Consequences

- Hypersession is **self-contained**: it ships and installs its own `agy` hooks and `omp` extension without depending on `hyperagy` (while remaining non-destructive if `hyperagy` is also installed).
- **Focus is unidirectional (`voice → Kitty`)**: `switch_focus` brings the target Worker's Kitty window forward via `kitty @ focus-window`, while manual Kitty tab navigation never hijacks the Orchestrator's Focus.
- **`agy` `ask_question` prompts**: captured structurally from `PreToolUse(ask_question)` hook payloads so the Orchestrator reads options aloud and answers via Kitty keypresses (number/arrows/Other + text), falling back to `Esc` + normal prompt on mismatch.
- **`agy` mid-flight Dispatch**: defaults to `steer` (mid-turn delivery after the current step without cancelling, via `alt+m` / `prompt.submit_alternate` or `Enter` depending on `agy`'s `queuedMessages` setting); `queue` defers until turn end; `interrupt` sends `Esc` first only on explicit request.
- Replaces ADR-0001 and ADR-0004; the existing Bun/Web/Paseo stack in this repo will be cleanly replaced by a Rust Cargo workspace.
