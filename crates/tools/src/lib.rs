//! Tool trait, ToolContext, ToolRegistry, and built-in Agent tools.

pub mod groups;
pub mod registry;
pub mod tool;

pub use groups::{
    GROUP_ATTENTION, GROUP_AGENTS_CONTROL, GROUP_AGENTS_LIFECYCLE, GROUP_AGENTS_READ,
    GROUP_BROWSER, builtin_tool_registry, register_builtin_tools,
};
pub use registry::ToolRegistry;
pub use tool::{
    Tool, ToolContext, ToolProgressEvent, ToolTranscriptPolicy, default_format_tool_log,
    has_non_empty_str_arg,
};
