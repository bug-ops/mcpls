//! Cases found in review of the #1078 batch: tracked flush acknowledgements,
//! unreadable subtrees met by the directory walk, and the pre-spawn baseline
//! outliving the walk's catch-up sweep.

use std::assert_matches;

use super::*;

/// A flush acknowledgement is one of the engine's tasks, so shutting down
/// aborts it with the deliveries instead of leaving it detached.
#[tokio::test(start_paused = true)]
async fn shutting_down_ends_a_flush_acknowledgement_still_waiting() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let (mut engine, fleet) = driven_engine(&root);
    let (wedged, _unread) = registered(&fleet, &root, Takes::Nothing);
    let changes = Arc::new(vec![Change {
        path: root.join("a"),
        kind: ChangeKind::Created,
    }]);
    engine.dispatch(&changes, None, &Redo::Since(SystemTime::now()));
    let (done, acknowledged) = oneshot::channel();
    engine.acknowledge(FlushRequest {
        targets: vec![wedged],
        deadline: Instant::now() + Duration::from_hours(1),
        done,
    });

    engine.shutdown().await;

    assert!(acknowledged.await.is_err(), "the task outlived the engine");
}

#[tokio::test]
async fn a_walk_that_could_not_read_part_of_a_root_leaves_it_partial() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let (mut engine, _fleet) = driven_engine(&root);

    engine
        .watch_batch(Some(Enumerated::Unreadable(root.clone())))
        .await;

    assert!(engine.partial_roots().contains(&root));
}

#[cfg(unix)]
#[test]
fn the_walk_reports_a_subtree_it_could_not_read_before_finishing() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let locked = root.join("locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    // Root reads it anyway.
    let readable = std::fs::read_dir(&locked).is_ok();
    let (batches, mut received) = mpsc::channel(8);

    enumerate(&root, &batches, &Arc::default());
    drop(batches);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut ends = Vec::new();
    while let Ok(sent) = received.try_recv() {
        match sent {
            Enumerated::Directories(_) => {}
            Enumerated::Unreadable(_) => ends.push("unreadable"),
            Enumerated::Finished(_) => ends.push("finished"),
        }
    }
    let expected: &[&str] = if readable {
        &["finished"]
    } else {
        &["unreadable", "finished"]
    };
    assert_eq!(ends, expected);
}

/// #1049 with per-directory watches: the walk finishes after the first sweep,
/// and its catch-up sweep still skips what the baseline recorded.
#[cfg(unix)]
#[tokio::test]
async fn the_baseline_outlives_the_catch_up_sweep_of_the_walk() {
    use crate::runtime::file_watch::baseline;

    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let kept = root.join("kept");
    std::fs::write(&kept, "kept").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&kept)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(1) + Duration::from_nanos(123_456))
        .unwrap();
    let roots = WorkspaceRoots::for_test(vec![root.clone()], Vec::new());
    let recorded = baseline::probe(&roots).expect("a small tree is within the bounds");
    let (mut engine, fleet) = driven_engine(&root);
    let (sent, mut received) = mpsc::unbounded_channel();
    let connected = Connected {
        connection: FakeConnection {
            id: ConnectionId::next(),
            registry: Arc::new(
                WatchRegistry::new(roots, WatchSignal::default()).with_baseline(recorded),
            ),
            link: Arc::new(FakeLink {
                takes: StdMutex::new(Takes::All),
                sent,
            }),
        },
        received: mpsc::unbounded_channel().1,
    };
    connected.register();
    lock_std(&fleet.connections).push(connected.connection.clone());
    let registry = Arc::clone(&connected.connection.registry);
    let (_batches, walk) = mpsc::channel(1);
    engine.install_enumeration(walk);

    engine.reconcile().await;
    run_next_sweep(&mut engine).await;
    assert!(
        registry.baseline().is_some(),
        "dropped before the walk ended"
    );
    engine
        .watch_batch(Some(Enumerated::Finished(root.clone())))
        .await;
    run_next_sweep(&mut engine).await;

    let told = timeout(Duration::from_millis(500), received.recv()).await;
    assert!(told.is_err(), "an unchanged file was sent: {told:?}");
    assert!(registry.baseline().is_none(), "kept past the catch-up");
}

#[cfg(unix)]
fn partial_since(engine: &Engine) -> SystemTime {
    engine
        .plans
        .iter()
        .find(|(_, plan)| plan.cause() == SweepCause::Partial)
        .map(|(_, plan)| plan.since())
        .expect("a partial sweep")
}

#[cfg(unix)]
async fn lose_and_recover(engine: &mut Engine, connection: ConnectionId) {
    engine.record_loss(&Loss {
        connection,
        redo: Redo::Since(SystemTime::now()),
        deleted: Vec::new(),
    });
    assert_matches!(engine.couriers[&connection].delivery, Delivery::Lost { .. });
    run_next_sweep(engine).await;
    assert_eq!(engine.couriers[&connection].delivery, Delivery::Ok);
}

/// A directory that stays unreadable holds nothing back once known: losses
/// settle, the partial sweeps move on and the connection is covered. What was
/// written into it meanwhile is delivered once it can be read.
#[cfg(unix)]
#[tokio::test]
async fn a_known_unreadable_directory_freezes_nothing_and_loses_nothing() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let locked = root.join("locked");
    std::fs::create_dir(&locked).unwrap();
    let set_mode = |mode| {
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    set_mode(0o311);
    if std::fs::read_dir(&locked).is_ok() {
        set_mode(0o755);
        return;
    }
    let (mut engine, fleet) = driven_engine(&root);
    let (connection, mut received) = registered(&fleet, &root, Takes::All);

    engine.reconcile().await;
    run_next_sweep(&mut engine).await;
    let key = (connection, root.clone());
    assert_eq!(engine.coverage[&key], RootCoverage::First);
    let first_since = partial_since(&engine);
    std::fs::write(locked.join("b.go"), "x").unwrap();
    tokio::time::sleep(MARK_SLACK + Duration::from_millis(200)).await;

    run_next_sweep(&mut engine).await;
    assert_eq!(engine.coverage[&key], RootCoverage::Covered { owed: None });
    assert!(partial_since(&engine) > first_since, "the look-back froze");
    lose_and_recover(&mut engine, connection).await;
    lose_and_recover(&mut engine, connection).await;
    assert!(engine.partial_roots().contains(&root));

    set_mode(0o755);
    while let Ok(Some(_)) = timeout(Duration::from_millis(200), received.recv()).await {}
    run_next_sweep(&mut engine).await;
    run_next_sweep(&mut engine).await;

    let events = timeout(Duration::from_secs(5), received.recv())
        .await
        .expect("told in time")
        .expect("a notification");
    assert!(
        events
            .iter()
            .any(|event| event.uri.as_ref().ends_with("/locked/b.go")),
        "{events:?}"
    );
}

#[test]
fn past_the_cap_of_unreadable_directories_every_gap_counts_again() {
    let root = Path::new("/ws");
    let since = SystemTime::UNIX_EPOCH;
    let gaps = |count: usize| Gaps {
        dirs: (0..count).map(|dir| root.join(dir.to_string())).collect(),
        unplaced: false,
    };
    let mut partial = Partial::default();

    assert!(!partial.note(root, root, &gaps(2), since).only_known);
    assert!(partial.note(root, root, &gaps(2), since).only_known);
    assert!(
        !partial
            .note(root, root, &gaps(MAX_GAP_DIRS + 1), since)
            .only_known
    );
    assert!(!partial.note(root, root, &gaps(2), since).only_known);
}
