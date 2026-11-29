//! Bounds, filters and attribution of tool results.

use std::path::PathBuf;

use serde_json::{Value, json};

use crate::harness::{FakeServer, Mcp, Workspace, eventually};

/// The per-call documentation budget plus one truncation marker for each of 100 texts.
const DOC_CEILING: usize = 16 * 1024 + 100 * "... (truncated)".len();

fn one_server(replies: &Value) -> (Workspace, PathBuf) {
    let workspace = Workspace::new(&[FakeServer::new(json!({"replies": replies}))]);
    let file = workspace.write("a.fk", "zeta(value)\n");
    (workspace, file)
}

fn doc_bytes<'a>(entries: impl Iterator<Item = &'a Value>) -> usize {
    entries
        .filter_map(|entry| entry["documentation"].as_str())
        .map(str::len)
        .sum()
}

// #998
#[test]
fn test_get_completions_bounds_the_documentation_of_the_whole_result() {
    let items: Vec<Value> = (0..100)
        .map(|n| json!({"label": format!("item{n}"), "documentation": "d".repeat(9 * 1024)}))
        .collect();
    let (workspace, file) = one_server(&json!({"textDocument/completion": [{"result": items}]}));
    let mut mcp = workspace.start();
    mcp.wait_ready(&file);

    let result = mcp.ok(
        "get_completions",
        &json!({"file_path": file, "line": 1, "character": 1}),
    );

    let items = result["items"].as_array().expect("items");
    assert_eq!(items.len(), 100);
    assert!(doc_bytes(items.iter()) <= DOC_CEILING);
    assert!(items[0]["documentation"].is_string());
    assert_eq!(result["truncated"], json!(true));
}

// #998
#[test]
fn test_get_signature_help_bounds_documentation_and_keeps_labels() {
    let label = format!("zeta({})", "p".repeat(2000));
    let parameters: Vec<Value> = (0..60)
        .map(|n| json!({"label": format!("p{n}"), "documentation": "d".repeat(9 * 1024)}))
        .collect();
    let help = json!({"signatures": [{
        "label": label, "documentation": "d".repeat(9 * 1024), "parameters": parameters,
    }]});
    let (workspace, file) = one_server(&json!({"textDocument/signatureHelp": [{"result": help}]}));
    let mut mcp = workspace.start();
    mcp.wait_ready(&file);

    let result = mcp.ok(
        "get_signature_help",
        &json!({"file_path": file, "line": 1, "character": 6}),
    );

    let signature = &result["signatures"][0];
    assert_eq!(signature["label"], json!(label));
    let parameters = signature["parameters"].as_array().expect("parameters");
    assert!(doc_bytes(parameters.iter().chain([signature])) <= DOC_CEILING);
    assert_eq!(result["truncated"], json!(true));
}

// #978
#[test]
fn test_get_document_symbols_bounds_a_huge_symbol_name() {
    let symbol = json!({
        "name": "n".repeat(100 * 1024), "kind": 12,
        "location": {"uri": "$DOC", "range": {
            "start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 4},
        }},
    });
    let (workspace, file) =
        one_server(&json!({"textDocument/documentSymbol": [{"result": [symbol]}]}));
    let mut mcp = workspace.start();
    mcp.wait_ready(&file);

    let result = mcp.ok("get_document_symbols", &json!({"file_path": file}));

    let name = result["symbols"][0]["name"].as_str().expect("name");
    assert!(
        name.len() <= 256 + "... (truncated)".len(),
        "{} bytes",
        name.len()
    );
}

// #970
#[test]
fn test_workspace_symbol_search_reports_symbols_removed_by_the_kind_filter() {
    let symbols: Vec<Value> = (0..5)
        .map(|n| {
            json!({"name": format!("zeta{n}"), "kind": 5, "location": {
                "uri": "$ROOT/a.fk", "range": {
                    "start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 4},
                },
            }})
        })
        .collect();
    let (workspace, file) = one_server(&json!({"workspace/symbol": [{"result": symbols}]}));
    let mut mcp = workspace.start();
    mcp.wait_ready(&file);

    let result = mcp.ok(
        "workspace_symbol_search",
        &json!({"query": "zeta", "kind_filter": "function"}),
    );

    assert_eq!(result["symbols"], json!([]));
    assert_eq!(result["kind_filtered_out"], json!(5), "{result}");
}

// #1013
#[test]
fn test_symbol_name_without_a_symbol_says_the_name_occurs_in_the_text() {
    let (workspace, file) = one_server(&json!({"textDocument/documentSymbol": [{"result": []}]}));
    let mut mcp = workspace.start();
    mcp.wait_ready(&file);

    let response = mcp.call(
        "get_hover",
        &json!({"file_path": file, "symbol_name": "value"}),
    );

    assert!(
        response.to_string().contains("no document symbol named"),
        "{response}"
    );
}

fn formatting_options(text: &str, mut arguments: Value) -> Value {
    let (workspace, _) = one_server(&json!({"textDocument/formatting": [{"result": []}]}));
    let file = workspace.write("indented.fk", text);
    let mut mcp = workspace.start();
    mcp.wait_ready(&file);
    arguments["file_path"] = json!(file);

    mcp.ok("format_document", &arguments);

    workspace.received("fake", "textDocument/formatting")[0]["params"]["options"].clone()
}

// #1007
#[test]
fn test_format_document_without_options_keeps_two_space_indentation() {
    let options = formatting_options("a {\n  b {\n    c\n  }\n}\n", json!({}));

    assert_eq!(options["tabSize"], json!(2), "{options}");
    assert_eq!(options["insertSpaces"], json!(true), "{options}");
}

// #1007
#[test]
fn test_format_document_without_options_keeps_tab_indentation() {
    let options = formatting_options("a {\n\tb {\n\t\tc\n\t}\n}\n", json!({}));

    assert_eq!(options["insertSpaces"], json!(false), "{options}");
}

// #1007
#[test]
fn test_format_document_infers_only_the_missing_option() {
    let options = formatting_options("a {\n  b\n}\n", json!({"insert_spaces": false}));

    assert_eq!(options["insertSpaces"], json!(false), "{options}");
    assert_eq!(options["tabSize"], json!(2), "{options}");
}

fn logging_server(id: &'static str, extension: &'static str, count: usize) -> FakeServer {
    let message = json!({
        "method": "window/logMessage",
        "params": {"type": 3, "message": format!("from {id}")},
    });
    FakeServer {
        id,
        extension,
        script: json!({"on": {"initialized": vec![message; count]}}),
    }
}

fn logs(mcp: &mut Mcp, arguments: &Value) -> Vec<Value> {
    mcp.ok("get_server_logs", arguments)["logs"]
        .as_array()
        .expect("logs")
        .clone()
}

fn count(entries: &[Value], message: &str) -> usize {
    entries
        .iter()
        .filter(|entry| entry["message"] == message)
        .count()
}

// #1011
#[test]
fn test_get_server_logs_names_the_server_of_each_entry_and_filters_by_it() {
    let workspace = Workspace::new(&[
        logging_server("alpha", "al", 1),
        logging_server("beta", "be", 1),
    ]);
    let mut mcp = workspace.start();
    let entries = eventually("both log entries", || {
        let entries = logs(&mut mcp, &json!({}));
        (count(&entries, "from alpha") == 1 && count(&entries, "from beta") == 1).then_some(entries)
    });
    for entry in &entries {
        if let Some(server) = entry["message"]
            .as_str()
            .and_then(|text| text.strip_prefix("from "))
        {
            assert_eq!(entry["server"], json!(server), "{entry}");
        }
    }

    let filtered = logs(&mut mcp, &json!({"server": "beta"}));

    assert_eq!(count(&filtered, "from beta"), 1, "{filtered:?}");
    assert!(
        filtered.iter().all(|entry| entry["server"] == "beta"),
        "{filtered:?}"
    );
}

// #1011
#[test]
fn test_get_server_logs_rejects_an_unconfigured_server_naming_the_configured_ones() {
    let workspace = Workspace::new(&[
        logging_server("alpha", "al", 1),
        logging_server("beta", "be", 1),
    ]);
    let mut mcp = workspace.start();

    let response = mcp.call("get_server_logs", &json!({"server": "gamma"}));

    assert_eq!(response["error"]["code"], json!(-32602), "{response}");
    let text = response.to_string();
    assert!(text.contains("alpha") && text.contains("beta"), "{text}");
}

// #1011
#[test]
fn test_get_server_logs_chatty_server_does_not_evict_another_servers_entries() {
    let log =
        |text: &str| json!({"method": "window/logMessage", "params": {"type": 3, "message": text}});
    // Below the notification channel capacity, so nothing is dropped before the buffer.
    let mut flood = vec![log("from alpha"); 200];
    flood.push(log("alpha done"));
    let workspace = Workspace::new(&[
        FakeServer {
            id: "alpha",
            extension: "al",
            script: json!({"on": {"textDocument/didOpen": flood}}),
        },
        logging_server("beta", "be", 1),
    ]);
    let file = workspace.write("a.al", "zeta\n");
    let mut mcp = workspace.start();
    eventually("the quiet server's entry", || {
        (count(&logs(&mut mcp, &json!({})), "from beta") == 1).then_some(())
    });
    mcp.wait_ready(&file);

    let entries = eventually("the end of the flood", || {
        let entries = logs(&mut mcp, &json!({"limit": 1000}));
        (count(&entries, "alpha done") == 1).then_some(entries)
    });

    assert_eq!(count(&entries, "from beta"), 1);
}

// #955
#[test]
fn test_resources_list_cursor_is_stable_when_a_document_opens_between_pages() {
    let workspace = Workspace::new(&[FakeServer::new(json!({}))]);
    let files: Vec<_> = (0..=100)
        .map(|n| workspace.write(&format!("b{n:03}.fk"), "zeta\n"))
        .collect();
    let early = workspace.write("a.fk", "zeta\n");
    let mut mcp = workspace.start();
    mcp.wait_ready(&files[0]);
    for file in &files {
        mcp.ok("get_document_symbols", &json!({"file_path": file}));
    }
    let first = mcp.request("resources/list", &json!({}));
    let cursor = first["result"]["nextCursor"].clone();
    mcp.ok("get_document_symbols", &json!({"file_path": early}));

    let second = mcp.request("resources/list", &json!({"cursor": cursor}));

    let page = second["result"]["resources"].as_array().expect("resources");
    let uris: Vec<&str> = page
        .iter()
        .filter_map(|entry| entry["uri"].as_str())
        .collect();
    assert_eq!(page.len(), 2, "{second}");
    assert_eq!(uris.len(), 2, "{second}");
    assert!(uris[0].ends_with("b100.fk"), "{second}");
    assert_eq!(uris[1], "skill://mcpls-tool-usage/SKILL.md", "{second}");
}
