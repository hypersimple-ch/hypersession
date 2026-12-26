pub mod attention;
pub mod browser;
pub mod config;
pub mod frontend;
pub mod logging;
pub mod projects;
pub mod settings_options;
pub mod store;
pub mod summarizer;
#[cfg(feature = "test-support")]
pub mod test_support;
pub mod types;

pub use attention::{
    agent_priority_rank, attention_reason_for_status, cmp_agents_by_attention_priority,
    default_attention_summary, derive_attention_items, evaluate_turn_boundary,
    format_turn_boundary_prompt, format_turn_boundary_prompt_with_questions, preview_turn_boundary,
};
pub use browser::{
    BROWSER_LIST_MAX_TABS, BrowserBackend, BrowserCloseResult, BrowserError, BrowserFocusResult,
    BrowserHideResult, BrowserListResult, BrowserOpenRequest, BrowserOpenResult, BrowserTab,
    DEFAULT_SPECIAL_WORKSPACE, NoopBrowserBackend, normalize_web_tabs, validate_web_url,
};
pub use config::{
    AppConfig, ConfigError, DEFAULT_AGENT_CLI, DEFAULT_ELEVENLABS_TURN_EAGERNESS,
    DEFAULT_GEMINI_VAD_SILENCE_DURATION_MS, DEFAULT_PROMPT_CLARIFICATION_MODE,
    DEFAULT_TUI_FOCUS_SHORTCUT, ShortcutSpec, default_chrome_socket_path, default_db_path,
    default_socket_path, expand_tilde, legacy_dotenv_paths, log_path_for_db,
    normalize_elevenlabs_turn_eagerness, parse_shortcut,
};
pub use frontend::{
    FrontendCommand, FrontendError, FrontendOutcome, FrontendSnapshot, RuntimeFrontend,
    StreamingMessage, ToolSummary,
};
pub use logging::{MAX_LOG_FILE_BYTES, RotatingLogFile};
pub use projects::{
    DEFAULT_PROJECT_SCAN_DEPTH, DiscoveredProject, ProjectResolveError, discover_projects,
    project_name, resolve_project, resolve_recent_project_names,
};
pub use settings_options::{
    AGY_AGENT_MODEL_FALLBACK_OPTIONS, ELEVENLABS_REALTIME_VOICE_FALLBACK_OPTIONS,
    GEMINI_API_BASE_URL_OPTIONS, GEMINI_LIVE_MODEL_FALLBACK_OPTIONS,
    GEMINI_SUMMARIZER_MODEL_FALLBACK_OPTIONS, OMP_AGENT_MODEL_FALLBACK_OPTIONS,
    OPENAI_REALTIME_MODEL_FALLBACK_OPTIONS, OPENAI_SUMMARIZER_MODEL_FALLBACK_OPTIONS,
    OptionChoice, SettingsDiscoveryOptions, SettingsOptionCatalog, discover_settings_options,
    discover_settings_options_with,
};
pub use store::{
    ArchiveOutcome, LiveHandle, ResolveMode, RestoreHandle, Store, StoreError, StoreSnapshot,
};
pub use summarizer::{
    DEFAULT_MAX_CLARIFICATION_ROUNDS, HISTORY_COMPACTION_SYSTEM_PROMPT,
    MAX_COMPACTED_HISTORY_CHARS, PROMPT_GATE_SYSTEM_PROMPT, PROMPT_REFINEMENT_SYSTEM_PROMPT,
    PromptAgentContext, PromptDialogueRole, PromptDialogueTurn, PromptGateInput,
    PromptGateOutcome, PromptRefinementInput, PromptRefinementMode, SUMMARIZER_SYSTEM_PROMPT,
    SummaryInput, SummaryResult, TranscriptExcerpt, TurnSummarizer, build_user_prompt,
    compact_text, deterministic_compact_history, deterministic_fallback_gate_prompt,
    deterministic_fallback_refined_prompt, deterministic_fallback_summary,
};
pub use types::*;
