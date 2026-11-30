//! #1028: pyright's enumeration log lines drive the cold window.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::harness::{FakeServer, Mcp, Workspace, failed};
use crate::support::{range, short_indexing_wait};

const ARM: &str = "Starting service instance \"ws\"";
const END: &str = "Found 3 source files";
/// An info line pyright prints only once its log level is applied.
const CONFIRMATION: &str = "Assuming Python version 3.12";

fn log_message(message: &str) -> Value {
    json!({"method": "window/logMessage", "params": {"type": 3, "message": message}})
}

fn start(on_initialized: &Value) -> (Workspace, Mcp, PathBuf) {
    let edit = json!({"documentChanges": [{
        "textDocument": {"uri": "$ROOT/a.fk", "version": null},
        "edits": [{"range": range(0, 0, 4), "newText": "renamed"}],
    }]});
    let workspace = Workspace::new(&[FakeServer::new(json!({
        "on": {"initialized": on_initialized},
        "replies": {"textDocument/rename": [{"result": edit}]},
    }))]);
    short_indexing_wait(&workspace);
    let file = workspace.write("a.fk", "zeta\n");
    let mut mcp = workspace.start();
    mcp.wait_ready(&file);
    (workspace, mcp, file)
}

fn rename(mcp: &mut Mcp, file: &Path) -> Value {
    mcp.call(
        "rename_symbol",
        &json!({"file_path": file, "line": 1, "character": 1, "new_name": "renamed"}),
    )
}

#[test]
fn test_rename_symbol_waits_past_the_cold_window_for_the_end_of_enumeration() {
    let mut end = log_message(END);
    end["after_ms"] = json!(3000);
    let (workspace, mut mcp, file) =
        start(&json!([log_message(ARM), log_message(CONFIRMATION), end]));

    let response = rename(&mut mcp, &file);

    assert!(!failed(&response), "{response}");
    let log = workspace.log("fake");
    let marker = log
        .iter()
        .position(|entry| entry["sent"] == "window/logMessage");
    let request = log
        .iter()
        .position(|entry| entry["method"] == "textDocument/rename");
    assert!(
        marker.is_some() && marker < request,
        "rename was sent before enumeration ended: marker {marker:?}, request {request:?}"
    );
}

#[test]
fn test_rename_symbol_does_not_wait_out_the_window_after_an_early_end_of_enumeration() {
    let (_workspace, mut mcp, file) = start(&json!([
        log_message(ARM),
        log_message("No source files found."),
    ]));
    let asked = Instant::now();

    let response = rename(&mut mcp, &file);

    assert!(!failed(&response), "{response}");
    let waited = asked.elapsed();
    assert!(waited < Duration::from_millis(1200), "waited {waited:?}");
}

#[test]
fn test_rename_symbol_stays_unsettled_while_enumeration_never_ends() {
    let (workspace, mut mcp, file) = start(&json!([log_message(ARM), log_message(CONFIRMATION)]));

    let response = rename(&mut mcp, &file);

    assert!(failed(&response), "{response}");
    assert!(
        response.to_string().to_lowercase().contains("index"),
        "{response}"
    );
    assert_eq!(workspace.received("fake", "textDocument/rename").len(), 0);
}

// A log level that hides the end of enumeration hides the confirmation too.
#[test]
fn test_rename_symbol_after_an_unconfirmed_arm_waits_only_the_cold_window() {
    let started = Instant::now();
    let (workspace, mut mcp, file) = start(&json!([log_message(ARM)]));
    let asked = Instant::now();

    let response = rename(&mut mcp, &file);

    assert!(!failed(&response), "{response}");
    let since_start = started.elapsed();
    assert!(
        since_start >= Duration::from_secs(2),
        "answered inside the cold window: {since_start:?}"
    );
    let waited = asked.elapsed();
    assert!(waited < Duration::from_millis(3500), "waited {waited:?}");
    assert_eq!(workspace.received("fake", "textDocument/rename").len(), 1);
}
