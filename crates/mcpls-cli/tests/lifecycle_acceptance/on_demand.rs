//! #975: on-demand start, honest reports about dormant servers and the keys.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use mcpls_core::bridge::resources::make_uri;
use serde_json::{Value, json};

use crate::harness::{FakeServer, Mcp, Workspace, eventually, failed, mcpls};
use crate::support::{edit_config, short_indexing_wait};

/// Adds `keys` to the config table of server `id`.
fn server_keys(workspace: &Workspace, id: &str, keys: &str) {
    let table = format!("language_id = \"{id}\"\n");
    edit_config(workspace, |text| {
        text.replacen(&table, &format!("{table}{keys}\n"), 1)
    });
}

fn on_demand(script: Value) -> Workspace {
    let workspace = Workspace::new(&[FakeServer::new(script)]);
    server_keys(&workspace, "fake", "start = \"on_demand\"");
    workspace
}

fn spawns(workspace: &Workspace, id: &str) -> usize {
    workspace.received(id, "initialize").len()
}

/// Blocks until the server is reported dormant, i.e. startup has settled without spawning it.
fn wait_dormant(mcp: &mut Mcp) {
    eventually("the dormant server to be reported", || {
        let result = mcp.ok("get_tool_support", &json!({}));
        result.to_string().contains("\"on_demand\"").then_some(())
    });
}

fn symbols(mcp: &mut Mcp, file: &Path) -> Value {
    mcp.call("get_document_symbols", &json!({"file_path": file}))
}

#[test]
fn test_on_demand_server_is_started_by_the_first_call_not_at_startup() {
    let workspace = on_demand(json!({}));
    let file = workspace.write("a.fk", "zeta\n");
    let mut mcp = workspace.start();
    // A round trip plus a grace period in which an eager server would spawn.
    mcp.request("tools/list", &json!({}));
    wait_dormant(&mut mcp);
    // Absence cannot be polled: a bounded wait in which an eager server would have spawned.
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(spawns(&workspace, "fake"), 0);

    // `ServerInitializing` until startup has settled.
    mcp.wait_ready(&file);

    assert_eq!(spawns(&workspace, "fake"), 1);
}

#[test]
fn test_on_demand_concurrent_first_calls_start_one_process() {
    let workspace = on_demand(json!({"initialize_delay_ms": 500}));
    let file = workspace.write("a.fk", "zeta\n");
    let mut mcp = workspace.start();
    wait_dormant(&mut mcp);
    let params = json!({"name": "get_document_symbols", "arguments": {"file_path": file}});

    let ids = [(); 2].map(|()| mcp.post("tools/call", &params));
    let responses = ids.map(|id| mcp.response(id));

    for response in responses {
        assert!(!failed(&response), "{response}");
    }
    assert_eq!(spawns(&workspace, "fake"), 1);
}

#[test]
fn test_on_demand_start_slower_than_the_deadline_reports_initializing_then_serves() {
    let workspace = on_demand(json!({"initialize_delay_ms": 6000}));
    short_indexing_wait(&workspace);
    let file = workspace.write("a.fk", "zeta\n");
    let mut mcp = workspace.start();
    wait_dormant(&mut mcp);

    let first = symbols(&mut mcp, &file);

    assert!(failed(&first), "{first}");
    assert!(
        first.to_string().to_lowercase().contains("initializ"),
        "{first}"
    );
    mcp.wait_ready(&file);
    assert_eq!(spawns(&workspace, "fake"), 1);
}

#[test]
fn test_on_demand_failed_start_is_reported_and_retried_by_a_later_call() {
    let workspace = on_demand(json!({"fail_first_initialize": true}));
    let file = workspace.write("a.fk", "zeta\n");
    let mut mcp = workspace.start();
    wait_dormant(&mut mcp);

    let first = symbols(&mut mcp, &file);

    assert!(failed(&first), "{first}");
    assert!(
        first.to_string().to_lowercase().contains("failed to start"),
        "{first}"
    );
    mcp.wait_ready(&file);
    assert_eq!(spawns(&workspace, "fake"), 2);
}

#[test]
fn test_get_tool_support_reports_a_dormant_server_without_starting_it() {
    let workspace = on_demand(json!({}));
    let mut mcp = workspace.start();

    wait_dormant(&mut mcp);

    assert_eq!(spawns(&workspace, "fake"), 0);
}

#[test]
fn test_diagnostics_cache_reads_of_a_dormant_server_say_it_is_not_running() {
    let workspace = on_demand(json!({}));
    let file = workspace.write("a.fk", "zeta\n");
    let mut mcp = workspace.start();
    wait_dormant(&mut mcp);

    let tool = mcp.call("get_cached_diagnostics", &json!({"file_path": file}));
    let uri = make_uri(&file).expect("resource URI");
    let resource = mcp.request("resources/read", &json!({"uri": uri}));

    for response in [tool, resource] {
        assert!(failed(&response), "{response}");
        assert!(
            response.to_string().contains("starts on demand"),
            "{response}"
        );
    }
    assert_eq!(spawns(&workspace, "fake"), 0);
}

#[test]
fn test_workspace_symbol_search_reports_not_started_without_starting() {
    let workspace = Workspace::new(&[
        FakeServer::new(json!({"replies": {"workspace/symbol": [{"result": []}]}})),
        FakeServer {
            id: "lazy",
            extension: "lz",
            script: json!({}),
        },
    ]);
    server_keys(&workspace, "lazy", "start = \"on_demand\"");
    let file = workspace.write("a.fk", "zeta\n");
    let mut mcp = workspace.start();
    mcp.wait_ready(&file);

    let result = mcp.ok("workspace_symbol_search", &json!({"query": "zeta"}));

    assert!(result.to_string().contains("\"not_started\""), "{result}");
    assert_eq!(spawns(&workspace, "lazy"), 0);
}

#[test]
fn test_restart_server_all_skips_a_dormant_server() {
    let workspace = on_demand(json!({}));
    let mut mcp = workspace.start();
    wait_dormant(&mut mcp);

    let response = mcp.call("restart_server", &json!({"all": true}));

    assert!(
        response.to_string().contains("starts on demand"),
        "{response}"
    );
    assert_eq!(spawns(&workspace, "fake"), 0);
}

#[test]
fn test_restart_server_naming_a_dormant_server_starts_it() {
    let workspace = on_demand(json!({}));
    let mut mcp = workspace.start();
    wait_dormant(&mut mcp);

    let response = mcp.call("restart_server", &json!({"servers": ["fake"]}));

    assert!(!failed(&response), "{response}");
    assert_eq!(spawns(&workspace, "fake"), 1);
}

/// Stderr of a `mcpls` run with `keys` on its only server.
fn config_error(keys: &str) -> String {
    let workspace = Workspace::new(&[FakeServer::new(json!({}))]);
    server_keys(&workspace, "fake", keys);
    let output = mcpls()
        .arg("--config")
        .arg(workspace.config_path())
        .stdin(Stdio::null())
        .output()
        .expect("run mcpls");
    assert!(!output.status.success(), "{keys} was accepted");
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn test_config_bounds_the_new_server_keys() {
    for keys in ["idle_stop_seconds = 60", "idle_stop_seconds = 86400"] {
        let workspace = Workspace::new(&[FakeServer::new(json!({}))]);
        server_keys(&workspace, "fake", keys);
        let _mcp = workspace.start();
    }

    for (keys, name) in [
        ("idle_stop_seconds = 59", "idle_stop_seconds"),
        ("idle_stop_seconds = 86401", "idle_stop_seconds"),
        ("start = \"sometimes\"", "sometimes"),
        ("client_file_watching = \"maybe\"", "maybe"),
    ] {
        let error = config_error(keys);

        assert!(error.contains(name), "{keys}: {error}");
        assert!(!error.contains("unknown field"), "{keys}: {error}");
    }
}
