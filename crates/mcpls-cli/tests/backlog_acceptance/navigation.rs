//! Cross-file freshness, readiness and refactoring behaviour.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::harness::{FakeServer, Workspace, eventually, failed};

fn range(line: u32, start: u32, end: u32) -> Value {
    json!({
        "start": {"line": line, "character": start},
        "end": {"line": line, "character": end},
    })
}

fn location(file: &str) -> Value {
    json!({"uri": format!("$ROOT/{file}"), "range": range(0, 0, 4)})
}

fn progress(token: &str, kind: &str) -> Value {
    json!({
        "method": "$/progress",
        "params": {"token": token, "value": {"kind": kind, "title": "Loading"}},
    })
}

/// A reply the server computed while it was still loading the project.
fn during_load(token: &str, result: &Value) -> Value {
    json!({
        "before": [progress(token, "begin")],
        "result": result,
        "after": [progress(token, "end")],
    })
}

fn text_edit(file: &str) -> Value {
    json!({
        "textDocument": {"uri": format!("$ROOT/{file}"), "version": null},
        "edits": [{"range": range(0, 0, 4), "newText": "renamed"}],
    })
}

fn workspace_with(replies: &Value) -> (Workspace, PathBuf) {
    let workspace = Workspace::new(&[FakeServer::new(json!({"replies": replies}))]);
    let file = workspace.write("a.fk", "zeta zeta\n");
    workspace.write("b.fk", "zeta\n");
    (workspace, file)
}

fn at_start(file: &Path) -> Value {
    json!({"file_path": file, "line": 1, "character": 1})
}

fn rename_at_start(file: &Path) -> Value {
    json!({"file_path": file, "line": 1, "character": 1, "new_name": "renamed"})
}

// #972
#[test]
fn test_get_references_resends_a_request_answered_during_project_load() {
    let partial = json!([location("a.fk")]);
    let full = json!([location("a.fk"), location("b.fk")]);
    let (workspace, file) = workspace_with(&json!({
        "textDocument/references": [during_load("load", &partial), {"result": full}],
    }));
    let mut mcp = workspace.start();
    mcp.wait_ready(&file);

    let result = mcp.ok("get_references", &at_start(&file));

    assert_eq!(
        result["locations"].as_array().map(Vec::len),
        Some(2),
        "{result}"
    );
    assert_eq!(
        workspace.received("fake", "textDocument/references").len(),
        2
    );
}

// #972
#[test]
fn test_rename_symbol_resends_a_request_answered_during_project_load() {
    let partial = json!({"documentChanges": [text_edit("a.fk")]});
    let full = json!({"documentChanges": [text_edit("a.fk"), text_edit("b.fk")]});
    let (workspace, file) = workspace_with(&json!({
        "textDocument/rename": [during_load("load", &partial), {"result": full}],
    }));
    let mut mcp = workspace.start();
    mcp.wait_ready(&file);

    let result = mcp.ok("rename_symbol", &rename_at_start(&file));

    assert_eq!(
        result["changes"].as_array().map(Vec::len),
        Some(2),
        "{result}"
    );
}

// #972, amendment A1
#[test]
fn test_rename_symbol_fails_when_the_resend_is_still_overlapped() {
    let partial = json!({"documentChanges": [text_edit("a.fk")]});
    let (workspace, file) = workspace_with(&json!({
        "textDocument/rename": [
            during_load("first", &partial),
            {"before": [progress("second", "begin")], "result": partial},
        ],
    }));
    let mut mcp = workspace.start();
    mcp.wait_ready(&file);

    let response = mcp.call("rename_symbol", &rename_at_start(&file));

    assert!(
        failed(&response),
        "a rename computed during project load must not be returned: {response}"
    );
    assert!(
        response.to_string().to_lowercase().contains("index"),
        "{response}"
    );
}

// #971
#[test]
fn test_rename_symbol_returns_file_operations_in_server_order() {
    let edit = json!({"documentChanges": [
        text_edit("a.fk"),
        {"kind": "rename", "oldUri": "$ROOT/b.fk", "newUri": "$ROOT/c.fk"},
    ]});
    let (workspace, file) = workspace_with(&json!({"textDocument/rename": [{"result": edit}]}));
    let mut mcp = workspace.start();
    mcp.wait_ready(&file);

    let result = mcp.ok("rename_symbol", &rename_at_start(&file));

    let changes = result["changes"].as_array().expect("changes");
    assert_eq!(changes.len(), 2, "{result}");
    assert_eq!(changes[0]["uri"], json!(workspace.uri("a.fk")));
    assert_eq!(changes[1]["kind"], json!("rename"), "{result}");
    assert_eq!(changes[1]["old_uri"], json!(workspace.uri("b.fk")));
    assert_eq!(changes[1]["new_uri"], json!(workspace.uri("c.fk")));
}

// #971
#[test]
fn test_rename_symbol_drops_file_operations_that_leave_or_remove_the_workspace() {
    let edit = json!({"documentChanges": [
        text_edit("a.fk"),
        {"kind": "rename", "oldUri": "$ROOT/b.fk", "newUri": "file:///outside/c.fk"},
        {"kind": "delete", "uri": "$ROOT"},
        {"kind": "create", "uri": "$ROOT/new.fk"},
    ]});
    let (workspace, file) = workspace_with(&json!({"textDocument/rename": [{"result": edit}]}));
    let mut mcp = workspace.start();
    mcp.wait_ready(&file);

    let result = mcp.ok("rename_symbol", &rename_at_start(&file));

    let changes = result["changes"].as_array().expect("changes");
    let kinds: Vec<&Value> = changes.iter().map(|change| &change["kind"]).collect();
    assert_eq!(kinds, [&Value::Null, &json!("create")], "{result}");
    let dropped = &result["dropped"];
    let refused = dropped["out_of_workspace"].as_u64().unwrap_or(0)
        + dropped["invalid_path"].as_u64().unwrap_or(0);
    assert_eq!(refused, 2, "{result}");
    assert!(dropped.get("unsupported_file_operation").is_none());
}

// #1009
#[test]
fn test_prepare_rename_reports_a_typescript_rejection_as_not_renameable() {
    let (workspace, file) = workspace_with(&json!({"textDocument/prepareRename": [{"error": {
        "code": -32603,
        "message": "Request textDocument/prepareRename failed with message: You cannot rename this element.",
    }}]}));
    let mut mcp = workspace.start();
    mcp.wait_ready(&file);

    let result = mcp.ok("prepare_rename", &at_start(&file));

    assert_eq!(result["status"], json!("not_renameable"), "{result}");
}

// #1005
#[test]
fn test_get_code_actions_sends_the_pushed_diagnostics_of_the_range() {
    let diagnostic = |line: u32, message: &str| json!({"range": range(line, 0, 4), "severity": 1, "message": message, "data": {"fix": line}});
    let workspace = Workspace::new(&[FakeServer::new(json!({
        "on": {"textDocument/didOpen": [{
            "method": "textDocument/publishDiagnostics",
            "params": {"uri": "$DOC", "diagnostics": [
                diagnostic(0, "inside"), diagnostic(2, "outside"),
            ]},
        }]},
        "replies": {"textDocument/codeAction": [{"result": []}]},
    }))]);
    let file = workspace.write("a.fk", "zeta\nzeta\nzeta\n");
    let mut mcp = workspace.start();
    mcp.wait_ready(&file);
    eventually("the published diagnostics to be cached", || {
        let cached = mcp.ok("get_cached_diagnostics", &json!({"file_path": file}));
        cached["diagnostics"]
            .as_array()
            .is_some_and(|list| list.len() == 2)
            .then_some(())
    });

    mcp.ok(
        "get_code_actions",
        &json!({
            "file_path": file,
            "start_line": 1, "start_character": 1,
            "end_line": 1, "end_character": 5,
        }),
    );

    let requests = workspace.received("fake", "textDocument/codeAction");
    let sent = &requests[0]["params"]["context"]["diagnostics"];
    assert_eq!(sent.as_array().map(Vec::len), Some(1), "{sent}");
    assert_eq!(sent[0]["message"], json!("inside"));
    assert_eq!(sent[0]["data"], json!({"fix": 0}));
}

// #1000
#[test]
fn test_deleted_document_is_closed_before_a_cross_file_request() {
    let (workspace, file) = workspace_with(&json!({"textDocument/references": [{"result": []}]}));
    let doomed = workspace.root.join("b.fk");
    let mut mcp = workspace.start();
    mcp.wait_ready(&file);
    mcp.ok("get_document_symbols", &json!({"file_path": doomed}));
    std::fs::remove_file(&doomed).expect("delete b.fk");

    mcp.ok("get_references", &at_start(&file));

    let closed = workspace.wait_received("fake", "textDocument/didClose", 1);
    assert_eq!(closed.len(), 1);
    assert_eq!(
        closed[0]["params"]["textDocument"]["uri"],
        json!(workspace.uri("b.fk"))
    );
    let resources = mcp.request("resources/list", &json!({}));
    assert!(!resources.to_string().contains("b.fk"), "{resources}");
}
