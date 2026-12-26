pub mod adapters;
pub mod backend;
pub mod browser;
pub mod chrome_bridge;
pub mod compositor;
pub mod discovery;
pub mod git;
pub mod hook;
pub mod installer;
pub mod kitty;
pub mod proc;
pub mod questions;
pub mod run_agent;
pub mod skills;
#[cfg(feature = "test-support")]
pub mod test_support;
pub mod transcripts;
pub mod transport;
pub mod tui_focus;

// Re-export the genuine crate seams and caller-required operations.
// Internal parsers/helpers remain accessible via their submodules (e.g.
// `adapters`, `compositor`, `git`, `hook`, `installer`, `kitty`, `proc`,
// `questions`, `run_agent`, `skills`, `transcripts`, `transport`).
pub use adapters::{
    AgyDispatchConfig, AgyQueuedMessagesMode, AgentTarget, CliControlAction,
    DEFAULT_AGY_ALTERNATE_SUBMIT_KEY, cancel_agy, cancel_omp, control_agy,
    control_agy_with_delay, control_omp, dispatch_agy, dispatch_agy_slash_command_with_config,
    dispatch_agy_with_config, dispatch_omp, dispatch_slash_command, format_updated_effort,
    infer_effort_from_model_name, list_omp_models, parse_agy_statusline_model_and_effort,
};
pub use backend::{
    AgentBackend, AgentContext, AgentLivenessReport, DEFAULT_RESTORE_PROMPT, KittyAgentBackend,
    RestoreAgentRequest, SpawnAgentRequest, SpawnedAgentHandle, resolve_transcript_path,
};
pub use browser::{
    ChromeBridgeHandle, ChromeBrowserBackend, resolve_chrome_binary, shell_single_quote,
};
pub use chrome_bridge::{
    BridgeAction, BridgeRequest, BridgeResponse, DEFAULT_BRIDGE_REQUEST_TIMEOUT,
    MAX_NATIVE_MESSAGE_BYTES, read_native_message, run_chrome_host_bridge, write_native_message,
};
pub use compositor::{
    ActiveWindow, ActiveWorkspace, CompositorClient, CompositorControl, CompositorError,
    HyprlandCompositor, check_dispatch_response, normalize_special_workspace,
    parse_active_window_json, parse_active_workspace_json, parse_clients_json,
    parse_monitors_special_workspace_visible,
};
pub use discovery::{DescriptorSource, DiscoveredAgent, DiscoveryPaths, discover_agents};
pub use git::{
    DEFAULT_DIFF_MAX_BYTES, GitError, GitMetadata, acquire_worktree_from_pool, branch_exists,
    checkout_existing_branch, checkout_new_branch, create_worktree, create_worktree_from,
    get_uncommitted_diff, is_worktree_dirty, list_repo_worktrees, next_worktree_slot_path,
    remove_worktree, reset_worktree_branch, resolve_base_branch, resolve_git_metadata,
    slugify_branch_name, validate_branch_name, worktree_base_name,
};
pub use hook::{HookEnv, handle_agy_hook, parse_ask_question_payload};
pub use installer::{
    CHROME_NATIVE_HOST_NAME, InstallOptions, OMP_EXTENSION_FILENAME, OMP_EXTENSION_SOURCE,
    apply_tui_focus_shortcut, derive_chrome_extension_id, ensure_agy_workspace_trusted, install,
    install_kitty_config, sync_hyprland_lua_keybind,
};
pub use kitty::{
    KittyOmpTransport, discover_kitty_sockets_in, format_send_text_payload, parse_kitty_ls_json,
    wrap_command_in_interactive_shell,
};
pub use proc::{is_pid_alive_with_start_time, parse_proc_stat};
pub use questions::{
    AnswerDeliveryMethod, AnswerQuestionResult, QuestionAnswerInput, ScreenQuestionState,
    answer_agent_question_with_cli, answer_agent_questions_with_delay, answer_agy_question,
    answer_omp_question, detect_screen_question_state, inspect_agent_question_screen,
    is_other_option, match_item_multi_options, match_item_option, match_question_option,
};
pub use run_agent::{
    RunAgentEnv, clean_exit_marker_path, consume_clean_exit_marker, run_agent,
    write_clean_exit_marker,
};
pub use skills::{
    ResolvedSkillInvocation, SkillEntry, SkillKind, SkillMatchOutcome, SkillSearchPaths,
    SkillSource, SlashCommandBehavior, discover_agy_skills, discover_omp_skills, discover_skills,
    format_skill_invocation, match_skill, normalize_skill_key, resolve_skill_invocation,
    should_refine_skill_prompt,
};
pub use transcripts::{
    TranscriptEntry, TranscriptRole, lookup_agy_conversation_title, omp_cwd_slug,
    read_agy_settings_model_and_effort, read_agy_transcript_tail, read_omp_model_and_effort,
    read_omp_transcript_tail, read_transcript_tail, resolve_omp_transcript_path,
};
pub use transport::{
    KittyForegroundProcess, KittyWindowInfo, OmpIpcRequest, OmpIpcResponse, TerminalTransport,
    TransportError,
};
pub use tui_focus::{FocusTuiOutcome, TuiFocusController, TuiWindowTarget};
