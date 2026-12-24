//! Tool trait, ToolContext, ToolRegistry, and built-in Worker tools.

pub mod groups;
pub mod registry;
pub mod tool;

pub use groups::{
    GROUP_ATTENTION, GROUP_WORKERS_CONTROL, GROUP_WORKERS_LIFECYCLE, GROUP_WORKERS_READ,
    builtin_tool_registry, register_builtin_tools,
};
pub use registry::ToolRegistry;
pub use tool::{Tool, ToolContext, ToolProgressEvent};
