//! Orchestrator harness, PromptProfile seam, and unified RuntimeFrontend controller.

pub mod controller;
pub mod harness;
pub mod prompt;

pub use controller::OrchestratorController;
pub use harness::{
    HarnessConfig, HarnessEvent, OrchestratorHarness, OrchestratorHarnessHandle,
};
pub use prompt::{
    PromptContext, PromptProfile, UltraBriefBilingualProfile, build_session_config,
};
