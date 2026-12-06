//! Repository-level acceptance checks of the #1078 batch: lockfile floors
//! (#1076), the `ring` ban (#1090) and the `assert_matches!` convention
//! (#1086).

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code; a panic is the failure signal"
)]

use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("the workspace root exists")
}

fn version_triple(text: &str) -> [u64; 3] {
    let mut parts = text
        .split(|c: char| !c.is_ascii_digit())
        .map(|part| part.parse::<u64>().unwrap_or(0));
    std::array::from_fn(|_| parts.next().unwrap_or(0))
}

fn locked_version(lock: &toml::Value, name: &str) -> [u64; 3] {
    lock["package"]
        .as_array()
        .expect("a lockfile lists packages")
        .iter()
        .filter(|package| package["name"].as_str() == Some(name))
        .map(|package| version_triple(package["version"].as_str().unwrap()))
        .max()
        .unwrap_or_else(|| panic!("{name} is not locked"))
}

#[test]
fn lockfile_holds_the_compatible_fixes_of_1076() {
    let text = std::fs::read_to_string(workspace_root().join("Cargo.lock")).unwrap();
    let lock: toml::Value = toml::from_str(&text).unwrap();

    assert!(locked_version(&lock, "rmcp") >= [3, 12, 1], "rmcp");
    assert!(locked_version(&lock, "jiff") >= [1, 1, 0], "jiff");
    assert!(locked_version(&lock, "http") >= [1, 6, 0], "http");
}

#[test]
fn deny_toml_bans_ring_1090() {
    let text = std::fs::read_to_string(workspace_root().join("deny.toml")).unwrap();
    let deny: toml::Value = toml::from_str(&text).unwrap();

    let banned = deny["bans"]
        .get("deny")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .any(|entry| {
            let name = entry
                .as_str()
                .or_else(|| entry.get("crate").and_then(toml::Value::as_str))
                .or_else(|| entry.get("name").and_then(toml::Value::as_str));
            name.is_some_and(|name| name.split(['@', ' ']).next() == Some("ring"))
        });
    assert!(banned, "`[bans] deny` has no entry for ring");
}

const LISTED_SITES: [&str; 5] = [
    "crates/mcpls-core/src/runtime/file_watch/tests.rs",
    "crates/mcpls-core/src/runtime/file_watch/aggregate.rs",
    "crates/mcpls-core/src/bridge/translator/on_demand.rs",
    "crates/mcpls-core/src/bridge/resources.rs",
    "crates/mcpls-core/src/config/mod.rs",
];

#[test]
fn listed_sites_use_assert_matches_1086() {
    let needle = concat!("assert!(", "matches!(");
    let root = workspace_root();

    let offenders: Vec<_> = LISTED_SITES
        .iter()
        .filter(|file| {
            let compact: String = std::fs::read_to_string(root.join(file))
                .unwrap()
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect();
            compact.contains(needle)
        })
        .collect();

    assert!(offenders.is_empty(), "use assert_matches!: {offenders:?}");
}
