//! #1049: the first sweep of a registration skips the files whose fingerprint
//! equals the one recorded before the spawn, and sends every other. Unix
//! only. The lead adds `#[cfg(unix)] mod baseline_acceptance;` to `tests.rs`.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::Write as _;

use super::*;
use crate::lsp::watch_baseline::{Fingerprint, WatchBaseline};

fn touch(path: &Path, nanos: u32) {
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(
            SystemTime::now() - Duration::from_secs(1) + Duration::from_nanos(u64::from(nanos)),
        )
        .unwrap();
}

/// A recent file with a sub-second modification time.
fn recent(root: &Path, name: &str) -> PathBuf {
    let path = root.join(name);
    std::fs::write(&path, name).unwrap();
    touch(&path, 123_456_789);
    path
}

/// A registered connection whose registry holds `baseline`.
fn registered_with(
    fleet: &FakeFleet,
    root: &Path,
    baseline: WatchBaseline,
) -> (ConnectionId, mpsc::UnboundedReceiver<Vec<FileEvent>>) {
    let (sent, received) = mpsc::unbounded_channel();
    let connection = FakeConnection {
        id: ConnectionId::next(),
        registry: Arc::new(
            WatchRegistry::new(
                WorkspaceRoots::for_test(vec![root.to_path_buf()], Vec::new()),
                WatchSignal::default(),
            )
            .with_baseline(baseline),
        ),
        link: Arc::new(FakeLink {
            takes: StdMutex::new(Takes::All),
            sent,
        }),
    };
    let connected = Connected {
        connection,
        received,
    };
    connected.register();
    lock_std(&fleet.connections).push(connected.connection.clone());
    (connected.connection.id, connected.received)
}

async fn told_names(received: &mut mpsc::UnboundedReceiver<Vec<FileEvent>>) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    while let Ok(Some(events)) = timeout(Duration::from_millis(500), received.recv()).await {
        names.extend(events.iter().map(|event| {
            event
                .uri
                .as_ref()
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .to_owned()
        }));
    }
    names
}

/// The probe sees the recent files; the first sweep then skips those that
/// stayed as they were and sends the changed, replaced, unrecorded and
/// whole-second ones, and the baseline is gone afterwards.
#[tokio::test]
async fn first_sweep_skips_only_files_that_stayed_as_probed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let kept = recent(&root, "kept");
    let grown = recent(&root, "grown");
    let retimed = recent(&root, "retimed");
    let replaced = recent(&root, "replaced");
    let whole_second = root.join("whole_second");
    std::fs::write(&whole_second, "x").unwrap();
    File::options()
        .write(true)
        .open(&whole_second)
        .unwrap()
        .set_modified(
            SystemTime::UNIX_EPOCH
                + Duration::from_secs(
                    SystemTime::now()
                        .duration_since(SystemTime::UNIX_EPOCH)
                        .unwrap()
                        .as_secs(),
                ),
        )
        .unwrap();
    let roots = WorkspaceRoots::for_test(vec![root.clone()], Vec::new());
    let baseline = baseline::probe(&roots).expect("a small tree is within the bounds");
    if baseline.is_empty() {
        return;
    }

    let appended = std::fs::OpenOptions::new().append(true).open(&grown);
    appended.unwrap().write_all(b"more").unwrap();
    touch(&retimed, 987_654_321);
    let other = root.join("replaced.new");
    std::fs::write(&other, "replaced").unwrap();
    touch(&other, 123_456_789);
    std::fs::rename(&other, &replaced).unwrap();
    let unrecorded = recent(&root, "unrecorded");

    let (mut engine, fleet) = driven_engine(&root);
    engine.stop_in(WatchMode::Recursive);
    let (connection, mut received) = registered_with(&fleet, &root, baseline);
    let registry = registry_of(&fleet, connection);
    engine.reconcile().await;
    assert!(
        registry.baseline().is_some(),
        "held until the first sweeps end"
    );

    for _ in 0..8 {
        if engine.plans.is_empty() {
            break;
        }
        run_next_sweep(&mut engine).await;
    }

    let told = told_names(&mut received).await;
    assert!(!told.contains("kept"), "{kept:?} was sent: {told:?}");
    for name in ["grown", "retimed", "replaced", "unrecorded", "whole_second"] {
        assert!(told.contains(name), "{name} was not sent: {told:?}");
    }
    assert!(unrecorded.exists());
    assert!(
        registry.baseline().is_none(),
        "dropped after the first sweeps"
    );
}

/// Without a baseline nothing is skipped: the same untouched file is sent.
#[tokio::test]
async fn first_sweep_without_a_baseline_sends_the_untouched_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    recent(&root, "kept");
    let (mut engine, fleet) = driven_engine(&root);
    engine.stop_in(WatchMode::Recursive);
    let (_connection, mut received) = registered(&fleet, &root, Takes::All);
    engine.reconcile().await;

    run_next_sweep(&mut engine).await;

    assert!(told_names(&mut received).await.contains("kept"));
}

/// The probe records only files a first sweep would report, so an old file is
/// not in the baseline.
#[test]
fn probe_records_recent_files_and_leaves_old_ones_out() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let fresh = recent(&root, "fresh");
    let old = root.join("old");
    std::fs::write(&old, "x").unwrap();
    File::options()
        .write(true)
        .open(&old)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_hours(24) + Duration::from_nanos(7))
        .unwrap();
    let roots = WorkspaceRoots::for_test(vec![root], Vec::new());

    let baseline = baseline::probe(&roots).expect("a small tree is within the bounds");

    let print = |path: &Path| Fingerprint::of(&std::fs::metadata(path).unwrap());
    if print(&fresh).is_some() {
        assert!(baseline.unchanged(&fresh, print(&fresh).as_ref()));
    }
    assert!(!baseline.unchanged(&old, print(&old).as_ref()));
}
