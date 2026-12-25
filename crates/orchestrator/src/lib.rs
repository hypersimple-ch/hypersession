//! Orchestrator harness, PromptProfile seam, and unified RuntimeFrontend controller.

pub mod controller;
pub mod harness;
pub mod prompt;
mod tool_runner;
mod transcript_buffer;
mod visual_focus;

pub use controller::OrchestratorController;
pub use harness::{
    HarnessConfig, HarnessEvent, OrchestratorHarness, OrchestratorHarnessHandle,
};
pub use prompt::{
    COMPACT_KEEP_RECENT_ENTRIES, COMPACT_MIN_UNCOMPACTED_CHARS, COMPACT_MIN_UNCOMPACTED_ENTRIES,
    DEFAULT_HISTORY_CHAR_BUDGET, MAX_HISTORY_ENTRIES, MAX_HISTORY_ENTRY_CHARS, MAX_RECENT_PROJECTS,
    PromptContext, PromptProfile, UltraBriefBilingualProfile, build_orchestrator_instructions,
    build_session_config, build_session_config_with_mode, compact_orchestrator_history,
    format_conversation_history, format_conversation_history_with_agents,
};
