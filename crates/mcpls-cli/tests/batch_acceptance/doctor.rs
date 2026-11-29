//! `mcpls doctor` checks a setup without an MCP client.

use std::process::{Output, Stdio};

use serde_json::{Value, json};

use crate::harness::{FakeServer, Workspace, mcpls};
use crate::support::edit_config;

fn doctor(workspace: &Workspace, flags: &[&str]) -> Output {
    mcpls()
        .arg("--config")
        .arg(workspace.config_path())
        .args(flags)
        .arg("doctor")
        .current_dir(&workspace.root)
        .stdin(Stdio::null())
        .output()
        .expect("run mcpls doctor")
}

fn report(output: &Output) -> String {
    let report: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("stdout is not a JSON report ({error}): {output:?}"));
    report.to_string()
}

fn workspace() -> Workspace {
    let workspace = Workspace::new(&[FakeServer::new(json!({}))]);
    workspace.write("a.fk", "zeta\n");
    workspace
}

// #976
#[test]
fn test_doctor_starts_a_healthy_server_and_shuts_it_down() {
    let workspace = workspace();

    let output = doctor(&workspace, &[]);

    assert!(output.status.success(), "{output:?}");
    assert!(report(&output).contains("fake"));
    assert_eq!(workspace.received("fake", "initialize").len(), 1);
    assert_eq!(workspace.received("fake", "shutdown").len(), 1);
}

// #976
#[test]
fn test_doctor_exits_non_zero_when_an_applicable_server_cannot_start() {
    let workspace = workspace();
    edit_config(&workspace, |text| {
        text.replace("command = \"perl\"", "command = \"mcpls-no-such-server\"")
    });

    let output = doctor(&workspace, &[]);

    assert!(!output.status.success(), "{output:?}");
    assert!(report(&output).contains("fake"));
}

// #976
#[test]
fn test_doctor_never_starts_a_server_refused_by_untrusted_mode() {
    let workspace = workspace();

    let output = doctor(&workspace, &["--workspace-trust", "untrusted"]);

    assert!(output.status.success(), "{output:?}");
    assert!(report(&output).contains("fake"));
    assert_eq!(workspace.received("fake", "initialize").len(), 0);
}
