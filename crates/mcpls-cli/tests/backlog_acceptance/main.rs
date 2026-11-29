//! Acceptance tests for the #954 backlog batch, driving the built `mcpls`
//! binary over MCP against a script-driven fake language server.

#![cfg(unix)]
#![expect(
    clippy::expect_used,
    clippy::panic,
    reason = "test code; a panic is the failure signal"
)]

mod handshake;
mod harness;
#[cfg(feature = "transport-http")]
mod http;
mod navigation;
mod results;
mod startup;
