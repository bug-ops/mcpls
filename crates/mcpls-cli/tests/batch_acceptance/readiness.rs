//! Results that overlap project loading.

use std::time::Instant;

use serde_json::{Value, json};

use crate::harness::{CEILING, FakeServer, Workspace, failed};
use crate::support::{range, short_indexing_wait};

fn endless_progress() -> Value {
    json!({
        "method": "$/progress",
        "params": {"token": "load", "value": {"kind": "begin", "title": "Loading"}},
    })
}

// #1019
#[test]
fn test_get_references_flags_an_answer_given_while_the_server_still_loads() {
    let location = json!({"uri": "$ROOT/a.fk", "range": range(0, 0, 4)});
    let workspace = Workspace::new(&[FakeServer::new(json!({"replies": {
        "textDocument/references": [
            {"before": [endless_progress()], "result": [location]},
            {"result": [location]},
        ],
    }}))]);
    short_indexing_wait(&workspace);
    let file = workspace.write("a.fk", "zeta\n");
    let mut mcp = workspace.start();
    mcp.wait_ready(&file);

    let result = mcp.ok(
        "get_references",
        &json!({"file_path": file, "line": 1, "character": 1}),
    );

    assert_eq!(result["indexing_in_progress"], json!(true), "{result}");
}

// #1019
#[test]
fn test_get_incoming_calls_flags_an_answer_given_while_the_server_still_loads() {
    let item = json!({
        "name": "zeta", "kind": 12, "uri": "$ROOT/a.fk",
        "range": range(0, 0, 4), "selectionRange": range(0, 0, 4),
    });
    let call = json!({"from": item, "fromRanges": [range(0, 0, 4)]});
    let workspace = Workspace::new(&[FakeServer::new(json!({"replies": {
        "textDocument/prepareCallHierarchy": [{"result": [item]}],
        "callHierarchy/incomingCalls": [
            {"before": [endless_progress()], "result": [call]},
            {"result": [call]},
        ],
    }}))]);
    short_indexing_wait(&workspace);
    let file = workspace.write("a.fk", "zeta\n");
    let mut mcp = workspace.start();
    mcp.wait_ready(&file);
    let prepared = mcp.ok(
        "prepare_call_hierarchy",
        &json!({"file_path": file, "line": 1, "character": 1}),
    );

    let result = mcp.ok("get_incoming_calls", &json!({"item": prepared["items"][0]}));

    assert_eq!(result["indexing_in_progress"], json!(true), "{result}");
}

/// The first call a freshly registered, still loading server accepts.
fn first_references_answer_while_loading() -> Value {
    let workspace = Workspace::new(&[FakeServer::new(json!({
        "on": {"initialized": [{
            "method": "experimental/serverStatus",
            "params": {"health": "ok", "quiescent": false},
        }]},
        "replies": {"textDocument/references": [{"result": []}]},
    }))]);
    short_indexing_wait(&workspace);
    let file = workspace.write("a.fk", "zeta\n");
    let mut mcp = workspace.start();

    let deadline = Instant::now() + CEILING;
    loop {
        assert!(Instant::now() < deadline, "the server never accepted calls");
        let response = mcp.call(
            "get_references",
            &json!({"file_path": file, "line": 1, "character": 1}),
        );
        let starting = response.to_string().to_lowercase().contains("initializ");
        if !(failed(&response) && starting) {
            break response;
        }
    }
}

// #1017
#[test]
#[expect(
    clippy::needless_collect,
    reason = "every thread must start before the first join"
)]
fn test_get_references_during_server_registration_is_not_a_clean_empty_list() {
    // The window is a race, so several concurrent starts make a miss unlikely.
    let responses: Vec<Value> = std::thread::scope(|scope| {
        let runs: Vec<_> = (0..24)
            .map(|_| scope.spawn(first_references_answer_while_loading))
            .collect();
        runs.into_iter()
            .map(|run| run.join().expect("scenario thread"))
            .collect()
    });

    for response in responses {
        let disclosed = failed(&response)
            || response["result"]["structuredContent"]["indexing_in_progress"] == true;
        assert!(disclosed, "empty answer reported as complete: {response}");
    }
}
