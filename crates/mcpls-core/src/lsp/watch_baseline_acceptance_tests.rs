//! #1049: the fingerprint, the baseline lookup, the spawn history and the
//! time to live of a registry's baseline. Unix only: no other platform has a
//! change time. The lead adds `#[cfg(all(test, unix))] mod
//! watch_baseline_acceptance_tests;` to `lsp/mod.rs`.

#![expect(
    clippy::unwrap_used,
    reason = "test code; a panic is the failure signal"
)]

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde_json::json;

use super::watch_baseline::{BASELINE_TTL, Fingerprint, SpawnHistory, WatchBaseline};
use super::watched_files::{WatchRegistry, WatchSignal};
use crate::bridge::WorkspaceRoots;

fn fingerprint(path: &Path) -> Option<Fingerprint> {
    Fingerprint::of(&fs::metadata(path).unwrap())
}

/// A file with a sub-second modification time and its fingerprint; `None`
/// where the file system keeps whole seconds only.
fn recorded(dir: &Path, name: &str) -> Option<(PathBuf, Fingerprint)> {
    let path = dir.join(name);
    fs::write(&path, "content").unwrap();
    File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_789))
        .unwrap();
    let fingerprint = fingerprint(&path)?;
    Some((path, fingerprint))
}

fn baseline_of(path: &Path, fingerprint: Fingerprint) -> WatchBaseline {
    WatchBaseline::new(HashMap::from([(path.to_path_buf(), fingerprint)]))
}

#[test]
fn an_untouched_file_equals_its_recorded_fingerprint() {
    let dir = tempfile::tempdir().unwrap();
    let Some((path, fingerprint)) = recorded(dir.path(), "a") else {
        return;
    };
    let baseline = baseline_of(&path, fingerprint);

    assert!(baseline.unchanged(&path, Some(&fingerprint)));
}

#[test]
fn a_file_with_a_whole_second_mtime_has_no_fingerprint() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a");
    fs::write(&path, "x").unwrap();
    File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000))
        .unwrap();

    assert!(fingerprint(&path).is_none());
}

#[test]
fn a_different_size_mtime_ctime_or_inode_is_not_unchanged() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let Some((path, before)) = recorded(dir.path(), "a") else {
        return;
    };
    let baseline = baseline_of(&path, before);

    // Size.
    fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"more")
        .unwrap();
    let grown = fingerprint(&path);
    assert!(!baseline.unchanged(&path, grown.as_ref()), "size");

    // Modification time alone.
    let Some((path, before)) = recorded(dir.path(), "b") else {
        return;
    };
    let baseline = baseline_of(&path, before);
    File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + Duration::new(1_700_000_001, 5))
        .unwrap();
    assert!(
        !baseline.unchanged(&path, fingerprint(&path).as_ref()),
        "mtime"
    );

    // Change time alone: same content, size and modification time.
    let Some((path, before)) = recorded(dir.path(), "c") else {
        return;
    };
    let baseline = baseline_of(&path, before);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    if fingerprint(&path).is_some() {
        assert!(
            !baseline.unchanged(&path, fingerprint(&path).as_ref()),
            "ctime"
        );
    }

    // A file replaced by another one of the same size and time.
    let Some((path, before)) = recorded(dir.path(), "d") else {
        return;
    };
    let baseline = baseline_of(&path, before);
    let other = dir.path().join("d.new");
    fs::write(&other, "content").unwrap();
    File::options()
        .write(true)
        .open(&other)
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_789))
        .unwrap();
    fs::rename(&other, &path).unwrap();
    assert!(
        !baseline.unchanged(&path, fingerprint(&path).as_ref()),
        "inode"
    );
}

#[test]
fn an_unrecorded_or_unreadable_file_is_not_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let Some((path, fingerprint)) = recorded(dir.path(), "a") else {
        return;
    };
    let baseline = baseline_of(&path, fingerprint);

    assert!(!baseline.unchanged(&dir.path().join("other"), Some(&fingerprint)));
    assert!(!baseline.unchanged(&path, None));
}

fn registry() -> WatchRegistry {
    WatchRegistry::new(
        WorkspaceRoots::for_test(vec![PathBuf::from("/ws")], Vec::new()),
        WatchSignal::default(),
    )
}

fn register_everything(registry: &WatchRegistry) {
    registry
        .register(Some(&json!({"registrations": [{
            "id": "all",
            "method": "workspace/didChangeWatchedFiles",
            "registerOptions": {"watchers": [{"globPattern": "**/*"}]},
        }]})))
        .unwrap();
}

#[test]
fn history_wants_a_baseline_until_a_connection_never_registered() {
    let history = SpawnHistory::default();
    assert!(history.wants_baseline(), "no connection yet");

    let first = Arc::new(registry().with_registered_flag(history.record()));
    assert!(
        !history.wants_baseline(),
        "the first connection never registered"
    );

    register_everything(&first);
    assert!(history.wants_baseline(), "the first connection registered");

    let second = Arc::new(registry().with_registered_flag(history.record()));
    assert!(
        !history.wants_baseline(),
        "the latest connection never registered"
    );

    drop(first);
    drop(second);
    assert!(
        !history.wants_baseline(),
        "the record outlives the registry of a connection that never registered"
    );
}

#[tokio::test(start_paused = true)]
async fn the_baseline_is_dropped_after_its_time_to_live_and_not_before() {
    let registry = Arc::new(
        WatchRegistry::new(
            WorkspaceRoots::for_test(vec![PathBuf::from("/ws")], Vec::new()),
            WatchSignal::default(),
        )
        .with_baseline(WatchBaseline::default()),
    );
    registry.expire_baseline();
    tokio::task::yield_now().await;

    tokio::time::advance(BASELINE_TTL / 2).await;
    tokio::task::yield_now().await;
    assert!(registry.baseline().is_some(), "before the time to live");

    tokio::time::advance(BASELINE_TTL).await;
    tokio::task::yield_now().await;
    assert!(registry.baseline().is_none(), "after the time to live");
}
