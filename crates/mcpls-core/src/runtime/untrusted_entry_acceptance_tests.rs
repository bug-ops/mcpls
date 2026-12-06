//! #1083: the planner names the entries without project markers by the
//! positions `entries` hands out, which is what the doctor reads them with.
//! The lead adds `#[cfg(test)] mod untrusted_entry_acceptance_tests;` to
//! `runtime.rs`.

use std::collections::BTreeSet;
use std::sync::Arc;

use super::{EntryIndex, entries, plan_server_starts};
use crate::bridge::WorkspaceRoots;
use crate::config::{LspServerConfig, ServerConfig};
use crate::lsp;
use crate::redaction::Redactions;

fn not_applicable_of(
    servers: Vec<LspServerConfig>,
    roots: &WorkspaceRoots,
) -> BTreeSet<EntryIndex> {
    let config = ServerConfig {
        lsp_servers: servers,
        ..ServerConfig::default()
    };
    let redactions = Arc::new(Redactions::for_servers(
        &config.lsp_servers,
        lsp::current_environment(),
    ));
    plan_server_starts(&config, roots, &redactions).not_applicable
}

/// A Rust-only workspace: the python entry between two rust entries is the
/// only one without markers, and the plan names exactly its position.
#[test]
fn planner_marks_the_entry_without_markers_at_its_enumerated_position() {
    let dir = tempfile::TempDir::new().unwrap();
    std::fs::write(dir.path().join("Cargo.toml"), "").unwrap();
    let roots = WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap();
    let servers = vec![
        LspServerConfig::rust_analyzer(),
        LspServerConfig::pyright(),
        LspServerConfig::rust_analyzer(),
    ];
    let python: BTreeSet<EntryIndex> = entries(&servers)
        .filter(|(_, server)| server.language_id.as_str() == "python")
        .map(|(position, _)| position)
        .collect();

    let marked = not_applicable_of(servers, &roots);

    assert_eq!(python.len(), 1);
    assert_eq!(marked, python);
}

/// A workspace with no markers at all: every entry is named, once each.
#[test]
fn planner_marks_every_entry_when_no_markers_exist() {
    let dir = tempfile::TempDir::new().unwrap();
    let roots = WorkspaceRoots::from_paths(&[dir.path().to_path_buf()]).unwrap();
    let servers = vec![LspServerConfig::rust_analyzer(), LspServerConfig::pyright()];
    let all: BTreeSet<EntryIndex> = entries(&servers).map(|(position, _)| position).collect();

    let marked = not_applicable_of(servers, &roots);

    assert_eq!(marked, all);
    assert_eq!(marked.len(), 2);
}
