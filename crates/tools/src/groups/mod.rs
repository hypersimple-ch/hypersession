pub mod attention;
mod helpers;
pub mod workers_control;
pub mod workers_lifecycle;
pub mod workers_read;

use std::sync::Arc;

use hypersession_daemon::DaemonRuntime;

use crate::ToolRegistry;

pub use attention::GROUP_ATTENTION;
pub use workers_control::GROUP_WORKERS_CONTROL;
pub use workers_lifecycle::GROUP_WORKERS_LIFECYCLE;
pub use workers_read::GROUP_WORKERS_READ;

/// Registers all 15 built-in Worker tools organized into the four domain groups.
pub fn register_builtin_tools(registry: &ToolRegistry, runtime: Arc<DaemonRuntime>) {
    registry.register_group(GROUP_WORKERS_READ, workers_read::tools(runtime.clone()));
    registry.register_group(
        GROUP_WORKERS_CONTROL,
        workers_control::tools(runtime.clone()),
    );
    registry.register_group(
        GROUP_WORKERS_LIFECYCLE,
        workers_lifecycle::tools(runtime.clone()),
    );
    registry.register_group(GROUP_ATTENTION, attention::tools(runtime));
}

/// Builds a new `ToolRegistry` populated with all 15 built-in Worker tools.
pub fn builtin_tool_registry(runtime: Arc<DaemonRuntime>) -> ToolRegistry {
    let registry = ToolRegistry::new();
    register_builtin_tools(&registry, runtime);
    registry
}
