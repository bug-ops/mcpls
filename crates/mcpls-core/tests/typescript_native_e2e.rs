//! Checks `get_references` against the real native TypeScript server, which
//! mcpls selects on its own when TypeScript 7 is installed outside the
//! workspace.
//!
//! Needs `typescript@7` installed globally, with no TypeScript 6 or older next
//! to `typescript-language-server`, and a built `mcpls` binary.
//! Run with: `cargo nextest run --run-ignored ignored-only -E 'binary(typescript_native_e2e)'`

#![expect(
    clippy::expect_used,
    reason = "test code; a panic is the failure signal"
)]

#[path = "e2e/mcp_client.rs"]
mod mcp_client;

use std::fs::{self, File};
use std::path::Path;
use std::process::Stdio;
use std::thread::sleep;
use std::time::{Duration, Instant};

use mcp_client::McpClient;
use serde_json::{Value, json};
use tempfile::TempDir;

const READY_TIMEOUT: Duration = Duration::from_mins(2);
const NATIVE_SELECTED: &str = "starting the native TypeScript server";

const LIB: &str = "export function greet(name: string): string {\n  return `hi ${name}`;\n}\n";
const MAIN: &str = r#"import { greet } from "./lib.js";
export { greet } from "./lib.js";
interface Shape { area(): number }
class Sq implements Shape { area(): number { return 1; } }
const s: Shape = new Sq();
greet(String(s.area()));
"#;

/// File name, 1-based line and 1-based column.
type Spot = (&'static str, u64, u64);

/// A symbol and every place it occurs, in ascending order.
struct Symbol {
    declaration: Spot,
    uses: &'static [Spot],
}

const SYMBOLS: [Symbol; 2] = [
    Symbol {
        declaration: ("lib.ts", 1, 17),
        uses: &[("main.ts", 1, 10), ("main.ts", 2, 10), ("main.ts", 6, 1)],
    },
    Symbol {
        declaration: ("main.ts", 3, 19),
        uses: &[("main.ts", 4, 29), ("main.ts", 6, 16)],
    },
];

fn write_workspace(workspace: &Path) {
    fs::create_dir(workspace).expect("workspace directory");
    for (file, contents) in [
        ("package.json", r#"{"type":"module"}"#),
        (
            "tsconfig.json",
            r#"{"compilerOptions":{"strict":true,"module":"nodenext"}}"#,
        ),
        ("lib.ts", LIB),
        ("main.ts", MAIN),
    ] {
        fs::write(workspace.join(file), contents).expect("fixture file");
    }
}

/// The default TypeScript entry: `selection = "auto"` is what lets mcpls start
/// the native `tsc` in place of `typescript-language-server`.
fn write_config(workspace: &Path, config: &Path) {
    let contents = json!({
        "workspace": {"roots": [workspace]},
        "lsp_servers": [{
            "language_id": "typescript",
            "command": "typescript-language-server",
            "selection": "auto",
            "args": ["--stdio"],
            "file_patterns": ["**/*.ts"],
            "timeout_seconds": 120,
        }],
    });
    fs::write(
        config,
        toml::to_string(&contents).expect("serializable config"),
    )
    .expect("config file");
}

fn references(
    client: &mut McpClient,
    workspace: &Path,
    symbol: &Symbol,
    include_declaration: bool,
) -> anyhow::Result<Vec<(String, u64, u64)>> {
    let (file, line, character) = symbol.declaration;
    let response = client.call_tool(
        "get_references",
        &json!({
            "file_path": workspace.join(file),
            "line": line,
            "character": character,
            "include_declaration": include_declaration,
        }),
    )?;
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .expect("text content");
    let result: Value = serde_json::from_str(text)?;
    let mut found: Vec<_> = result["locations"]
        .as_array()
        .expect("locations array")
        .iter()
        .map(|location| {
            let uri = location["uri"].as_str().expect("uri");
            let start = &location["range"]["start"];
            (
                uri.rsplit('/').next().expect("file name").to_owned(),
                start["line"].as_u64().expect("line"),
                start["character"].as_u64().expect("character"),
            )
        })
        .collect();
    found.sort();
    Ok(found)
}

fn owned(spots: impl IntoIterator<Item = Spot>) -> Vec<(String, u64, u64)> {
    let mut spots: Vec<_> = spots
        .into_iter()
        .map(|(file, line, character)| (file.to_owned(), line, character))
        .collect();
    spots.sort();
    spots
}

#[test]
#[ignore = "requires typescript 7 installed globally"]
fn test_get_references_on_native_typescript_with_and_without_the_declaration() {
    let dir = TempDir::new().expect("temporary directory");
    let root = dunce::canonicalize(dir.path()).expect("canonical directory");
    let workspace = root.join("workspace");
    let config = root.join("mcpls.toml");
    let log = root.join("mcpls.log");
    write_workspace(&workspace);
    write_config(&workspace, &config);

    let mut client = McpClient::spawn_with_stderr(
        &[
            "--config",
            config.to_str().expect("UTF-8 path"),
            "--log-level",
            "info",
        ],
        Stdio::from(File::create(&log).expect("log file")),
    )
    .expect("mcpls binary");
    client.initialize().expect("MCP initialize");
    let log_text = || fs::read_to_string(&log).expect("mcpls log");

    let deadline = Instant::now() + READY_TIMEOUT;
    for symbol in &SYMBOLS {
        let everywhere = owned(symbol.uses.iter().copied().chain([symbol.declaration]));
        loop {
            let found = references(&mut client, &workspace, symbol, true);
            if found.as_ref().is_ok_and(|found| *found == everywhere) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "no complete answer for {:?}: {found:?}\n{}",
                symbol.declaration,
                log_text()
            );
            sleep(Duration::from_millis(500));
        }
    }
    // Without this a JavaScript tsserver, which needs no workaround, would pass too.
    assert!(
        log_text().contains(NATIVE_SELECTED),
        "mcpls did not start the native TypeScript server\n{}",
        log_text()
    );

    for symbol in &SYMBOLS {
        let found = references(&mut client, &workspace, symbol, false).expect("get_references");
        assert_eq!(
            found,
            owned(symbol.uses.iter().copied()),
            "without the declaration at {:?}",
            symbol.declaration
        );
    }
}
