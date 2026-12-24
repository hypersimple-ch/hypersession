pub mod attention;
pub mod config;
pub mod store;
pub mod summarizer;
pub mod types;

pub use attention::{
    evaluate_turn_boundary, format_silent_context_sync, format_turn_boundary_prompt,
    preview_turn_boundary,
};
pub use config::{AppConfig, ConfigError, default_socket_path, expand_tilde};
pub use store::{Store, StoreError};
pub use summarizer::{
    SUMMARIZER_SYSTEM_PROMPT, SummaryInput, SummaryResult, TranscriptExcerpt, TurnSummarizer,
    build_user_prompt, compact_text, deterministic_fallback_summary,
};
pub use types::*;
