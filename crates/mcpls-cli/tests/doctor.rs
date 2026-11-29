//! `mcpls doctor`: report shape, exit codes and the servers it must not start.

#![expect(clippy::expect_used, reason = "test code")]

use std::path::Path;
use std::process::{Command, Output, Stdio};

use assert_cmd::cargo::cargo_bin;
use serde_json::{Value, json};
use tempfile::TempDir;

const MISSING_SERVER: &str = "command = \"mcpls-no-such-server\"";

fn server(id: &str, body: &str) -> String {
    format!("[[lsp_servers]]\nlanguage_id = \"{id}\"\n{body}\n")
}

/// Runs `mcpls <flags> doctor` in a fresh workspace configured with `servers`.
fn doctor(servers: &str, flags: &[&str]) -> Output {
    let state = TempDir::new().expect("state dir");
    let workspace = TempDir::new().expect("workspace dir");
    let config = state.path().join("mcpls.toml");
    std::fs::write(&config, servers).expect("config");
    run(&config, workspace.path(), flags)
}

fn run(config: &Path, workspace: &Path, flags: &[&str]) -> Output {
    Command::new(cargo_bin("mcpls"))
        .env_remove("MCPLS_LOG")
        .env_remove("MCPLS_CONFIG")
        .env_remove("MCPLS_TRUST_PROJECT_CONFIG")
        .env_remove("MCPLS_LOG_JSON")
        .arg("--config")
        .arg(config)
        .args(flags)
        .arg("doctor")
        .current_dir(workspace)
        .stdin(Stdio::null())
        .output()
        .expect("run mcpls doctor")
}

fn report(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("stdout is not a JSON report ({error}): {output:?}"))
}

#[test]
fn test_doctor_reports_a_missing_executable_as_unhealthy() {
    let output = doctor(&server("ghost", MISSING_SERVER), &[]);

    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let report = report(&output);
    assert_eq!(report["verdict"], "unhealthy");
    let ghost = &report["servers"][0];
    assert_eq!(ghost["id"], "ghost");
    assert_eq!(ghost["applicability"], "admitted");
    assert_eq!(ghost["executable"], Value::Null);
    assert_eq!(ghost["initialize"]["outcome"], "failed");
    assert!(
        ghost["initialize"]["error"]
            .as_str()
            .is_some_and(|error| error.contains("mcpls-no-such-server")),
        "{report}"
    );
}

#[test]
fn test_doctor_reports_a_server_without_project_markers_as_not_applicable() {
    let body = format!("{MISSING_SERVER}\nheuristics = {{ project_markers = [\"nope.marker\"] }}");

    let output = doctor(&server("ghost", &body), &[]);

    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        report(&output),
        json!({
            "verdict": "healthy",
            "servers": [{
                "id": "ghost",
                "language": "ghost",
                "applicability": "not_applicable",
            }],
        })
    );
}

#[test]
fn test_doctor_tells_apart_entries_that_share_an_id() {
    let inapplicable =
        format!("{MISSING_SERVER}\nheuristics = {{ project_markers = [\"nope.marker\"] }}");
    let servers = format!(
        "{}{}",
        server("ghost", &inapplicable),
        server("ghost", MISSING_SERVER)
    );

    let output = doctor(&servers, &[]);

    let report = report(&output);
    assert_eq!(report["servers"][0]["applicability"], "not_applicable");
    assert_eq!(report["servers"][1]["applicability"], "admitted");
}

#[test]
fn test_doctor_reports_a_refused_server_with_the_way_to_allow_it() {
    let output = doctor(
        &server("ghost", MISSING_SERVER),
        &["--workspace-trust", "untrusted"],
    );

    assert!(output.status.success(), "{output:?}");
    let report = report(&output);
    assert_eq!(report["verdict"], "healthy");
    assert_eq!(report["servers"][0]["applicability"], "refused");
    assert!(
        report["servers"][0]["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("--allow-server ghost")),
        "{report}"
    );
}

#[test]
fn test_doctor_fails_like_a_normal_run_on_an_invalid_configuration() {
    let output = doctor("[[lsp_servers]]\nunknown_key = true\n", &[]);

    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
}

#[cfg(unix)]
#[path = "backlog_acceptance/harness.rs"]
#[expect(dead_code, reason = "shared harness; this target uses a subset")]
mod harness;

#[cfg(unix)]
mod with_fake_server {
    use serde_json::json;

    use super::*;
    use crate::harness::{FakeServer, Workspace};

    #[test]
    fn test_doctor_reports_executable_and_coverage_of_a_running_server() {
        let workspace = Workspace::new(&[FakeServer::new(json!({
            "capabilities": {"textDocumentSync": 1, "hoverProvider": true},
        }))]);

        let output = run(&workspace.config_path(), &workspace.root, &[]);

        assert!(output.status.success(), "{output:?}");
        let report = report(&output);
        let server = &report["servers"][0];
        assert!(
            server["executable"]
                .as_str()
                .is_some_and(|path| Path::new(path).ends_with("perl")),
            "{report}"
        );
        assert_eq!(server["initialize"]["outcome"], "succeeded");
        let tools = server["initialize"]["coverage"]["languages"]
            .as_array()
            .and_then(|languages| languages.iter().find(|entry| entry["language"] == "fake"))
            .and_then(|entry| entry["tools"].as_array())
            .unwrap_or_else(|| panic!("no coverage for the fake language: {report}"));
        let status = |tool: &str| {
            tools
                .iter()
                .find(|entry| entry["tool"] == tool)
                .map(|entry| entry["status"].clone())
        };
        assert_eq!(status("hover"), Some(json!("supported")));
        assert_eq!(status("rename"), Some(json!("capability_not_advertised")));
        assert_eq!(workspace.received("fake", "shutdown").len(), 1);
        assert_eq!(workspace.received("fake", "exit").len(), 1);
    }

    #[test]
    fn test_doctor_never_runs_a_refused_server_command() {
        let state = TempDir::new().expect("state dir");
        let marker = state.path().join("started");
        let command = format!(
            "command = \"/bin/sh\"\nargs = [\"-c\", \"touch '{}'\"]",
            marker.display()
        );
        let config = state.path().join("mcpls.toml");
        std::fs::write(&config, server("ghost", &command)).expect("config");
        let workspace = TempDir::new().expect("workspace dir");

        let output = run(
            &config,
            workspace.path(),
            &["--workspace-trust", "untrusted"],
        );

        assert!(output.status.success(), "{output:?}");
        assert!(!marker.exists(), "the refused server ran");
    }
}
