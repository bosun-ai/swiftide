//! Default tools and executor for agents
pub mod arg_preprocessor;
pub mod control;
pub mod local_executor;

/// Compatibility API for agents using the original MCP toolbox.
/// New applications should use [`crate::mcp::McpClient`].
#[cfg(feature = "mcp")]
pub mod mcp {
    #[allow(deprecated)]
    #[doc(inline)]
    pub use crate::mcp::legacy::{LegacyToolbox as McpToolbox, ToolFilter};
}
