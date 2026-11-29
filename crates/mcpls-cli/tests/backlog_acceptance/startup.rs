//! Startup diagnostics: configuration errors, unavailable servers and logging.

use std::process::Stdio;

use serde_json::{Value, json};
use tempfile::TempDir;

use crate::harness::{FakeServer, Workspace, eventually, mcpls};

// #1003
#[test]
fn test_workspace_root_naming_a_file_fails_the_config_load() {
    let dir = TempDir::new().expect("temp dir");
    let file = dir.path().join("Cargo.toml");
    std::fs::write(&file, "").expect("file root");
    let config = dir.path().join("mcpls.toml");
    std::fs::write(
        &config,
        format!("[workspace]\nroots = ['{}']\n", file.display()),
    )
    .expect("config");

    let output = mcpls()
        .arg("--config")
        .arg(&config)
        .stdin(Stdio::null())
        .output()
        .expect("run mcpls");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("is not a directory"), "{stderr}");
}

// #999
#[test]
fn test_piped_stderr_logs_carry_no_ansi_escapes() {
    let workspace = Workspace::new(&[]);

    let output = mcpls()
        .env_remove("NO_COLOR")
        .arg("--config")
        .arg(workspace.config_path())
        .stdin(Stdio::null())
        .output()
        .expect("run mcpls");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.is_empty(), "mcpls logs its startup");
    assert!(!stderr.contains('\u{1b}'), "{stderr:?}");
}

// #1012
#[test]
fn test_directory_as_file_path_is_reported_as_not_a_regular_file() {
    let workspace = Workspace::new(&[FakeServer::new(json!({}))]);
    let file = workspace.write("a.fk", "zeta\n");
    let directory = workspace.root.join("sub");
    std::fs::create_dir(&directory).expect("directory");
    let mut mcp = workspace.start();
    mcp.wait_ready(&file);

    let response = mcp.call(
        "get_hover",
        &json!({"file_path": directory, "line": 1, "character": 1}),
    );

    assert_eq!(response["error"]["code"], json!(-32602), "{response}");
    assert!(response.to_string().contains("regular file"), "{response}");
}

// #1002
#[test]
fn test_get_tool_support_names_a_server_that_failed_to_start_and_why() {
    let workspace = Workspace::new(&[FakeServer::new(json!({}))]);
    let file = workspace.write("a.fk", "zeta\n");
    let config = workspace.config_path();
    let broken = std::fs::read_to_string(&config).expect("config").replace(
        "command = \"perl\"",
        "command = \"/nonexistent/language-server\"",
    );
    std::fs::write(&config, broken).expect("broken config");
    let mut mcp = workspace.start();
    let hover_error = eventually("the start failure to be reported", || {
        let response = mcp.call(
            "get_hover",
            &json!({"file_path": file, "line": 1, "character": 1}),
        );
        response["error"]["message"]
            .as_str()
            .filter(|message| message.contains("failed to start"))
            .map(str::to_owned)
    });

    let report = mcp.ok("get_tool_support", &json!({}));

    let route: &Value = report["tools"]
        .as_array()
        .and_then(|tools| tools.iter().find(|tool| tool["name"] == "get_hover"))
        .map(|tool| &tool["routes"][0])
        .expect("get_hover route");
    assert_eq!(route["status"], json!("not_started"), "{route}");
    assert_eq!(route["server"], json!("fake"));
    assert_eq!(route["reason"], json!("failed_to_start"));
    assert_eq!(route["message"], json!(hover_error));
}
