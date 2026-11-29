//! Acceptance tests for the readiness, surface and doctor batch, driving the
//! built `mcpls` binary against a script-driven fake language server.

#![cfg(unix)]
#![expect(
    clippy::expect_used,
    clippy::panic,
    reason = "test code; a panic is the failure signal"
)]

#[path = "../backlog_acceptance/harness.rs"]
#[expect(dead_code, reason = "shared harness; this target uses a subset")]
mod harness;

mod doctor;
mod readiness;
mod results;
mod support;
mod surface;
