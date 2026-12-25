//! Orchestrator harness, PromptProfile seam, and unified RuntimeFrontend controller.

pub mod controller;
pub mod harness;
pub mod prompt;

pub use controller::OrchestratorController;
pub use harness::{
    HarnessConfig, HarnessEvent, OrchestratorHarness, OrchestratorHarnessHandle,
};
pub use prompt::{
    DEFAULT_HISTORY_CHAR_BUDGET, MAX_HISTORY_ENTRIES, MAX_HISTORY_ENTRY_CHARS, PromptContext,
    PromptProfile, UltraBriefBilingualProfile, build_orchestrator_instructions,
    build_session_config, format_conversation_history, format_conversation_history_with_workers,
};
