pub mod discovery;
pub mod git;
pub mod installer;
pub mod kitty;
pub mod proc;
pub mod transport;

pub use discovery::{
    DescriptorSource, DiscoveredWorker, DiscoveryPaths, discover_workers,
};
pub use git::{
    DEFAULT_DIFF_MAX_BYTES, GitError, WorktreeInfo, create_worktree, get_uncommitted_diff,
    is_worktree_dirty, remove_worktree, sibling_worktree_path, slugify_branch_name,
    validate_branch_name,
};
pub use installer::{
    InstallError, InstallOptions, InstallReport, OMP_EXTENSION_FILENAME, OMP_EXTENSION_SOURCE,
    build_hypersession_hooks_group, compositor_keybinding_snippets, install,
    install_omp_extension, kitty_keybinding_snippets, merge_agy_hooks,
};
pub use kitty::{
    KittyOmpTransport, discover_kitty_sockets_in, format_send_text_payload, parse_kitty_ls_json,
};
pub use proc::{
    ProcError, ProcStat, is_pid_alive_with_start_time, parse_proc_stat, read_proc_stat,
    read_proc_stat_from,
};
pub use transport::{
    KittyForegroundProcess, KittyWindowInfo, OmpIpcRequest, OmpIpcResponse, TerminalTransport,
    TransportError,
};
