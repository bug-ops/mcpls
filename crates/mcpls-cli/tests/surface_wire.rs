//! Wire-level checks of the diagnostic, skill and location surfaces, driving the
//! built `mcpls` binary against a script-driven fake language server.

#![cfg(unix)]
#![expect(
    clippy::expect_used,
    clippy::panic,
    reason = "test code; a panic is the failure signal"
)]

#[path = "backlog_acceptance/harness.rs"]
#[expect(dead_code, reason = "shared harness; this target uses a subset")]
mod harness;

use harness::{FakeServer, Workspace, eventually};
use serde_json::{Value, json};

const SKILL_URI: &str = "skill://mcpls-tool-usage/SKILL.md";

fn location(uri: &str) -> Value {
    json!({"uri": uri, "range": {
        "start": {"line": 0, "character": 0},
        "end": {"line": 0, "character": 4},
    }})
}

#[test]
fn test_cached_diagnostics_mark_related_locations_against_the_workspace_roots() {
    let diagnostic = json!({
        "range": location("$DOC")["range"],
        "message": "conflict",
        "relatedInformation": [
            {"location": location("$DOC"), "message": "inside"},
            {"location": location("file:///outside/c.fk"), "message": "outside"},
        ],
    });
    let workspace = Workspace::new(&[FakeServer::new(json!({
        "on": {"textDocument/didOpen": [{
            "method": "textDocument/publishDiagnostics",
            "params": {"uri": "$DOC", "diagnostics": [diagnostic]},
        }]},
    }))]);
    let file = workspace.write("a.fk", "zeta\n");
    let mut mcp = workspace.start();
    mcp.wait_ready(&file);

    let found = eventually("the published diagnostic to be cached", || {
        let cached = mcp.ok("get_cached_diagnostics", &json!({"file_path": file}));
        cached["diagnostics"].get(0).cloned()
    });

    let related = &found["related_information"];
    assert_ne!(
        related[0]["location"]["out_of_workspace"],
        json!(true),
        "{found}"
    );
    assert_eq!(
        related[1]["location"]["out_of_workspace"],
        json!(true),
        "{found}"
    );
}

#[test]
fn test_skills_list_and_get_serve_the_usage_skill() {
    let workspace = Workspace::new(&[FakeServer::new(json!({}))]);
    let mut mcp = workspace.start();

    let listed = mcp.request("skills/list", &json!({}));
    let got = mcp.request("skills/get", &json!({"uri": SKILL_URI}));

    assert_eq!(
        listed["result"]["skills"][0]["uri"],
        json!(SKILL_URI),
        "{listed}"
    );
    assert_eq!(
        got["result"]["skill"], listed["result"]["skills"][0],
        "{got}"
    );
    let unknown = mcp.request("skills/get", &json!({"uri": "skill://other/SKILL.md"}));
    assert_eq!(unknown["error"]["code"], json!(-32602), "{unknown}");
}

#[test]
fn test_every_location_tool_honours_the_relative_format() {
    const TOOLS: [(&str, &str); 4] = [
        ("get_definition", "textDocument/definition"),
        ("go_to_implementation", "textDocument/implementation"),
        ("go_to_type_definition", "textDocument/typeDefinition"),
        ("go_to_declaration", "textDocument/declaration"),
    ];
    let replies: serde_json::Map<String, Value> = TOOLS
        .iter()
        .map(|(_, method)| {
            let reply = json!([{"result": [location("$ROOT/a.fk")]}]);
            ((*method).to_owned(), reply)
        })
        .collect();
    let workspace = Workspace::new(&[FakeServer::new(json!({
        "replies": replies,
        "capabilities": {
            "textDocumentSync": 1,
            "documentSymbolProvider": true,
            "definitionProvider": true,
            "implementationProvider": true,
            "typeDefinitionProvider": true,
            "declarationProvider": true,
        },
    }))]);
    let config = std::fs::read_to_string(workspace.config_path()).expect("config");
    std::fs::write(
        workspace.config_path(),
        format!("{config}\n[mcp]\nlocation_format = \"relative\"\n"),
    )
    .expect("config");
    let file = workspace.write("a.fk", "zeta\n");
    let mut mcp = workspace.start();
    mcp.wait_ready(&file);

    for (tool, _) in TOOLS {
        let result = mcp.ok(tool, &json!({"file_path": file, "line": 1, "character": 1}));

        assert_eq!(
            result["locations"][0]["uri"],
            json!("a.fk"),
            "{tool}: {result}"
        );
        assert!(result["workspace_root"].is_string(), "{tool}: {result}");
    }
}
