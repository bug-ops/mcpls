//! The engine's stopped / source-failed / watching transitions: a stop or a
//! failure replaces the whole state, so nothing of one run survives into the
//! next (the #1073 / #1074 class).

use std::assert_matches;

use super::*;
use crate::runtime::file_watch::source::{EventFlag, EventHint};

fn working_source() -> SourceFactory {
    Arc::new(|_| Some(Box::new(FakeSource(Arc::default())) as Box<dyn EventSource>))
}

fn event(engine: &mut Engine, path: PathBuf) {
    engine.ingest(RawEvent::Path(path, EventHint::of(EventFlag::Create)));
}

fn partial_plans(engine: &Engine) -> usize {
    engine
        .plans
        .iter()
        .filter(|(_, plan)| plan.cause() == SweepCause::Partial)
        .count()
}

/// A stopped engine holds no pending changes and takes none.
#[tokio::test]
async fn a_stopped_engine_ignores_events_and_holds_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let (mut engine, _fleet) = driven_engine(&root);
    engine.stop_in(WatchMode::Recursive);

    event(&mut engine, root.join("a"));

    assert_matches!(engine.watching, Watching::Stopped);
    assert!(engine.flush_due().is_none());
    assert_eq!(engine.watching.take_pending().len(), 0);
    assert!(engine.partial_roots().is_empty());
    assert!(engine.watched_dirs().is_empty());
}

/// A source that cannot start leaves every root to sweeps, ignores events,
/// and is forgotten by a stop: the next start tries the source again.
#[tokio::test(start_paused = true)]
async fn a_failed_source_is_forgotten_by_a_stop_and_started_again() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let (mut engine, fleet) = driven_engine(&root);
    engine.stop_in(WatchMode::Recursive);
    engine.setup.source = Arc::new(|_| None);
    let (connection, _received) = registered(&fleet, &root, Takes::All);

    engine.reconcile().await;
    engine.reconcile().await;

    assert_matches!(engine.watching, Watching::SourceFailed { .. });
    assert_eq!(engine.partial_roots(), BTreeSet::from([root.clone()]));
    assert_eq!(partial_plans(&engine), 1);
    event(&mut engine, root.join("a"));
    assert!(engine.flush_due().is_none());
    assert!(!engine.setup.active.load(Ordering::Acquire));

    unregister_all(&registry_of(&fleet, connection));
    engine.reconcile().await;
    assert_matches!(engine.watching, Watching::Stopped);
    assert!(engine.partial_roots().is_empty());

    engine.setup.source = working_source();
    register_again(&registry_of(&fleet, connection));
    engine.reconcile().await;
    assert_matches!(engine.watching, Watching::Active(_));
    assert!(engine.partial_roots().is_empty());
    assert!(engine.setup.active.load(Ordering::Acquire));
    engine.stop_watching().await;
}

/// What a run collected, watched and marked is gone after a stop.
#[tokio::test(start_paused = true)]
async fn a_stop_drops_pending_changes_watches_and_partial_roots() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    std::fs::create_dir(root.join("sub")).unwrap();
    let (mut engine, fleet) = driven_engine(&root);
    let (connection, _received) = registered(&fleet, &root, Takes::All);
    engine
        .watch_directories(vec![root.clone(), root.join("sub")])
        .await;
    engine.mark_partial(&root);
    event(&mut engine, root.join("a"));
    assert!(engine.flush_due().is_some());
    assert_eq!(engine.watched_dirs().len(), 2);
    assert!(engine.partial_roots().contains(&root));

    unregister_all(&registry_of(&fleet, connection));
    engine.reconcile().await;

    assert_matches!(engine.watching, Watching::Stopped);
    assert!(engine.flush_due().is_none());
    assert!(engine.watched_dirs().is_empty());
    assert!(engine.partial_roots().is_empty());

    register_again(&registry_of(&fleet, connection));
    engine.reconcile().await;
    assert_matches!(engine.watching, Watching::Active(_));
    assert!(engine.flush_due().is_none());
    assert!(engine.partial_roots().is_empty());
    assert!(engine.watched_dirs().is_empty() || engine.is_enumerating());
    engine.stop_watching().await;
}

/// A stop ends the directory walk the run started and a restart begins a
/// fresh one, in a fresh state.
#[tokio::test]
async fn a_stop_ends_the_directory_walk_and_a_restart_begins_another() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let (mut engine, _fleet) = driven_engine(&root);
    engine.watching = Watching::Stopped;

    engine.start_watching().await;
    assert!(engine.is_enumerating());
    assert!(engine.setup.active.load(Ordering::Acquire));

    engine.stop_watching().await;
    assert_matches!(engine.watching, Watching::Stopped);
    assert!(!engine.is_enumerating());
    assert!(!engine.setup.active.load(Ordering::Acquire));

    engine.start_watching().await;
    assert!(engine.is_enumerating());
    assert!(engine.watched_dirs().is_empty());
    engine.stop_watching().await;
}

/// Stopping a stopped engine, and a failed one, changes nothing and does not
/// fail.
#[tokio::test(start_paused = true)]
async fn stopping_twice_is_the_same_as_stopping_once() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let (mut engine, _fleet) = driven_engine(&root);

    engine.stop_watching().await;
    engine.stop_watching().await;

    assert_matches!(engine.watching, Watching::Stopped);
    assert!(engine.plans.is_empty());
}
