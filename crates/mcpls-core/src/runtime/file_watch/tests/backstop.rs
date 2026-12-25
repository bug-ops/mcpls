//! The periodic sweep of a fully watched root, which finds what the watcher
//! lost without saying so (#1143).

use super::*;

const LONG_AGO: Duration = Duration::from_secs(100);

/// A recursive engine with a backstop, one covered connection and its backstop
/// sweep queued.
async fn covered_engine(root: &Path) -> (Engine, Arc<FakeFleet>, ConnectionId) {
    let (mut engine, fleet) = driven_engine(root);
    engine.stop_in(WatchMode::Recursive);
    engine.setup.backstop = Some(BACKSTOP_PERIOD);
    let (connection, _received) = registered(&fleet, root, Takes::All);
    engine.reconcile().await;
    run_next_sweep(&mut engine).await;
    assert_eq!(planned(&engine), [(SweepCause::Backstop, root)]);
    (engine, fleet, connection)
}

fn queued_since(engine: &Engine, cause: SweepCause) -> SystemTime {
    engine
        .plans
        .iter()
        .find(|(_, plan)| plan.cause() == cause)
        .map(|(_, plan)| plan.since())
        .expect("a queued sweep")
}

#[tokio::test(start_paused = true)]
async fn a_change_no_event_told_of_is_found_within_one_period() {
    let mut harness = Harness::with_backstop(Some(BACKSTOP_PERIOD));
    let mut connected = harness.watching(Takes::All).await;

    harness.write("silent");
    let written = Instant::now();
    assert_eq!(connected.next().await[0].0, "silent");
    assert!(written.elapsed() <= BACKSTOP_PERIOD);

    std::fs::remove_file(harness.path("silent")).unwrap();
    assert_eq!(
        connected.next().await,
        [named("silent", FileChangeType::Deleted)]
    );
    tokio::time::sleep(BACKSTOP_PERIOD * 2).await;
    assert!(connected.nothing_yet());
    harness.stop().await;
}

#[tokio::test(start_paused = true)]
async fn without_a_backstop_a_fully_watched_root_is_not_swept() {
    let mut harness = Harness::new();
    let mut connected = harness.watching(Takes::All).await;

    harness.write("silent");
    tokio::time::sleep(BACKSTOP_PERIOD * 2).await;

    assert!(connected.nothing_yet());
    harness.stop().await;
}

#[tokio::test]
async fn the_next_backstop_sweep_looks_back_to_where_the_last_one_began() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let (mut engine, _fleet, _) = covered_engine(&root).await;
    let before = SystemTime::now();

    let started = Instant::now();
    run_next_sweep(&mut engine).await;

    assert_eq!(planned(&engine), [(SweepCause::Backstop, root.as_path())]);
    assert!(queued_since(&engine, SweepCause::Backstop) >= earlier_by(before, MARK_SLACK));
    assert!(engine.plans[0].0 >= started + BACKSTOP_PERIOD);
}

#[tokio::test]
async fn a_partial_root_keeps_its_partial_sweep_and_takes_over_the_look_back() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let (mut engine, _fleet, _) = covered_engine(&root).await;
    let long_ago = SystemTime::UNIX_EPOCH + LONG_AGO;
    engine.plan_sweep(Instant::now(), SweepPlan::backstop(root.clone(), long_ago));

    engine.mark_partial(&root);

    assert_eq!(planned(&engine), [(SweepCause::Partial, root.as_path())]);
    assert_eq!(queued_since(&engine, SweepCause::Partial), long_ago);
    run_next_sweep(&mut engine).await;
    assert_eq!(planned(&engine), [(SweepCause::Partial, root.as_path())]);
}

#[tokio::test]
async fn stopping_owes_the_backstop_look_back_to_every_covered_connection() {
    let long_ago = SystemTime::UNIX_EPOCH + LONG_AGO;
    for running in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let (mut engine, fleet, connection) = covered_engine(&root).await;
        engine.plan_sweep(Instant::now(), SweepPlan::backstop(root.clone(), long_ago));
        if running {
            engine.start_sweep();
        }

        unregister_all(&registry_of(&fleet, connection));
        engine.reconcile().await;
        if running {
            let done = finished(&mut engine.running).await;
            engine.running = None;
            engine.finish_sweep(done).await;
        }
        assert_eq!(planned(&engine), [], "running: {running}");
        register_again(&registry_of(&fleet, connection));
        engine.reconcile().await;

        assert_eq!(
            since_of(&engine, connection),
            [long_ago],
            "running: {running}"
        );
        engine.stop_watching().await;
    }
}

/// A periodic sweep that ends in an error or a panic runs again, looking back
/// as far: nothing was covered.
#[tokio::test]
async fn a_failed_periodic_sweep_is_queued_again() {
    let long_ago = SystemTime::UNIX_EPOCH + LONG_AGO;
    let cases = [
        (SweepCause::Backstop, false),
        (SweepCause::Backstop, true),
        (SweepCause::Partial, false),
        (SweepCause::Partial, true),
    ];
    for (cause, panicked) in cases {
        let case = format!("{cause:?}, panicked: {panicked}");
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let (mut engine, _fleet, _) = covered_engine(&root).await;
        let (overdue, period) = if cause == SweepCause::Partial {
            engine.mark_partial(&root);
            (SweepPlan::partial(root.clone(), long_ago), PARTIAL_PERIOD)
        } else {
            (SweepPlan::backstop(root.clone(), long_ago), BACKSTOP_PERIOD)
        };
        engine.plan_sweep(Instant::now(), overdue);
        engine.start_sweep();
        finished(&mut engine.running).await.unwrap().unwrap();
        let failure = if panicked {
            Err(tokio::spawn(async { panic!("a sweep") }).await.unwrap_err())
        } else {
            Ok(Err(crate::Error::ServerTerminated))
        };

        let failed = Instant::now();
        engine.finish_sweep(failure).await;

        assert_eq!(planned(&engine), [(cause, root.as_path())], "{case}");
        assert_eq!(queued_since(&engine, cause), long_ago, "{case}");
        assert!(engine.plans[0].0 >= failed + period, "{case}");
    }
}

/// An engine whose only queued sweep is of `cause`, for one connection.
async fn engine_with_queued(
    cause: SweepCause,
    root: &Path,
) -> (Engine, Arc<FakeFleet>, ConnectionId) {
    let (mut engine, fleet) = driven_engine(root);
    engine.stop_in(WatchMode::Recursive);
    let (connection, _received) = registered(&fleet, root, Takes::All);
    engine.reconcile().await;
    let long_ago = SystemTime::UNIX_EPOCH + LONG_AGO;
    let other = match cause {
        SweepCause::Rescan => SweepPlan::rescan(root.to_path_buf(), long_ago),
        SweepCause::Lost => SweepPlan::lost(
            root.to_path_buf(),
            connection,
            long_ago,
            vec![root.join("gone")],
        ),
        _ => return (engine, fleet, connection),
    };
    engine.plans.clear();
    engine.plan_sweep(Instant::now(), other);
    (engine, fleet, connection)
}

async fn failure(panicked: bool) -> std::result::Result<Result<SweepDone>, tokio::task::JoinError> {
    if panicked {
        Err(tokio::spawn(async { panic!("a sweep") }).await.unwrap_err())
    } else {
        Ok(Err(crate::Error::ServerTerminated))
    }
}

/// #1157: a registration or recovery sweep that ends in an error or a panic
/// runs again, spaced, with everything it owed.
#[tokio::test]
async fn a_failed_registration_or_recovery_sweep_is_queued_again() {
    for cause in [SweepCause::Registered, SweepCause::Lost, SweepCause::Rescan] {
        for panicked in [false, true] {
            let case = format!("{cause:?}, panicked: {panicked}");
            let dir = tempfile::tempdir().unwrap();
            let root = dunce::canonicalize(dir.path()).unwrap();
            let (mut engine, _fleet, _) = engine_with_queued(cause, &root).await;
            let since = queued_since(&engine, cause);
            engine.start_sweep();
            finished(&mut engine.running).await.unwrap().unwrap();

            let failed = Instant::now();
            engine.finish_sweep(failure(panicked).await).await;

            assert_eq!(planned(&engine), [(cause, root.as_path())], "{case}");
            assert_eq!(queued_since(&engine, cause), since, "{case}");
            assert!(engine.plans[0].0 >= failed + SWEEP_SPACING, "{case}");
            if cause == SweepCause::Lost {
                let (_, suspects) = engine.plans[0].1.take_suspects().unwrap();
                assert_eq!(suspects, [root.join("gone")], "{case}");
            }
        }
    }
}

#[tokio::test]
async fn a_stopped_recovery_sweep_that_fails_keeps_its_suspects() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let (mut engine, fleet, connection) = engine_with_queued(SweepCause::Lost, &root).await;
    engine.start_sweep();
    unregister_all(&registry_of(&fleet, connection));
    engine.reconcile().await;
    finished(&mut engine.running).await.unwrap().unwrap();

    engine.finish_sweep(failure(true).await).await;

    assert_eq!(planned(&engine), []);
    assert_eq!(engine.lapse_deletions[&connection], [root.join("gone")]);
}
