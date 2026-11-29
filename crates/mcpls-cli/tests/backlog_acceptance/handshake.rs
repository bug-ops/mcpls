//! What mcpls declares to language servers and tells MCP clients.

use serde_json::{Value, json};

use crate::harness::{FakeServer, Workspace};

fn client_capabilities() -> Value {
    let workspace = Workspace::new(&[FakeServer::new(json!({}))]);
    let _mcp = workspace.start();
    workspace.wait_received("fake", "initialize", 1)[0]["params"]["capabilities"].clone()
}

// #969
#[test]
fn test_initialize_declares_a_client_capability_for_every_gated_request() {
    let capabilities = client_capabilities();

    for name in [
        "completion",
        "signatureHelp",
        "inlayHint",
        "implementation",
        "typeDefinition",
        "typeHierarchy",
        "callHierarchy",
        "documentHighlight",
        "formatting",
        "rangeFormatting",
    ] {
        assert_eq!(
            capabilities["textDocument"][name]["dynamicRegistration"],
            json!(false),
            "textDocument.{name}: {capabilities}"
        );
    }
    assert!(capabilities["workspace"]["symbol"].is_object());
    assert!(capabilities["textDocument"].get("diagnostic").is_none());
    assert!(
        capabilities["workspace"]
            .get("didChangeWatchedFiles")
            .is_none()
    );
}

// #970
#[test]
fn test_initialize_declares_symbol_and_completion_item_kind_value_sets() {
    let capabilities = client_capabilities();

    let symbol_kinds = &capabilities["workspace"]["symbol"]["symbolKind"]["valueSet"];
    assert!(
        symbol_kinds
            .as_array()
            .is_some_and(|set| set.contains(&json!(23))),
        "workspace.symbol.symbolKind.valueSet: {symbol_kinds}"
    );
    let item_kinds = &capabilities["textDocument"]["completion"]["completionItemKind"]["valueSet"];
    assert_eq!(item_kinds, &json!((1..=25).collect::<Vec<u32>>()));
}

// #971
#[test]
fn test_initialize_declares_workspace_edit_document_changes_and_file_operations() {
    let capabilities = client_capabilities();

    let edit = &capabilities["workspace"]["workspaceEdit"];
    assert_eq!(edit["documentChanges"], json!(true), "{capabilities}");
    let operations = edit["resourceOperations"].as_array().expect("operations");
    for operation in ["create", "rename", "delete"] {
        assert!(operations.contains(&json!(operation)), "{operation}");
    }
}

// #990
#[test]
fn test_server_description_matches_server_json() {
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../server.json");
    let manifest: Value =
        serde_json::from_str(&std::fs::read_to_string(manifest).expect("server.json"))
            .expect("server.json is JSON");
    let workspace = Workspace::new(&[]);

    let mcp = workspace.start();

    assert_eq!(
        mcp.initialize_result["serverInfo"]["description"],
        manifest["description"]
    );
}

// #988
#[test]
fn test_resource_templates_list_returns_the_diagnostics_template() {
    let workspace = Workspace::new(&[]);
    let mut mcp = workspace.start();

    let response = mcp.request("resources/templates/list", &json!({}));

    let templates = response["result"]["resourceTemplates"]
        .as_array()
        .expect("resourceTemplates");
    assert_eq!(templates.len(), 1, "{response}");
    let template = &templates[0];
    assert!(
        template["uriTemplate"]
            .as_str()
            .is_some_and(|uri| uri.starts_with("lsp-diagnostics:") && uri.contains('{')),
        "{template}"
    );
    for field in ["name", "description", "mimeType"] {
        assert!(template[field].is_string(), "{field}: {template}");
    }
}
