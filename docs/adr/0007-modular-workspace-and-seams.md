---
status: accepted
---

# Modular 8-Crate Workspace and Five Architectural Seams

Hypersession is organized as a strictly acyclic 8-crate Rust workspace separating domain contracts, Worker backends, conversational voice models, Orchestrator tools, the Orchestrator agent loop, the TUI frontend, and the thin CLI composition root along five deep, swappable seams.

## Crate Dependency DAG

```
hypersession-core          (external deps only)
├── hypersession-tui       → hypersession-core
├── hypersession-voice     → hypersession-core
├── hypersession-terminal  → hypersession-core
│   └── hypersession-daemon → hypersession-core, hypersession-terminal
│       └── hypersession-tools → hypersession-core, hypersession-daemon, hypersession-terminal
│           └── hypersession-orchestrator → hypersession-core, hypersession-daemon, hypersession-tools, hypersession-voice
└── hypersession-cli       → all 7 library crates (thin composition root)
```

## Five Seams

1. **Frontend seam (`RuntimeFrontend` + `hypersession-tui`)**: All UI reads, live revision subscriptions, and commands pass through a serializable interface in `hypersession-core`, allowing the Ratatui TUI (and any future local or remote Web frontend) to stay isolated from daemon, tool, and voice internals.
2. **Conversational model seam (`RealtimeModel` / `RealtimeSession` + `hypersession-voice`)**: OpenAI Realtime, ElevenLabs Realtime, and Gemini Live live in isolated provider adapters accepting dynamic instructions and provider-neutral `ToolSpec` definitions. Hardware audio and embedded AEC3 remain behind `AudioIo`. `hypersession-voice` holds no SQLite `Store`, no Orchestrator prompts, and no hardcoded tool definitions.
3. **Worker backend seam (`WorkerBackend` + `hypersession-terminal` / `hypersession-daemon`)**: Worker discovery, spawning, dispatch, cancellation, CLI controls, clarifying-question delivery, and optional visual presentation sit behind `WorkerBackend`. `hypersession-daemon` operates purely as the Worker control plane with logical Focus and zero dependency on `hypersession-voice`.
4. **Tools seam (`Tool`, `ToolContext`, `ToolRegistry` + `hypersession-tools`)**: Each of the 14 built-in Worker tools co-locates its schema and execution in one module, grouped by domain with runtime per-tool and per-group enable/disable notifications and single-entry SQLite logging.
5. **Orchestrator harness seam (`OrchestratorHarness`, `PromptProfile`, `OrchestratorController` + `hypersession-orchestrator`)**: Consolidates prompt assembly, standby/pre-roll/wake, barge-in, streaming transcripts, tool-call dispatch/cancellation, Turn Boundary Attention Queue draining, and the unified `RuntimeFrontend` controller.

## Considered Options

- **8-crate workspace with five seams (chosen)**: Enforces acyclic boundaries at compile time via Cargo, enables independent testing and future swapping (Web UI, non-Kitty Workers, MCP tools, new voice providers), and preserves 100% of current single-process behavior.
- **Keeping the 5-crate layout**: Leaves tools split between voice and daemon, keeps `daemon` depending on `voice`, and leaves the TUI inside `cli`.
- **Dynamic plugins / runtime IPC between crates**: Adds serialization and operational overhead without benefiting the single-process binary.

## Consequences

- **Deliberately relaxes ADR-0005**: Kitty remains the active `WorkerBackend` implementation for `agy` and `omp`, but Focus becomes purely logical and Worker operations sit behind `WorkerBackend` so non-Kitty backends (Claude Code, Codex, ACP, SSH, headless) can be added later without changing `daemon`, `tools`, or `orchestrator`.
- **Retains ADR-0003's summarizer; updated by ADR-0008**: Backend LLM `TurnSummarizer` remains intact, while [ADR-0008](0008-pull-based-attention-and-visual-focus.md) supersedes ADR-0003's automatic Turn Boundary drain, keyboard-focused queue exemption, and unchanged-Focus confirmation rules with a pull-based, state-derived Attention Queue and audio-synchronized visual Focus.
- **Preserves ADR-0006**: Hypersession remains a single-process Rust binary with embedded pure-Rust AEC3, Unix `ctl` socket (`$XDG_RUNTIME_DIR/hypersession.sock`), Command-Center TUI, `--headless` mode, and fast zero-Tokio `hook agy`.
- `hypersession-cli` contains only argument parsing, fast synchronous `hook agy`, `ctl`, `install`, and top-level wiring of the 7 library crates.
