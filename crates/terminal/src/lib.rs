pub mod adapters;
pub mod backend;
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
pub mod transcripts;
pub mod transport;
pub mod tui_focus;

pub use adapters::{
    AgyDispatchConfig, AgyQueuedMessagesMode, AgentTarget, CliControlAction,
    DEFAULT_AGY_ALTERNATE_SUBMIT_KEY, DEFAULT_CONTROL_SETTLE_DELAY, cancel_agy, cancel_omp,
    control_agy, control_agy_with_delay, control_omp, dispatch_agy,
    dispatch_agy_slash_command_with_config, dispatch_agy_with_config, dispatch_omp,
    dispatch_slash_command, list_omp_models,
};
pub use backend::{
    DEFAULT_RESTORE_PROMPT, KittyAgentBackend, RestoreAgentRequest,
    SpawnAgentRequest, SpawnedAgentHandle, AgentBackend, AgentContext,
    AgentLivenessReport, resolve_transcript_path,
};
pub use compositor::{
    ActiveWindow, ActiveWorkspace, CompositorControl, CompositorError, DEFAULT_HYPRCTL_TIMEOUT,
    HyprlandCompositor, check_dispatch_response, parse_active_window_json,
    parse_active_workspace_json,
};
pub use discovery::{
    DescriptorSource, DiscoveredAgent, DiscoveryPaths, discover_agents,
};
pub use git::{
    AcquiredWorktree, DEFAULT_DIFF_MAX_BYTES, GitError, GitMetadata, WorktreeInfo,
    acquire_worktree_from_pool, branch_exists, checkout_existing_branch, checkout_new_branch,
    create_worktree,
    create_worktree_from, get_uncommitted_diff, is_worktree_dirty, list_repo_worktrees,
    next_worktree_slot_path, remove_worktree, reset_worktree_branch, resolve_base_branch,
    resolve_git_metadata, sibling_worktree_path, slugify_branch_name, validate_branch_name,
    worktree_base_name,
};
pub use hook::{
    HookEnv, LockedAgentDescriptor, agy_hook_stdout_json, find_enclosing_agy_process,
    handle_agy_hook, parse_ask_question_payload, post_agent_event_sync,
    query_kitty_window_focused_sync,
};
pub use installer::{
    InstallError, InstallOptions, InstallReport, KITTY_CONF_FILENAME, OMP_EXTENSION_FILENAME,
    OMP_EXTENSION_SOURCE, ShortcutSyncReport, agy_shell_wrapper_snippet, apply_tui_focus_shortcut,
    build_hypersession_hooks_group, compositor_keybinding_snippets,
    compositor_keybinding_snippets_with_shortcut, default_agy_settings_path,
    ensure_agy_workspace_trusted, install, install_kitty_config, install_omp_extension,
    kitty_keybinding_snippets, kitty_keybinding_snippets_with_shortcut, merge_agy_hooks,
    sync_hyprland_lua_keybind,
};
pub use kitty::{
    KittyOmpTransport, discover_kitty_sockets_in, format_send_text_payload, parse_kitty_ls_json,
    wrap_command_in_interactive_shell,
};
pub use proc::{
    ProcError, ProcStat, is_pid_alive_with_start_time, parse_proc_stat, read_proc_stat,
    read_proc_stat_from,
};
pub use questions::{
    AnswerDeliveryMethod, AnswerQuestionResult, DEFAULT_QUESTION_SETTLE_DELAY, MatchedOption,
    QuestionAnswerInput, answer_agent_question_with_cli, answer_agent_questions_with_cli,
    answer_agent_questions_with_delay, answer_agy_question, answer_omp_question, is_other_option,
    match_item_multi_options, match_item_option, match_question_option, screen_shows_item,
    screen_shows_question, screen_shows_submit_confirmation,
};
pub use run_agent::{
    CleanExitMarker, RunAgentEnv, clean_exit_marker_path, consume_clean_exit_marker, run_agent,
    write_clean_exit_marker,
};
pub use skills::{
    SkillEntry, SkillKind, SkillMatchOutcome, SkillSearchPaths, SkillSource, discover_agy_skills,
    discover_omp_skills, discover_skills, format_skill_invocation, match_skill,
    normalize_skill_key,
};
pub use transcripts::{
    DEFAULT_TAIL_BYTES, TranscriptEntry, TranscriptRole, default_agy_summaries_db_path,
    default_agy_transcript_path, default_omp_sessions_dir, lookup_agy_conversation_title,
    omp_cwd_slug, parse_agy_transcript_line, parse_omp_transcript_line, read_agy_transcript_tail,
    read_omp_transcript_tail, read_tail_lines, read_transcript_tail, resolve_omp_transcript_path,
};
pub use transport::{
    KittyForegroundProcess, KittyWindowInfo, OmpIpcRequest, OmpIpcResponse, TerminalTransport,
    TransportError,
};
pub use tui_focus::{FocusTuiOutcome, TuiFocusController, TuiWindowTarget};
