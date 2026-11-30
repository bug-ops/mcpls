//! Acceptance tests for file watching, on-demand start, pyright readiness,
//! native TypeScript references and the bounded `skills/get` echo (#1028, #889,
//! #975, #1029, #1033), driving the built `mcpls` binary.

#![cfg(unix)]
#![expect(
    clippy::expect_used,
    clippy::panic,
    reason = "test code; a panic is the failure signal"
)]

#[path = "../backlog_acceptance/harness.rs"]
#[expect(dead_code, reason = "shared harness; this target uses a subset")]
mod harness;
#[path = "../batch_acceptance/support.rs"]
#[expect(dead_code, reason = "shared helpers; this target uses a subset")]
mod support;

mod enumeration;
mod on_demand;
mod references;
mod skills;
mod watching;
