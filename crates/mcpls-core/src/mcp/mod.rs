//! MCP tool definitions and handlers.
//!
//! This module defines the MCP tools that expose LSP capabilities
//! to AI agents.

mod bounded_service;
mod cancel;
mod custom_request;
mod handlers;
mod parameters;
mod schema_shape;
mod server;
mod session;
mod tool_support;
mod tools;
mod usage_skill;

pub(crate) use bounded_service::BoundedEchoService;
#[cfg(feature = "transport-http")]
pub(crate) use bounded_service::bounded_skill_uri;
pub use server::McplsServer;
pub use session::SubscriptionRegistry;
#[cfg(test)]
pub(crate) use session::{SessionHandle, Target};
pub use tool_support::McpTool;
pub(crate) use tool_support::ToolNames;

// `mcp::tools`'s param structs (e.g. `PositionParams`, `ReferencesParams`)
// are intentionally not re-exported here: every tool handler in `server.rs`
// extracts them via the bounded `Parameters<T>` from `super::tools` directly, and no
// in-tree caller ever names one through this module. A caller that needs to
// construct MCP tool arguments should send JSON matching each tool's
// published schema rather than depend on these internal Rust types -- don't
// reintroduce a partial `pub use` list here without a documented reason (see
// #320).
