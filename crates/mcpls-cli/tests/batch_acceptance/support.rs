//! Helpers on top of the shared harness.

use serde_json::{Value, json};

use crate::harness::Workspace;

pub fn range(line: u32, start: u32, end: u32) -> Value {
    json!({
        "start": {"line": line, "character": start},
        "end": {"line": line, "character": end},
    })
}

/// Rewrites the generated config file of `workspace`.
pub fn edit_config(workspace: &Workspace, edit: impl FnOnce(String) -> String) {
    let path = workspace.config_path();
    let text = std::fs::read_to_string(&path).expect("config");
    std::fs::write(&path, edit(text)).expect("config");
}

/// Appends an `[mcp]` table with `body` to the config of `workspace`.
pub fn mcp_section(workspace: &Workspace, body: &str) {
    edit_config(workspace, |text| format!("{text}\n[mcp]\n{body}\n"));
}

/// Sets the shortest accepted indexing wait, so a test of it stays short.
pub fn short_indexing_wait(workspace: &Workspace) {
    edit_config(workspace, |text| {
        text.replacen(
            "[workspace]\n",
            "[workspace]\nindexing_ready_timeout_seconds = 4\n",
            1,
        )
    });
}
