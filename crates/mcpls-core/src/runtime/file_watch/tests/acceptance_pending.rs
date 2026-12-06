//! Acceptance tests of the #1078 batch that need new engine API:
//! `SweepCoverage::Unreadable` (#1088) and the stop flag of `enumerate`
//! (#1078). The lead adds `mod acceptance_pending;` to `tests.rs` once the
//! stubs exist.

use std::assert_matches;

use super::*;

fn unreadable_done(plan: SweepPlan, began: SystemTime) -> SweepDone {
    SweepDone {
        plan,
        outcome: SweepOutcome {
            coverage: SweepCoverage::Unreadable,
            ..SweepOutcome::default()
        },
        began,
        took: Duration::ZERO,
    }
}

/// #1088 consumer (c): a registration sweep that could not read part of the
/// root leaves the connection `First` and the root partial.
#[tokio::test]
async fn unreadable_registration_sweep_keeps_connection_first_and_root_partial() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let (mut engine, fleet) = driven_engine(&root);
    engine.setup.per_directory = false;
    engine.source = None;
    let (connection, _received) = registered(&fleet, &root, Takes::All);
    engine.reconcile().await;
    let plan = engine.plans.pop().expect("the first sweep").1;
    assert_eq!(plan.cause(), SweepCause::Registered);

    engine
        .finish_sweep(Ok(Ok(unreadable_done(plan, SystemTime::now()))))
        .await;

    assert_eq!(
        engine.coverage[&(connection, root.clone())],
        RootCoverage::First
    );
    assert!(engine.partial.contains(&root), "root not partial");
}

/// #1088 consumer (b): the next partial sweep after an unreadable one looks
/// back as far as the previous one did.
#[tokio::test]
async fn unreadable_partial_sweep_keeps_the_previous_since() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let (mut engine, _fleet) = driven_engine(&root);
    engine.mark_partial(&root);
    let (_, plan) = engine.plans.pop().expect("the partial sweep");
    let previous = plan.since();
    engine.last_flush = SystemTime::now() + Duration::from_hours(1);

    engine
        .finish_sweep(Ok(Ok(unreadable_done(plan, SystemTime::now()))))
        .await;

    let (_, next) = engine
        .plans
        .iter()
        .find(|(_, plan)| plan.cause() == SweepCause::Partial)
        .expect("the next sweep");
    assert_eq!(next.since(), previous);
}

/// #1088: `Unreadable` is what a permission denial reads as, not `Truncated`.
#[cfg(unix)]
#[test]
fn sweep_over_permission_denied_directory_is_unreadable() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let locked = dir.path().join("locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_dir(&locked).is_ok() {
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        return;
    }
    let plan = SweepPlan::lost(
        dir.path().to_path_buf(),
        ConnectionId::next(),
        SystemTime::UNIX_EPOCH,
        Vec::new(),
    );

    let outcome = sweep(&plan, dir.path(), &BTreeMap::new(), &Arc::default());

    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_matches!(outcome.coverage, SweepCoverage::Unreadable);
}

/// #1078: an enumeration told to stop reports nothing more, `Finished`
/// included, so the engine does not read a cut walk as complete.
#[test]
fn stopped_enumeration_never_reports_finished() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    for name in ["a", "b"] {
        std::fs::create_dir(root.join(name)).unwrap();
        std::fs::write(root.join(name).join("f"), "").unwrap();
    }
    let (batches, mut received) = mpsc::channel(8);
    let stop = Arc::new(AtomicBool::new(true));

    enumerate(&root, &batches, &stop);
    drop(batches);

    let mut finished = false;
    while let Some(batch) = received.blocking_recv() {
        finished |= matches!(batch, Enumerated::Finished(_));
    }
    assert!(!finished, "a stopped walk reported Finished");
}

/// #1078: with the flag clear the walk still ends with `Finished`.
#[test]
fn running_enumeration_reports_finished() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let (batches, mut received) = mpsc::channel(8);

    enumerate(&root, &batches, &Arc::default());
    drop(batches);

    let mut last = None;
    while let Some(batch) = received.blocking_recv() {
        last = Some(batch);
    }
    let ended = matches!(last, Some(Enumerated::Finished(ref done)) if *done == root);
    assert!(ended, "the walk did not end with Finished");
}
