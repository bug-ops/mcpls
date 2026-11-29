//! Which tools are exposed, and the usage skill served with them.

use std::path::PathBuf;
use std::process::Stdio;

use serde_json::{Value, json};

use crate::harness::{FakeServer, Mcp, Workspace, failed, mcpls};
use crate::support::mcp_section;

fn configured(mcp: &str) -> (Workspace, PathBuf) {
    let workspace = Workspace::new(&[FakeServer::new(json!({}))]);
    mcp_section(&workspace, mcp);
    let file = workspace.write("a.fk", "zeta\n");
    (workspace, file)
}

fn names(list: &Value) -> Vec<&str> {
    list.as_array()
        .expect("tool list")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect()
}

fn listed(mcp: &mut Mcp) -> Value {
    mcp.request("tools/list", &json!({}))["result"]["tools"].clone()
}

// #995
#[test]
fn test_enabled_tool_list_limits_listing_calls_and_tool_support() {
    let (workspace, file) =
        configured("tools = { enabled = [\"get_hover\", \"get_tool_support\"] }");
    let mut mcp = workspace.start();

    let tools = listed(&mut mcp);
    let mut exposed = names(&tools);
    exposed.sort_unstable();
    assert_eq!(exposed, ["get_hover", "get_tool_support"]);
    let response = mcp.call(
        "get_references",
        &json!({"file_path": file, "line": 1, "character": 1}),
    );
    assert!(failed(&response), "{response}");
    let sent = workspace.received("fake", "textDocument/references");
    assert_eq!(sent.len(), 0, "{sent:?}");
    let support = mcp.ok("get_tool_support", &json!({}));
    let mut reported = names(&support["tools"]);
    reported.sort_unstable();
    assert_eq!(reported, ["get_hover", "get_tool_support"], "{support}");
}

// #995
#[test]
fn test_disabled_tool_is_the_only_one_removed() {
    let (everything, _) = configured("");
    let (restricted, _) = configured("tools = { disabled = [\"restart_server\"] }");
    let all = listed(&mut everything.start());

    let rest = listed(&mut restricted.start());

    let expected: Vec<&str> = names(&all)
        .into_iter()
        .filter(|name| *name != "restart_server")
        .collect();
    assert_eq!(names(&rest), expected);
}

// #995
#[test]
fn test_invalid_tool_selection_stops_startup() {
    let (valid, _) = configured("tools = { enabled = [\"get_hover\"] }");
    drop(valid.start());

    for selection in [
        "tools = { enabled = [\"no_such_tool\"] }",
        "tool_prefix = \"x\"\ntools = { enabled = [\"x_get_hover\"] }",
        "tools = { enabled = [] }",
        "tools = { enabled = [\"get_hover\"], disabled = [\"restart_server\"] }",
    ] {
        let (workspace, _) = configured(selection);
        let status = mcpls()
            .arg("--config")
            .arg(workspace.config_path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("run mcpls");
        assert!(!status.success(), "accepted: {selection}");
    }
}

// #980
#[test]
fn test_usage_skill_is_declared_and_readable_with_prefixed_tool_names() {
    let (workspace, _) = configured("tool_prefix = \"x\"");
    let mut mcp = workspace.start();

    let capabilities = &mcp.initialize_result["capabilities"];
    assert!(
        capabilities["extensions"]["io.modelcontextprotocol/skills"].is_object(),
        "{capabilities}"
    );
    let response = mcp.request(
        "resources/read",
        &json!({"uri": "skill://mcpls-tool-usage/SKILL.md"}),
    );
    let text = response["result"]["contents"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(text.contains("x_get_references"), "{response}");
    assert!(!text.contains("{{"), "unresolved placeholder: {text}");
}
