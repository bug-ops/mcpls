//! #1029: on the native TypeScript server, excluding the declaration drops every
//! declaration of the symbol, as `typescript-language-server` does.

use serde_json::{Map, Value, json};

use crate::harness::{FakeServer, Mcp, Workspace};
use crate::support::{edit_config, range};

const TARGET: &str = r"export function ov(a: string): string;
export function ov(a: number): number;
export function ov(a: any): any { return a; }
export interface Box { a: number; }
export interface Box { b: number; }
export namespace Ns { export const x = 1; }
export namespace Ns { export const y = 2; }
";
const USE: &str = r#"import { ov, Box, Ns } from "./target";
export { ov } from "./target";
export const r = ov("s") + ov(1);
export const b: Box = { a: 1, b: 2 };
export const n = Ns.x + Ns.y;
declare module "./target" { interface Box { c?: number; } }
"#;

/// File, zero-based line, start and end character.
const SPOTS: &[(&str, u32, u32, u32)] = &[
    ("target.ts", 0, 16, 18),
    ("target.ts", 1, 16, 18),
    ("target.ts", 2, 16, 18),
    ("target.ts", 3, 17, 20),
    ("target.ts", 4, 17, 20),
    ("target.ts", 5, 17, 19),
    ("target.ts", 6, 17, 19),
    ("use.ts", 0, 9, 11),
    ("use.ts", 0, 13, 16),
    ("use.ts", 0, 18, 20),
    ("use.ts", 1, 9, 11),
    ("use.ts", 2, 17, 19),
    ("use.ts", 2, 27, 29),
    ("use.ts", 3, 16, 19),
    ("use.ts", 4, 17, 19),
    ("use.ts", 4, 24, 26),
    ("use.ts", 5, 38, 41),
];

/// One queried position: the native server's answers and the locations
/// `typescript-language-server` returns without the declaration.
struct Row {
    label: &'static str,
    file: &'static str,
    line: u32,
    character: u32,
    all: &'static [usize],
    without: &'static [usize],
    definition: &'static [usize],
    expected: &'static [usize],
}

/// Measured on TypeScript 7.0.2 and `typescript-language-server`.
#[rustfmt::skip]
const ROWS: &[Row] = &[
    Row { label: "overload signature 1", file: "target.ts", line: 0, character: 16, all: &[0, 1, 2, 7, 10, 11, 12], without: &[11, 12], definition: &[0, 1, 2], expected: &[7, 10, 11, 12] },
    Row { label: "overload signature 2", file: "target.ts", line: 1, character: 16, all: &[0, 1, 2, 7, 10, 11, 12], without: &[11, 12], definition: &[0, 1, 2], expected: &[7, 10, 11, 12] },
    Row { label: "overload implementation", file: "target.ts", line: 2, character: 16, all: &[0, 1, 2, 7, 10, 11, 12], without: &[11, 12], definition: &[0, 1, 2], expected: &[7, 10, 11, 12] },
    Row { label: "call of ov", file: "use.ts", line: 2, character: 17, all: &[0, 1, 2, 7, 10, 11, 12], without: &[11, 12], definition: &[0, 1, 2], expected: &[0, 1, 2, 7, 10, 11, 12] },
    Row { label: "import of ov", file: "use.ts", line: 0, character: 9, all: &[0, 1, 2, 7, 10, 11, 12], without: &[11, 12], definition: &[0, 1, 2], expected: &[0, 1, 2, 10, 11, 12] },
    Row { label: "re-export of ov", file: "use.ts", line: 1, character: 9, all: &[0, 1, 2, 7, 10, 11, 12], without: &[11, 12], definition: &[0, 1, 2], expected: &[0, 1, 2, 7, 11, 12] },
    Row { label: "Box decl 1", file: "target.ts", line: 3, character: 17, all: &[3, 4, 8, 13, 16], without: &[13], definition: &[3, 4, 16], expected: &[8, 13] },
    Row { label: "Box decl 2", file: "target.ts", line: 4, character: 17, all: &[3, 4, 8, 13, 16], without: &[13], definition: &[3, 4, 16], expected: &[8, 13] },
    Row { label: "Box augmentation", file: "use.ts", line: 5, character: 38, all: &[3, 4, 8, 13, 16], without: &[13], definition: &[3, 4, 16], expected: &[8, 13] },
    Row { label: "use of Box", file: "use.ts", line: 3, character: 16, all: &[3, 4, 8, 13, 16], without: &[13], definition: &[3, 4, 16], expected: &[3, 4, 8, 13, 16] },
    Row { label: "Ns decl 1", file: "target.ts", line: 5, character: 17, all: &[5, 6, 9, 14, 15], without: &[14, 15], definition: &[5, 6], expected: &[9, 14, 15] },
    Row { label: "Ns decl 2", file: "target.ts", line: 6, character: 17, all: &[5, 6, 9, 14, 15], without: &[14, 15], definition: &[5, 6], expected: &[9, 14, 15] },
    Row { label: "use of Ns", file: "use.ts", line: 4, character: 17, all: &[5, 6, 9, 14, 15], without: &[14, 15], definition: &[5, 6], expected: &[5, 6, 9, 14, 15] },
];

fn locations(spots: &[usize]) -> Value {
    spots
        .iter()
        .map(|&index| {
            let (file, line, start, end) = SPOTS[index];
            json!({"uri": format!("$ROOT/{file}"), "range": range(line, start, end)})
        })
        .collect()
}

fn answers(row: &Row, definition: Value) -> [(String, Value); 3] {
    let at = format!("{}:{}:{}", row.file, row.line, row.character);
    [
        (
            format!("textDocument/references|{at}|true"),
            json!({"result": locations(row.all)}),
        ),
        (
            format!("textDocument/references|{at}|false"),
            json!({"result": locations(row.without)}),
        ),
        (format!("textDocument/definition|{at}|"), definition),
    ]
}

fn start(lookup: &Map<String, Value>, barrier: u32) -> (Workspace, Mcp) {
    let workspace = Workspace::new(&[FakeServer {
        id: "fake",
        extension: "ts",
        script: json!({
            "server_info": {"name": "typescript-go", "version": "7.0.2"},
            "on": {"initialized": [{
                "method": "experimental/serverStatus",
                "params": {"health": "ok", "quiescent": true},
            }]},
            "lookup": lookup,
            "barrier": barrier,
        }),
    }]);
    edit_config(&workspace, |text| {
        text.replacen(
            "command = \"perl\"\n",
            "command = \"perl\"\nrequest_timeout_seconds = 5\n",
            1,
        )
    });
    let target = workspace.write("target.ts", TARGET);
    workspace.write("use.ts", USE);
    let mut mcp = workspace.start();
    mcp.wait_ready(&target);
    (workspace, mcp)
}

/// Locations without the declaration, as sorted zero-based `(file, line, start)`.
fn references(workspace: &Workspace, mcp: &mut Mcp, row: &Row) -> Vec<(String, u64, u64)> {
    let result = mcp.ok(
        "get_references",
        &json!({
            "file_path": workspace.root.join(row.file),
            "line": row.line + 1,
            "character": row.character + 1,
            "include_declaration": false,
        }),
    );
    let mut found: Vec<_> = result["locations"]
        .as_array()
        .expect("locations")
        .iter()
        .map(|location| {
            let uri = location["uri"].as_str().expect("uri");
            let start = &location["range"]["start"];
            (
                uri.rsplit('/').next().expect("file name").to_owned(),
                start["line"].as_u64().expect("line") - 1,
                start["character"].as_u64().expect("character") - 1,
            )
        })
        .collect();
    found.sort();
    found
}

fn spots(indexes: &[usize]) -> Vec<(String, u64, u64)> {
    let mut spots: Vec<_> = indexes
        .iter()
        .map(|&index| {
            let (file, line, start, _) = SPOTS[index];
            (file.to_owned(), u64::from(line), u64::from(start))
        })
        .collect();
    spots.sort();
    spots
}

#[test]
fn test_get_references_without_declaration_matches_typescript_language_server() {
    let lookup = ROWS
        .iter()
        .flat_map(|row| answers(row, json!({"result": locations(row.definition)})))
        .collect();
    let (workspace, mut mcp) = start(&lookup, 1);

    let mismatched: Vec<_> = ROWS
        .iter()
        .filter(|row| references(&workspace, &mut mcp, row) != spots(row.expected))
        .map(|row| row.label)
        .collect();

    assert!(mismatched.is_empty(), "differs at {mismatched:?}");
}

#[test]
fn test_get_references_sends_both_references_and_the_definition_concurrently() {
    let row = &ROWS[0];
    let lookup = answers(row, json!({"result": locations(row.definition)}))
        .into_iter()
        .collect();
    // No reply is sent until all three requests are pending.
    let (workspace, mut mcp) = start(&lookup, 3);

    let found = references(&workspace, &mut mcp, row);

    assert_eq!(found, spots(row.expected));
}

#[test]
fn test_get_references_with_a_failed_definition_drops_only_the_queried_declaration() {
    let row = &ROWS[0];
    let failure = json!({"error": {"code": -32603, "message": "no definition"}});
    let lookup = answers(row, failure).into_iter().collect();
    let (workspace, mut mcp) = start(&lookup, 1);

    let found = references(&workspace, &mut mcp, row);

    let queried = (row.file, row.line, row.character);
    let kept: Vec<usize> = row
        .all
        .iter()
        .copied()
        .filter(|&index| {
            let (file, line, start, _) = SPOTS[index];
            (file, line, start) != queried
        })
        .collect();
    assert_eq!(found, spots(&kept));
    assert_eq!(
        workspace.received("fake", "textDocument/definition").len(),
        1
    );
}
