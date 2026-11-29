//! Result shapes: ranking, bounded names, diagnostics and compact locations.

use serde_json::{Value, json};

use crate::harness::{FakeServer, Workspace, eventually, failed};
use crate::support::{mcp_section, range};

fn symbol(name: &str, uri: &str) -> Value {
    json!({"name": name, "kind": 12, "location": {"uri": uri, "range": range(0, 0, 4)}})
}

// #1004
#[test]
fn test_workspace_symbol_search_cuts_by_workspace_and_exact_match_across_servers() {
    let server = |id, extension, symbols: Value| FakeServer {
        id,
        extension,
        script: json!({"replies": {"workspace/symbol": [{"result": symbols}]}}),
    };
    let workspace = Workspace::new(&[
        server(
            "first",
            "one",
            json!([
                symbol("add_dependency", "file:///outside/dep.one"),
                symbol("add", "file:///outside/system.one"),
            ]),
        ),
        server(
            "second",
            "two",
            json!([
                symbol("add_all", "$ROOT/b.two"),
                symbol("add", "$ROOT/a.two"),
            ]),
        ),
    ]);
    let one = workspace.write("a.one", "add\n");
    let two = workspace.write("a.two", "add\n");
    workspace.write("b.two", "add\n");
    let mut mcp = workspace.start();
    mcp.wait_ready(&one);
    mcp.wait_ready(&two);

    let result = mcp.ok(
        "workspace_symbol_search",
        &json!({"query": "add", "limit": 3}),
    );

    let uris: Vec<&str> = result["symbols"]
        .as_array()
        .expect("symbols")
        .iter()
        .filter_map(|found| found["location"]["uri"].as_str())
        .collect();
    assert_eq!(
        uris,
        [
            workspace.uri("a.two").as_str(),
            workspace.uri("b.two").as_str(),
            "file:///outside/system.one",
        ],
        "{result}"
    );
    assert_eq!(result["truncated"], json!(true), "{result}");
}

// #1021
#[test]
fn test_get_hover_by_name_bounds_container_names_in_ambiguous_candidates() {
    let child = |line: u32| {
        json!({
            "name": "zeta", "kind": 12,
            "range": range(line, 0, 4), "selectionRange": range(line, 0, 4),
        })
    };
    let parent = json!({
        "name": "P".repeat(20_000), "kind": 5,
        "range": {"start": {"line": 0, "character": 0}, "end": {"line": 3, "character": 0}},
        "selectionRange": range(0, 0, 4),
        "children": [child(1), child(2)],
    });
    let workspace = Workspace::new(&[FakeServer::new(json!({"replies": {
        "textDocument/documentSymbol": [{"result": [parent]}],
    }}))]);
    let file = workspace.write("a.fk", "zeta\nzeta\nzeta\n");
    let mut mcp = workspace.start();
    mcp.wait_ready(&file);

    let response = mcp.call(
        "get_hover",
        &json!({"file_path": file, "symbol_name": "zeta"}),
    );

    assert!(
        failed(&response),
        "two candidates are ambiguous: {response}"
    );
    let length = response.to_string().len();
    assert!(
        length < 8_000,
        "candidates repeat long names: {length} bytes"
    );
}

// #979
#[test]
fn test_get_cached_diagnostics_keeps_source_tags_link_and_related_information() {
    let diagnostic = json!({
        "range": range(0, 0, 4),
        "severity": 2,
        "message": "unused",
        "source": "linter",
        "tags": [1, 2],
        "codeDescription": {"href": "https://example.com/rules/unused"},
        "relatedInformation": [{
            "location": {"uri": "$DOC", "range": range(1, 0, 4)},
            "message": "first defined here",
        }],
    });
    let workspace = Workspace::new(&[FakeServer::new(json!({
        "on": {"textDocument/didOpen": [{
            "method": "textDocument/publishDiagnostics",
            "params": {"uri": "$DOC", "diagnostics": [diagnostic]},
        }]},
    }))]);
    let file = workspace.write("a.fk", "zeta\nzeta\n");
    let mut mcp = workspace.start();
    mcp.wait_ready(&file);

    let found = eventually("the published diagnostic to be cached", || {
        let cached = mcp.ok("get_cached_diagnostics", &json!({"file_path": file}));
        cached["diagnostics"].get(0).cloned()
    });

    assert_eq!(found["source"], json!("linter"), "{found}");
    assert_eq!(
        found["tags"].to_string().to_lowercase(),
        r#"["unnecessary","deprecated"]"#,
        "{found}"
    );
    assert_eq!(
        found["code_description_href"],
        json!("https://example.com/rules/unused"),
        "{found}"
    );
    let related = &found["related_information"][0];
    assert_eq!(related["message"], json!("first defined here"), "{found}");
    assert_eq!(
        related["location"]["uri"],
        json!(workspace.uri("a.fk")),
        "{found}"
    );
    let initialize = workspace.received("fake", "initialize");
    let declared = &initialize[0]["params"]["capabilities"]["textDocument"]["publishDiagnostics"];
    assert_eq!(declared["relatedInformation"], json!(true), "{declared}");
    assert_eq!(
        declared["codeDescriptionSupport"],
        json!(true),
        "{declared}"
    );
    assert!(declared["tagSupport"].is_object(), "{declared}");
}

// #977
#[test]
fn test_get_references_with_relative_format_states_the_root_once() {
    let location = |uri: &str| json!({"uri": uri, "range": range(0, 0, 4)});
    let workspace = Workspace::new(&[FakeServer::new(json!({"replies": {
        "textDocument/references": [{"result": [
            location("$ROOT/a.fk"),
            location("file:///outside/c.fk"),
        ]}],
    }}))]);
    mcp_section(&workspace, "location_format = \"relative\"");
    let file = workspace.write("a.fk", "zeta\n");
    let mut mcp = workspace.start();
    mcp.wait_ready(&file);

    let result = mcp.ok(
        "get_references",
        &json!({"file_path": file, "line": 1, "character": 1}),
    );

    assert_eq!(result["locations"][0]["uri"], json!("a.fk"), "{result}");
    assert_eq!(
        result["locations"][1]["uri"],
        json!("file:///outside/c.fk"),
        "{result}"
    );
    let root = result["workspace_root"].as_str().unwrap_or_default();
    assert!(root.trim_end_matches('/').ends_with("/ws"), "{result}");
}
