//! #1091: a completion whose edit replaces text before the cursor reports the
//! range it replaces.

use std::sync::Arc;
use std::{assert_matches, fs};

use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::BufReader;

use super::testing::*;
use crate::config::ServerId;
use crate::test_lsp::client_path;

/// The wire form of `get_completions` at 1-based (`line`, `character`) of
/// `content`, the fake server answering with `response`.
async fn completions_wire(content: &str, line: u32, character: u32, response: Value) -> Value {
    let dir = TempDir::new().unwrap();
    let server_id = ServerId::from_static("rust");
    let caps = lsp_types::ServerCapabilities {
        completion_provider: Some(lsp_types::CompletionOptions::default()),
        ..Default::default()
    };
    let (translator, mut server) = translator_with_capabilities_and_encoding(
        &dir,
        &server_id,
        caps,
        lsp_types::PositionEncodingKind::UTF8,
    );
    let path = dir.path().join("main.rs");
    fs::write(&path, content).unwrap();
    let translator = Arc::new(translator);
    let handle = {
        let translator = Arc::clone(&translator);
        let path = path.to_string_lossy().to_string();
        tokio::spawn(async move {
            translator
                .handle_completions(client_path(path), pos(line, character), None)
                .await
                .map(|result| serde_json::to_value(result).unwrap())
        })
    };
    let mut wire = BufReader::new(&mut server.write_stdout);
    let opened = read_framed_message(&mut wire).await;
    assert_eq!(opened["method"], "textDocument/didOpen");
    let request = read_framed_message(&mut wire).await;
    assert_eq!(request["method"], "textDocument/completion");
    write_response(&mut server.read_half_stdin, &request["id"], response).await;
    handle.await.unwrap().unwrap()
}

/// `s.|`: the server replaces the dot (LSP 0-based characters 1..2) with
/// `.area`, so the item must say that columns 2..3 of line 1 are replaced.
#[tokio::test(start_paused = true)]
async fn completion_replacing_the_dot_reports_its_range() {
    let wire = completions_wire(
        "s.",
        1,
        3,
        json!([{
            "label": "area",
            "textEdit": {
                "range": {
                    "start": {"line": 0, "character": 1},
                    "end": {"line": 0, "character": 2},
                },
                "newText": ".area",
            },
        }]),
    )
    .await;

    let item = &wire["items"][0];
    assert_eq!(item["insert_text"], ".area");
    assert_eq!(
        item["replace_range"],
        json!({
            "start": {"line": 1, "character": 2},
            "end": {"line": 1, "character": 3},
        })
    );
    assert_matches!(wire["items"].as_array(), Some(items) if items.len() == 1);
}
