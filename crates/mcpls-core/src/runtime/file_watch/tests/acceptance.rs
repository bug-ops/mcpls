//! Acceptance tests of the #1078 batch that compile against the current
//! engine API and fail for a behavioural reason.

use std::assert_matches;

use super::*;

fn quiet_engine(root: &Path) -> (Engine, Arc<FakeFleet>) {
    let (mut engine, fleet) = driven_engine(root);
    engine.setup.per_directory = false;
    engine.source = None;
    (engine, fleet)
}

async fn run_all_sweeps(engine: &mut Engine) {
    for _ in 0..8 {
        if engine.plans.is_empty() {
            break;
        }
        run_next_sweep(engine).await;
    }
}

async fn told(
    received: &mut mpsc::UnboundedReceiver<Vec<FileEvent>>,
) -> Vec<(String, FileChangeType)> {
    let mut all = Vec::new();
    while let Ok(Some(events)) = timeout(Duration::from_millis(500), received.recv()).await {
        all.extend(events.iter().map(|event| {
            let name = event.uri.as_ref().rsplit('/').next().unwrap_or_default();
            (name.to_owned(), event.kind)
        }));
    }
    all
}

fn deleted(root: &Path, name: &str) -> Change {
    Change {
        path: root.join(name),
        kind: ChangeKind::Deleted,
    }
}

/// #1074: a connection whose first sweep was stopped still hears of the
/// deletions made while another connection watched.
#[tokio::test]
async fn first_sweep_stopped_connection_hears_deletions_after_registering_again() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let (mut engine, fleet) = quiet_engine(&root);
    let (a, _unread) = registered(&fleet, &root, Takes::All);
    let (c, mut received) = registered(&fleet, &root, Takes::All);
    let (registry_a, registry_c) = (registry_of(&fleet, a), registry_of(&fleet, c));
    engine.reconcile().await;
    unregister_all(&registry_a);
    unregister_all(&registry_c);
    engine.reconcile().await;
    register_again(&registry_a);
    engine.reconcile().await;

    engine
        .report(
            vec![deleted(&root, "d.py")],
            None,
            Redo::Since(SystemTime::now()),
        )
        .await;
    register_again(&registry_c);
    engine.reconcile().await;
    run_all_sweeps(&mut engine).await;

    assert_eq!(
        told(&mut received).await,
        [named("d.py", FileChangeType::Deleted)]
    );
}

/// #1073: a deletion whose delivery failed is still told after every server
/// unregistered and one registered again.
#[tokio::test]
async fn failed_delivery_deletion_survives_unregistering_every_watcher() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let (mut engine, fleet) = quiet_engine(&root);
    let (connection, mut received) = registered(&fleet, &root, Takes::FailsOnce);
    let registry = registry_of(&fleet, connection);
    engine.reconcile().await;
    engine.plans.clear();
    engine.coverage.insert(
        (connection, root.clone()),
        RootCoverage::Covered { owed: None },
    );
    let since = SystemTime::now()
        .checked_sub(Duration::from_mins(1))
        .unwrap();
    engine.dispatch(
        &Arc::new(vec![deleted(&root, "d.py")]),
        None,
        &Redo::Since(since),
    );
    take_loss(&mut engine).await;

    unregister_all(&registry);
    engine.reconcile().await;
    register_again(&registry);
    engine.reconcile().await;
    run_all_sweeps(&mut engine).await;

    assert_eq!(
        told(&mut received).await,
        [named("d.py", FileChangeType::Deleted)]
    );
}

/// #1078: a channel that closes before every root reported `Finished` makes
/// the roots partial and plans their catch-up sweep.
#[tokio::test]
async fn enumeration_that_ends_early_marks_roots_partial_and_plans_catch_up() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let (mut engine, fleet) = driven_engine(&root);
    let (_connection, _received) = registered(&fleet, &root, Takes::All);
    let (batches, receiver) = mpsc::channel::<Enumerated>(1);
    drop(batches);
    engine.enumeration = Some(receiver);

    let batch = next_batch(&mut engine.enumeration).await;
    engine.watch_batch(batch).await;

    assert!(engine.enumeration.is_none());
    assert!(engine.partial.contains(&root), "root not partial");
    assert!(
        planned(&engine).contains(&(SweepCause::Registered, root.as_path())),
        "{:?}",
        planned(&engine)
    );
}

/// A source that refuses every watch of one directory.
struct RefusingSource {
    refused: PathBuf,
    asked: Arc<StdMutex<Vec<PathBuf>>>,
}

impl EventSource for RefusingSource {
    fn update(&mut self, ops: Vec<WatchOp>) -> std::result::Result<(), WatchError> {
        let mut asked = lock_std(&self.asked);
        let mut failed = false;
        for op in ops {
            if let WatchOp::NonRecursive(dir) = op {
                failed |= dir == self.refused;
                asked.push(dir);
            }
        }
        if failed {
            Err(WatchError::Failed)
        } else {
            Ok(())
        }
    }
}

/// #1092: a directory the source could not watch makes its root partial and
/// is asked for again by a later watch pass.
#[tokio::test]
async fn directory_the_source_could_not_watch_is_partial_and_retried() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let sub = root.join("sub");
    std::fs::create_dir(&sub).unwrap();
    let (mut engine, _fleet) = driven_engine(&root);
    let asked = Arc::<StdMutex<Vec<PathBuf>>>::default();
    engine.source = Some(Box::new(RefusingSource {
        refused: sub.clone(),
        asked: Arc::clone(&asked),
    }));

    engine
        .watch_directories(vec![root.clone(), sub.clone()])
        .await;
    assert!(engine.partial.contains(&root), "root not partial");
    assert!(
        !engine.watched.contains(&sub),
        "refused directory counted as watched"
    );
    assert!(engine.watched.contains(&root));

    lock_std(&asked).clear();
    engine
        .watch_directories(vec![root.clone(), sub.clone()])
        .await;
    assert_eq!(*lock_std(&asked), [sub]);
}

/// Creates `a/b` (with `early.go`) once `a` is watched, and `a/b/late.go`
/// once `a/b` is watched, as a fast `mkdir` chain would.
struct RacingSource {
    root: PathBuf,
}

impl EventSource for RacingSource {
    fn update(&mut self, ops: Vec<WatchOp>) -> std::result::Result<(), WatchError> {
        for op in ops {
            let WatchOp::NonRecursive(dir) = op else {
                continue;
            };
            if dir == self.root.join("a") {
                std::fs::create_dir_all(self.root.join("a/b")).unwrap();
                std::fs::write(self.root.join("a/b/early.go"), "").unwrap();
            } else if dir == self.root.join("a/b") {
                std::fs::write(self.root.join("a/b/late.go"), "").unwrap();
            }
        }
        Ok(())
    }
}

/// #1093: a file created in a directory between its discovery and its watch
/// is listed once the watch holds, with no event and no later sweep.
#[tokio::test]
async fn file_created_between_scan_and_watch_of_new_directory_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    std::fs::create_dir(root.join("a")).unwrap();
    let (mut engine, _fleet) = driven_engine(&root);
    engine.source = Some(Box::new(RacingSource { root: root.clone() }));

    let changes = engine.scan_appeared(vec![root.join("a")]).await;

    let mut found: Vec<_> = changes
        .iter()
        .filter_map(|change| change.path.file_name()?.to_str().map(str::to_owned))
        .collect();
    found.sort();
    assert_eq!(found, ["early.go", "late.go"]);
}

/// A directory that cannot be listed, or `None` where the platform (or root)
/// lets it be read anyway.
#[cfg(unix)]
fn locked_directory(root: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;

    let locked = root.join("locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::write(locked.join("a.py"), "").unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_dir(&locked).is_ok() {
        unlock(&locked);
        return None;
    }
    Some(locked)
}

#[cfg(unix)]
fn unlock(locked: &Path) {
    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(locked, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// #1088: a sweep that could not read a subtree does not report `Complete`.
#[cfg(unix)]
#[test]
fn sweep_over_unreadable_directory_is_not_complete() {
    let dir = tempfile::tempdir().unwrap();
    let Some(locked) = locked_directory(dir.path()) else {
        return;
    };
    let plan = SweepPlan::new(
        SweepCause::Lost,
        dir.path().to_path_buf(),
        Audience::All,
        SystemTime::UNIX_EPOCH,
    );

    let outcome = sweep(&plan, dir.path(), &BTreeMap::new(), &Arc::default());

    unlock(&locked);
    assert_ne!(outcome.coverage, SweepCoverage::Complete);
}

/// #1088: a loss is not settled by a sweep that could not read everything.
#[cfg(unix)]
#[tokio::test]
async fn loss_stays_standing_after_sweep_over_unreadable_directory() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let Some(locked) = locked_directory(&root) else {
        return;
    };
    let (mut engine, fleet) = quiet_engine(&root);
    let (connection, _received) = registered(&fleet, &root, Takes::All);
    engine.reconcile().await;
    engine.plans.clear();
    engine.coverage.insert(
        (connection, root.clone()),
        RootCoverage::Covered { owed: None },
    );
    engine.couriers.get_mut(&connection).unwrap().delivery = Delivery::Lost {
        since: SystemTime::UNIX_EPOCH,
    };
    engine.plan_sweep(
        Instant::now(),
        SweepPlan::new(
            SweepCause::Lost,
            root.clone(),
            Audience::One(connection),
            SystemTime::UNIX_EPOCH,
        ),
    );

    run_next_sweep(&mut engine).await;

    unlock(&locked);
    assert_matches!(engine.couriers[&connection].delivery, Delivery::Lost { .. });
}
