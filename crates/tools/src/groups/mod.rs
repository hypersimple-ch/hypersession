pub mod attention;
pub mod browser;
mod helpers;
pub mod agents_control;
pub mod agents_lifecycle;
pub mod agents_read;

use std::sync::Arc;

use hypersession_daemon::DaemonRuntime;

use crate::ToolRegistry;

pub use attention::GROUP_ATTENTION;
pub use browser::GROUP_BROWSER;
pub use agents_control::GROUP_AGENTS_CONTROL;
pub use agents_lifecycle::GROUP_AGENTS_LIFECYCLE;
pub use agents_read::GROUP_AGENTS_READ;

/// Registers all 15 built-in Agent tools organized into the five domain groups.
pub fn register_builtin_tools(registry: &ToolRegistry, runtime: Arc<DaemonRuntime>) {
    registry.register_group(GROUP_AGENTS_READ, agents_read::tools(runtime.clone()));
    registry.register_group(
        GROUP_AGENTS_CONTROL,
        agents_control::tools(runtime.clone()),
    );
    registry.register_group(
        GROUP_AGENTS_LIFECYCLE,
        agents_lifecycle::tools(runtime.clone()),
    );
    registry.register_group(GROUP_ATTENTION, attention::tools(runtime.clone()));
    registry.register_group(GROUP_BROWSER, browser::tools(runtime));
}

/// Builds a new `ToolRegistry` populated with all 15 built-in Agent tools.
pub fn builtin_tool_registry(runtime: Arc<DaemonRuntime>) -> ToolRegistry {
    let registry = ToolRegistry::new();
    register_builtin_tools(&registry, runtime);
    registry
}
