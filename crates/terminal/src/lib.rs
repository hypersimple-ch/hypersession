pub mod discovery;
pub mod hook;
pub mod installer;
pub mod kitty;
pub mod proc;
pub mod transport;

pub use discovery::{
    DescriptorSource, DiscoveredWorker, DiscoveryPaths, discover_workers,
};
pub use hook::{
    HookEnv, LockedWorkerDescriptor, agy_hook_stdout_json, find_enclosing_agy_process,
    handle_agy_hook, parse_ask_question_payload, post_worker_event_sync,
    query_kitty_window_focused_sync,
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
