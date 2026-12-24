use hypersession_core::{AttentionItem, Store, ToolSpec, Worker};
use hypersession_voice::{
    DEFAULT_HISTORY_CHAR_BUDGET, MAX_HISTORY_ENTRIES, OrchestratorPromptContext, SessionConfig,
    build_orchestrator_instructions, format_conversation_history,
};

/// Snapshot of dynamic runtime state fed into a `PromptProfile`.
#[derive(Debug, Clone, Default)]
pub struct PromptContext {
    pub workers: Vec<Worker>,
    pub focused_worker_id: Option<String>,
    pub attention_queue: Vec<AttentionItem>,
    pub history_text: Option<String>,
    pub resumed_from_sleep: bool,
}

/// Seam for assembling the Orchestrator's system instructions from dynamic state.
pub trait PromptProfile: Send + Sync {
    fn build_instructions(&self, ctx: &PromptContext) -> String;
}

/// Default profile preserving Hypersession's ultra-brief bilingual voice rules,
/// autonomous dispatch rules, Turn Boundary semantics, and dynamic Workers/Focus/
/// Attention Queue/resume history sections.
#[derive(Debug, Default, Clone, Copy)]
pub struct UltraBriefBilingualProfile;

impl PromptProfile for UltraBriefBilingualProfile {
    fn build_instructions(&self, ctx: &PromptContext) -> String {
        let prompt_ctx = OrchestratorPromptContext {
            attention_queue: ctx.attention_queue.clone(),
            history_text: ctx.history_text.clone(),
            resumed_from_sleep: ctx.resumed_from_sleep,
        };
        build_orchestrator_instructions(&ctx.workers, ctx.focused_worker_id.as_deref(), &prompt_ctx)
    }
}

/// Builds a provider-neutral `SessionConfig` by reading live Workers, Focus,
/// Attention Queue, and recent conversation history from `store`.
pub fn build_session_config(
    profile: &dyn PromptProfile,
    store: &Store,
    tools: Vec<ToolSpec>,
    resumed_from_sleep: bool,
) -> SessionConfig {
    let workers = store.list_workers(false).unwrap_or_default();
    let focused_worker_id = store.get_focus().unwrap_or(None);
    let attention_queue = store.list_attention().unwrap_or_default();
    let messages = store
        .list_orchestrator_messages(MAX_HISTORY_ENTRIES)
        .unwrap_or_default();
    let history_text = format_conversation_history(&messages, DEFAULT_HISTORY_CHAR_BUDGET);

    let ctx = PromptContext {
        workers,
        focused_worker_id,
        attention_queue,
        history_text,
        resumed_from_sleep,
    };

    SessionConfig {
        instructions: profile.build_instructions(&ctx),
        tools,
    }
}
