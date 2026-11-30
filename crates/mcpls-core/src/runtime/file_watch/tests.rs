//! The engine against a fake event source and fake connections, in paused
//! time.

use std::collections::HashSet;
use std::sync::Mutex as StdMutex;

use lsp_types::FileChangeType;
use serde_json::json;
use tempfile::TempDir;

use super::*;
use crate::bridge::WorkspaceRoots;
use crate::util::lock_std;

/// How the fake connection takes a notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Takes {
    All,
    FailsOnce,
    FailsTwice,
    Nothing,
}

struct FakeLink {
    takes: StdMutex<Takes>,
    sent: mpsc::UnboundedSender<Vec<FileEvent>>,
}

impl Link for FakeLink {
    fn timeout(&self) -> Duration {
        Duration::from_mins(1)
    }

    fn resync<'a>(&'a self, _paths: &'a [&'a Path]) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    fn notify(&self, events: Vec<FileEvent>) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let takes = {
                let mut takes = lock_std(&self.takes);
                let current = *takes;
                match current {
                    Takes::FailsOnce => *takes = Takes::All,
                    Takes::FailsTwice => *takes = Takes::FailsOnce,
                    Takes::All | Takes::Nothing => {}
                }
                current
            };
            match takes {
                Takes::All => {
                    self.sent.send(events).ok();
                    Ok(())
                }
                Takes::FailsOnce | Takes::FailsTwice => Err(crate::Error::ServerTerminated),
                Takes::Nothing => std::future::pending().await,
            }
        })
    }
}

#[derive(Clone)]
struct FakeConnection {
    id: ConnectionId,
    registry: Arc<WatchRegistry>,
    link: Arc<FakeLink>,
}

#[derive(Default)]
struct FakeFleet {
    connections: StdMutex<Vec<FakeConnection>>,
}

impl Fleet for FakeFleet {
    fn targets(&self) -> Vec<Target> {
        lock_std(&self.connections)
            .iter()
            .map(|connection| Target {
                id: connection.id,
                registry: Arc::clone(&connection.registry),
                link: Arc::<FakeLink>::clone(&connection.link),
            })
            .collect()
    }

    fn forget_deleted<'a>(&'a self, _paths: &'a [PathBuf]) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }
}

/// What the fake source was asked and whether it still runs.
#[derive(Default)]
struct SourceLog {
    sink: Option<EventSink>,
    ops: Vec<WatchOp>,
    running: usize,
}

struct FakeSource(Arc<StdMutex<SourceLog>>);

impl EventSource for FakeSource {
    fn update(&mut self, ops: Vec<WatchOp>) -> std::result::Result<(), WatchError> {
        lock_std(&self.0).ops.extend(ops);
        Ok(())
    }
}

impl Drop for FakeSource {
    fn drop(&mut self) {
        let mut log = lock_std(&self.0);
        log.running = log.running.saturating_sub(1);
    }
}

struct Harness {
    _dir: TempDir,
    root: PathBuf,
    fleet: Arc<FakeFleet>,
    signal: WatchSignal,
    source: Arc<StdMutex<SourceLog>>,
    flush: FileWatchFlush,
    handle: Option<FileWatchHandle>,
}

struct Connected {
    connection: FakeConnection,
    received: mpsc::UnboundedReceiver<Vec<FileEvent>>,
}

impl Harness {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let fleet = Arc::new(FakeFleet::default());
        let signal = WatchSignal::default();
        let source = Arc::<StdMutex<SourceLog>>::default();
        let active = Arc::<AtomicBool>::default();
        let (requests, received) = mpsc::channel(FLUSH_QUEUE);
        let factory = Arc::clone(&source);
        let setup = Setup {
            fleet: Arc::<FakeFleet>::clone(&fleet),
            signal: signal.clone(),
            source: Arc::new(move |sink| {
                let mut log = lock_std(&factory);
                log.sink = Some(sink);
                log.running += 1;
                drop(log);
                Some(Box::new(FakeSource(Arc::clone(&factory))) as Box<dyn EventSource>)
            }),
            roots: vec![root.clone()],
            per_directory: false,
            active: Arc::clone(&active),
        };
        let handle = spawn_engine(setup, received, CancellationToken::new());
        Self {
            _dir: dir,
            root,
            fleet,
            signal,
            source,
            flush: FileWatchFlush { requests, active },
            handle: Some(handle),
        }
    }

    /// A connection that is running but registered nothing.
    fn connect(&self, takes: Takes) -> Connected {
        let (sent, received) = mpsc::unbounded_channel();
        let connection = FakeConnection {
            id: ConnectionId::next(),
            registry: Arc::new(WatchRegistry::new(
                WorkspaceRoots::for_test(vec![self.root.clone()], Vec::new()),
                self.signal.clone(),
            )),
            link: Arc::new(FakeLink {
                takes: StdMutex::new(takes),
                sent,
            }),
        };
        lock_std(&self.fleet.connections).push(connection.clone());
        Connected {
            connection,
            received,
        }
    }

    /// A connection watching everything, with the first sweep done.
    async fn watching(&self, takes: Takes) -> Connected {
        let connected = self.connect(takes);
        connected.register();
        tokio::time::sleep(REGISTERED_DELAY * 2).await;
        connected
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn write(&self, name: &str) -> PathBuf {
        let path = self.path(name);
        std::fs::write(&path, name).unwrap();
        path
    }

    fn event(&self, name: &str, hint: source::EventHint) {
        let sink = lock_std(&self.source).sink.clone().expect("watching");
        sink.path(self.path(name), hint);
    }

    fn rescan(&self) {
        let sink = lock_std(&self.source).sink.clone().expect("watching");
        sink.rescan(None);
    }

    async fn flush(&self, connection: &Connected) {
        let deadline = Instant::now() + Duration::from_secs(5);
        self.flush
            .flush(&[connection.connection.id], deadline)
            .await;
    }

    async fn stop(&mut self) {
        stop_file_watch(self.handle.take().expect("running")).await;
    }
}

impl Connected {
    fn register(&self) {
        self.connection
            .registry
            .register(Some(&json!({"registrations": [{
                "id": "all",
                "method": "workspace/didChangeWatchedFiles",
                "registerOptions": {"watchers": [{"globPattern": "**/*"}]},
            }]})))
            .unwrap();
    }

    /// The next notification as `(file name, kind)`.
    async fn next(&mut self) -> Vec<(String, FileChangeType)> {
        let events = timeout(Duration::from_mins(10), self.received.recv())
            .await
            .expect("a notification")
            .expect("the link is alive");
        let mut changes: Vec<_> = events
            .iter()
            .map(|event| {
                let name = event.uri.as_ref().rsplit('/').next().unwrap_or_default();
                (name.to_owned(), event.kind)
            })
            .collect();
        changes.sort_by(|a, b| a.0.cmp(&b.0));
        changes
    }

    fn nothing_yet(&mut self) -> bool {
        self.received.try_recv().is_err()
    }
}

fn named(name: &str, kind: FileChangeType) -> (String, FileChangeType) {
    (name.to_owned(), kind)
}

#[tokio::test(start_paused = true)]
async fn nothing_is_watched_without_a_registration() {
    let mut harness = Harness::new();
    let connected = harness.connect(Takes::All);
    harness.signal.raise();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(lock_std(&harness.source).sink.is_none());

    connected.register();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        lock_std(&harness.source).ops,
        [WatchOp::Recursive(harness.root.clone())]
    );

    connected
        .connection
        .registry
        .unregister(Some(&json!({"unregisterations": [
            {"id": "all", "method": "workspace/didChangeWatchedFiles"},
        ]})))
        .unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(lock_std(&harness.source).running, 0);
    harness.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_file_created_and_deleted_between_flushes_is_not_reported() {
    let mut harness = Harness::new();
    let mut connected = harness.watching(Takes::All).await;

    harness.event("brief", source::EventHint::CREATE);
    harness.event("brief", source::EventHint::REMOVE);
    harness.write("kept");
    harness.event("kept", source::EventHint::CREATE);
    harness.flush(&connected).await;

    assert_eq!(
        connected.next().await,
        [named("kept", FileChangeType::Created)]
    );
    assert!(connected.nothing_yet());
    harness.stop().await;
    assert_eq!(lock_std(&harness.source).running, 0);
}

#[tokio::test(start_paused = true)]
async fn lost_events_are_swept_and_known_deletions_recovered() {
    let mut harness = Harness::new();
    let mut connected = harness.watching(Takes::All).await;
    harness.write("known");
    harness.event("known", source::EventHint::CREATE);
    harness.flush(&connected).await;
    connected.next().await;

    std::fs::remove_file(harness.path("known")).unwrap();
    harness.write("unheard");
    harness.rescan();

    let changes = connected.next().await;
    assert_eq!(changes.len(), 2, "{changes:?}");
    assert_eq!(changes[0], named("known", FileChangeType::Deleted));
    assert_eq!(changes[1].0, "unheard");
    harness.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_delivery_is_made_up_by_a_sweep() {
    let mut harness = Harness::new();
    let mut connected = harness.watching(Takes::FailsOnce).await;

    harness.write("missed");
    harness.event("missed", source::EventHint::CREATE);
    harness.flush(&connected).await;
    assert!(connected.nothing_yet());

    let changes = connected.next().await;
    assert_eq!(changes.len(), 1, "{changes:?}");
    assert_eq!(changes[0].0, "missed");
    harness.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_connection_that_does_not_read_delays_no_other() {
    let mut harness = Harness::new();
    let _wedged = harness.watching(Takes::Nothing).await;
    let mut connected = harness.watching(Takes::All).await;
    harness.write("a");
    harness.event("a", source::EventHint::CREATE);
    let started = Instant::now();

    harness.flush(&connected).await;

    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(connected.next().await[0].0, "a");
    harness.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_replacement_connection_hears_nothing_before_it_registers() {
    let mut harness = Harness::new();
    let old = harness.watching(Takes::All).await;
    let mut replacement = harness.connect(Takes::All);
    old.connection.registry.close();
    lock_std(&harness.fleet.connections).retain(|c| c.id != old.connection.id);
    harness.signal.raise();
    tokio::time::sleep(Duration::from_secs(5)).await;

    harness.write("a");

    assert!(replacement.nothing_yet());
    assert_eq!(lock_std(&harness.source).running, 0);
    harness.stop().await;
}

#[tokio::test(start_paused = true)]
async fn many_changes_are_sent_in_bounded_notifications() {
    let mut harness = Harness::new();
    let mut connected = harness.watching(Takes::All).await;
    for index in 0..CHUNK + 5 {
        let name = format!("f{index:05}");
        harness.write(&name);
        harness.event(&name, source::EventHint::CREATE);
    }

    let mut sizes = Vec::new();
    while sizes.iter().sum::<usize>() < CHUNK + 5 {
        sizes.push(connected.next().await.len());
    }

    assert!(sizes.iter().all(|size| *size <= CHUNK), "{sizes:?}");
    harness.stop().await;
}

#[test]
fn directory_watches_leave_skipped_and_package_contents_out() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for sub in [
        "src/deep",
        ".git/objects",
        "target/debug",
        "node_modules/pkg/lib",
    ] {
        std::fs::create_dir_all(root.join(sub)).unwrap();
    }
    let (batches, mut received) = mpsc::channel(4);

    enumerate(root, &batches);
    drop(batches);
    let mut watched = Vec::new();
    let mut finished = Vec::new();
    while let Ok(sent) = received.try_recv() {
        match sent {
            Enumerated::Directories(batch) => watched.extend(batch),
            Enumerated::Finished(root) => finished.push(root),
        }
    }
    watched.sort();
    assert_eq!(finished, [root.to_path_buf()]);

    let expected = ["", "node_modules", "src", "src/deep"].map(|sub| root.join(sub));
    assert_eq!(watched, expected);
}

/// An engine that already watches, driven by hand.
fn driven_engine(root: &Path) -> (Engine, Arc<FakeFleet>) {
    let fleet = Arc::new(FakeFleet::default());
    let source = Arc::<StdMutex<SourceLog>>::default();
    let setup = Setup {
        fleet: Arc::<FakeFleet>::clone(&fleet),
        signal: WatchSignal::default(),
        source: Arc::new({
            let source = Arc::clone(&source);
            move |_| Some(Box::new(FakeSource(Arc::clone(&source))) as Box<dyn EventSource>)
        }),
        roots: vec![root.to_path_buf()],
        per_directory: true,
        active: Arc::default(),
    };
    let mut engine = Engine::new(setup);
    engine.source = Some(Box::new(FakeSource(source)));
    (engine, fleet)
}

/// Adds a registered connection to `fleet`.
fn registered(
    fleet: &FakeFleet,
    root: &Path,
    takes: Takes,
) -> (ConnectionId, mpsc::UnboundedReceiver<Vec<FileEvent>>) {
    let (sent, received) = mpsc::unbounded_channel();
    let connection = FakeConnection {
        id: ConnectionId::next(),
        registry: Arc::new(WatchRegistry::new(
            WorkspaceRoots::for_test(vec![root.to_path_buf()], Vec::new()),
            WatchSignal::default(),
        )),
        link: Arc::new(FakeLink {
            takes: StdMutex::new(takes),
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

#[tokio::test(start_paused = true)]
async fn a_wedged_connection_is_lost_at_its_queue_bound_and_delays_no_flush() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let (mut engine, fleet) = driven_engine(&root);
    let (wedged, _unread) = registered(&fleet, &root, Takes::Nothing);
    let (good, mut received) = registered(&fleet, &root, Takes::All);
    let changes = Arc::new(vec![Change {
        path: root.join("a"),
        kind: FileChangeKind::Changed,
    }]);

    // One parcel is being sent, `COURIER_QUEUE` wait, the next finds no room.
    for _ in 0..COURIER_QUEUE + 2 {
        engine.dispatch(&changes, None, &Redo::Since(SystemTime::now()));
        received.recv().await.expect("the good connection");
    }

    assert!(matches!(
        engine.couriers[&wedged].delivery,
        Delivery::Lost { .. }
    ));
    assert_eq!(engine.couriers[&good].delivery, Delivery::Ok);
    assert!(
        engine
            .plans
            .iter()
            .any(|(_, plan)| { plan.cause == SweepCause::Lost && plan.only == Some(wedged) })
    );
    let started = Instant::now();
    let (done, flushed) = oneshot::channel();
    engine.acknowledge(FlushRequest {
        targets: vec![good],
        deadline: Instant::now() + Duration::from_secs(5),
        done,
    });
    flushed.await.unwrap();
    assert_eq!(started.elapsed(), Duration::ZERO);
}

/// The real enumeration of a root, watched per directory by a fake source
/// that raises no event for the new file.
#[tokio::test]
async fn a_file_created_during_enumeration_is_reported_after_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    std::fs::create_dir(root.join("sub")).unwrap();
    let (mut engine, fleet) = driven_engine(&root);
    let (connection, mut received) = registered(&fleet, &root, Takes::All);
    // The sweep of the registration already ran.
    engine.swept_registrations.insert(connection);
    engine.source = None;

    engine.start_watching().await;
    std::fs::write(root.join("sub/early"), "x").unwrap();
    while engine.enumeration.is_some() {
        let batch = next_batch(&mut engine.enumeration).await;
        engine.watch_batch(batch).await;
    }
    assert!(engine.watched.contains(&root.join("sub")));
    engine.start_sweep();
    let done = finished(&mut engine.running).await;
    engine.running = None;
    engine.finish_sweep(done).await;

    let events = received.recv().await.expect("a notification");
    assert!(
        events
            .iter()
            .any(|event| event.uri.as_ref().ends_with("/sub/early")),
        "{events:?}"
    );
}

/// The real source, watching as the platform does: a moved tree stays
/// watched under its new name. On Linux its watches are per directory and
/// follow inodes.
#[tokio::test]
async fn a_write_inside_a_moved_directory_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    std::fs::create_dir_all(root.join("old/sub")).unwrap();
    let fleet = Arc::new(FakeFleet::default());
    let signal = WatchSignal::default();
    let (requests, received) = mpsc::channel(FLUSH_QUEUE);
    let setup = Setup {
        fleet: Arc::<FakeFleet>::clone(&fleet),
        signal: signal.clone(),
        source: Arc::new(|sink| {
            let source = NotifySource::start(sink).ok()?;
            Some(Box::new(source) as Box<dyn EventSource>)
        }),
        roots: vec![root.clone()],
        per_directory: cfg!(target_os = "linux"),
        active: Arc::default(),
    };
    let handle = spawn_engine(setup, received, CancellationToken::new());
    let (_, mut events) = registered(&fleet, &root, Takes::All);
    signal.raise();
    // Past the sweep of the registration.
    tokio::time::sleep(REGISTERED_DELAY * 2).await;

    std::fs::write(root.join("old/sub/x.fk"), "x").unwrap();
    wait_for_uri(&mut events, "/old/sub/x.fk").await;
    std::fs::rename(root.join("old"), root.join("moved")).unwrap();
    wait_for_uri(&mut events, "/moved/sub/x.fk").await;
    std::fs::write(root.join("moved/sub/y.fk"), "y").unwrap();

    wait_for_uri(&mut events, "/moved/sub/y.fk").await;
    stop_file_watch(handle).await;
    drop(requests);
}

async fn wait_for_uri(events: &mut mpsc::UnboundedReceiver<Vec<FileEvent>>, suffix: &str) {
    let found = async {
        while let Some(batch) = events.recv().await {
            if batch
                .iter()
                .any(|event| event.uri.as_ref().ends_with(suffix))
            {
                return true;
            }
        }
        false
    };
    let found = timeout(Duration::from_secs(20), found).await;
    assert_eq!(found, Ok(true), "no event for {suffix}");
}

#[tokio::test(start_paused = true)]
async fn a_source_that_cannot_start_leaves_every_root_to_sweeps() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let (mut engine, fleet) = driven_engine(&root);
    engine.setup.source = Arc::new(|_| None);
    engine.source = None;
    registered(&fleet, &root, Takes::All);

    engine.reconcile().await;
    engine.reconcile().await;

    assert!(engine.partial.contains(&root));
    assert_eq!(
        engine
            .plans
            .iter()
            .filter(|(_, plan)| plan.cause == SweepCause::Partial)
            .count(),
        1
    );
}

#[tokio::test(start_paused = true)]
async fn a_sweep_of_an_unwatched_root_reports_a_known_file_that_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let (mut engine, fleet) = driven_engine(&root);
    engine.setup.source = Arc::new(|_| None);
    engine.source = None;
    let (_, mut received) = registered(&fleet, &root, Takes::All);
    engine.known.insert(root.join("gone"), SystemTime::now());

    engine.reconcile().await;
    // Only the Partial sweep: the registration's own does not look for deletions.
    engine
        .plans
        .retain(|(_, plan)| plan.cause == SweepCause::Partial);
    tokio::time::advance(PARTIAL_PERIOD).await;
    engine.start_sweep();
    let done = finished(&mut engine.running).await;
    engine.running = None;
    engine.finish_sweep(done).await;

    let events = received.recv().await.expect("a notification");
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].kind, FileChangeType::Deleted);
    assert!(events[0].uri.as_ref().ends_with("/gone"));
}

/// A directory `new` below `root` holding `files` files, the first with an
/// old modification time.
fn appeared_with_files(root: &Path, files: usize) -> PathBuf {
    let new = root.join("new");
    std::fs::create_dir(&new).unwrap();
    for index in 0..files {
        std::fs::write(new.join(index.to_string()), "").unwrap();
    }
    std::fs::File::options()
        .write(true)
        .open(new.join("0"))
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1))
        .unwrap();
    new
}

fn planned(engine: &Engine) -> Vec<(SweepCause, &Path)> {
    engine
        .plans
        .iter()
        .map(|(_, plan)| (plan.cause, plan.root.as_path()))
        .collect()
}

#[tokio::test(start_paused = true)]
async fn a_recursive_watch_sweeps_a_cut_directory_once_and_stays_whole() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let new = appeared_with_files(&root, MAX_SCANNED_FILES + 1);
    let (mut engine, fleet) = driven_engine(&root);
    engine.setup.per_directory = false;
    let (_, mut received) = registered(&fleet, &root, Takes::All);

    let changes = engine.scan_appeared(vec![new.clone()]).await;
    engine
        .report(changes, None, Redo::Since(SystemTime::now()))
        .await;
    assert_eq!(planned(&engine), [(SweepCause::Cut, new.as_path())]);
    engine.start_sweep();
    let done = finished(&mut engine.running).await;
    engine.running = None;
    engine.finish_sweep(done).await;

    let mut created = HashSet::new();
    while created.len() < MAX_SCANNED_FILES + 1 {
        for event in received.recv().await.expect("a notification") {
            assert_eq!(event.kind, FileChangeType::Created);
            assert!(created.insert(event.uri.as_ref().to_owned()), "twice");
        }
    }
    tokio::time::advance(PARTIAL_PERIOD).await;
    assert!(engine.partial.is_empty());
    assert_eq!(planned(&engine), []);
}

#[tokio::test]
async fn a_file_cut_alone_leaves_a_per_directory_root_whole() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let new = appeared_with_files(&root, MAX_SCANNED_FILES + 1);
    let (mut engine, _fleet) = driven_engine(&root);

    engine.scan_appeared(vec![new.clone()]).await;

    assert!(engine.partial.is_empty());
    assert_eq!(planned(&engine), [(SweepCause::Cut, new.as_path())]);
}

#[tokio::test]
async fn a_tree_of_directories_past_the_cap_leaves_a_per_directory_root_partial() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let new = root.join("new");
    std::fs::create_dir(&new).unwrap();
    for index in 0..MAX_SCANNED_DIRS + 3 {
        std::fs::create_dir(new.join(index.to_string())).unwrap();
    }
    let (mut engine, _fleet) = driven_engine(&root);

    let scanned = scan(&[(root.clone(), new.clone())]);
    assert_eq!(scanned.directories.len(), MAX_SCANNED_DIRS + 1);
    assert_eq!(scanned.truncated_dirs, std::slice::from_ref(&new));
    assert_eq!(scanned.truncated_files, Vec::<PathBuf>::new());
    assert_eq!(directories_below(&root, &new).len(), MAX_SCANNED_DIRS + 1);

    engine.scan_appeared(vec![new.clone()]).await;

    assert!(engine.partial.contains(&root));
    let plans = planned(&engine);
    assert!(
        plans.contains(&(SweepCause::Cut, new.as_path())),
        "{plans:?}"
    );
    assert!(
        plans.contains(&(SweepCause::Partial, root.as_path())),
        "{plans:?}"
    );
}

/// A nested directory is walked with the one holding it, so only the outer
/// one is cut.
#[tokio::test]
async fn nested_appeared_directories_are_listed_once() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let inner = root.join("outer/inner");
    std::fs::create_dir_all(&inner).unwrap();
    for index in 0..=MAX_SCANNED_FILES {
        std::fs::write(inner.join(index.to_string()), "").unwrap();
    }
    let outer = root.join("outer");
    let (mut engine, _fleet) = driven_engine(&root);

    engine.scan_appeared(vec![inner, outer.clone()]).await;

    assert_eq!(planned(&engine), [(SweepCause::Cut, outer.as_path())]);
}

#[test]
fn outermost_keeps_siblings_that_share_a_name_prefix() {
    let paths = ["/w/a-x", "/w/a/b/c", "/w/a", "/w/a/b", "/w/a", "/w/b/c"]
        .map(PathBuf::from)
        .to_vec();

    assert_eq!(
        outermost(paths),
        ["/w/a", "/w/a-x", "/w/b/c"].map(PathBuf::from)
    );
}

/// Runs the queued sweep that is due soonest to its end.
async fn run_next_sweep(engine: &mut Engine) {
    engine.start_sweep();
    let done = finished(&mut engine.running).await;
    engine.running = None;
    engine.finish_sweep(done).await;
}

/// A server that unregisters everything before registering again hears of
/// what changed in between, whether or not the engine saw the gap.
#[tokio::test]
async fn a_server_that_registers_again_is_told_what_it_missed() {
    for engine_sees_the_gap in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let (mut engine, fleet) = driven_engine(&root);
        engine.setup.per_directory = false;
        engine.source = None;
        let (connection, mut received) = registered(&fleet, &root, Takes::All);
        let registry = Arc::clone(&lock_std(&fleet.connections)[0].registry);
        engine.reconcile().await;
        engine.plans.clear();
        engine.known.insert(root.join("gone"), SystemTime::now());

        registry
            .unregister(Some(&json!({"unregisterations": [
                {"id": "all", "method": "workspace/didChangeWatchedFiles"},
            ]})))
            .unwrap();
        if engine_sees_the_gap {
            engine.reconcile().await;
        }
        std::fs::write(root.join("missed"), "x").unwrap();
        registry
            .register(Some(&json!({"registrations": [{
                "id": "again",
                "method": "workspace/didChangeWatchedFiles",
                "registerOptions": {"watchers": [{"globPattern": "**/*"}]},
            }]})))
            .unwrap();
        engine.reconcile().await;
        assert!(
            engine
                .plans
                .iter()
                .any(|(_, plan)| plan.only == Some(connection)),
            "no catch-up, engine saw the gap: {engine_sees_the_gap}"
        );
        run_next_sweep(&mut engine).await;

        let mut told: Vec<_> = received
            .recv()
            .await
            .expect("a notification")
            .iter()
            .map(|event| {
                let name = event.uri.as_ref().rsplit('/').next().unwrap_or_default();
                (name.to_owned(), event.kind == FileChangeType::Deleted)
            })
            .collect();
        told.sort();
        assert_eq!(
            told,
            [("gone".to_owned(), true), ("missed".to_owned(), false)]
        );
    }
}

/// A file in an unwatched part, changed while a sweep walked, is news to the
/// next one even though flushes moved the mark meanwhile.
#[tokio::test]
async fn the_next_partial_sweep_looks_back_to_where_the_last_one_began() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let (mut engine, _fleet) = driven_engine(&root);
    engine.mark_partial(&root);
    let before = SystemTime::now();

    engine.start_sweep();
    let done = finished(&mut engine.running).await;
    engine.running = None;
    engine.last_flush = before + Duration::from_hours(1);
    engine.finish_sweep(done).await;

    let (_, next) = engine
        .plans
        .iter()
        .find(|(_, plan)| plan.cause == SweepCause::Partial)
        .expect("the next sweep");
    assert!(next.since <= before, "{:?} > {before:?}", next.since);
}

#[cfg(unix)]
#[test]
fn an_appeared_directory_swapped_for_a_symlink_is_neither_listed_nor_watched() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret"), "x").unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let new = root.join("new");
    std::os::unix::fs::symlink(outside.path(), &new).unwrap();

    let scanned = scan(&[(root.clone(), new.clone())]);

    assert_eq!(scanned.files, []);
    assert_eq!(scanned.directories, Vec::<PathBuf>::new());
    assert_eq!(directories_below(&root, &new), Vec::<PathBuf>::new());
}

/// Waits for a failed delivery and lets the engine act on it.
async fn take_loss(engine: &mut Engine) {
    let loss = engine.lost.recv().await.expect("a failed delivery");
    engine.record_loss(&loss);
}

fn names(events: &[FileEvent]) -> Vec<&str> {
    events
        .iter()
        .map(|event| event.uri.as_ref().rsplit('/').next().unwrap_or_default())
        .collect()
}

/// The sweep that makes up for a failed sweep delivery looks back as far, not
/// merely to the last flush.
#[tokio::test]
async fn a_loss_survives_a_failed_sweep_delivery() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let (mut engine, fleet) = driven_engine(&root);
    let (_, mut received) = registered(&fleet, &root, Takes::FailsTwice);
    engine.reconcile().await;
    engine.plans.clear();
    std::fs::write(root.join("missed"), "x").unwrap();
    let since = SystemTime::now()
        .checked_sub(Duration::from_mins(1))
        .unwrap();
    let changes = Arc::new(vec![Change {
        path: root.join("missed"),
        kind: FileChangeKind::Changed,
    }]);
    engine.dispatch(&changes, None, &Redo::Since(since));
    take_loss(&mut engine).await;
    // Later flushes move the mark past the file.
    engine.last_flush = SystemTime::now() + Duration::from_hours(1);

    run_next_sweep(&mut engine).await;
    take_loss(&mut engine).await;
    run_next_sweep(&mut engine).await;

    assert_eq!(names(&received.recv().await.unwrap()), ["missed"]);
}

/// A lost listing of an appeared directory is listed again for that
/// connection, the files it already knows of included.
#[tokio::test]
async fn a_failed_cut_delivery_lists_that_directory_again() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let new = root.join("new");
    std::fs::create_dir(&new).unwrap();
    std::fs::write(new.join("a"), "x").unwrap();
    let (mut engine, fleet) = driven_engine(&root);
    let (connection, mut received) = registered(&fleet, &root, Takes::FailsOnce);
    engine.reconcile().await;
    engine.plans.clear();
    engine.plan_sweep(
        Instant::now(),
        SweepPlan {
            cause: SweepCause::Cut,
            root: new.clone(),
            only: None,
            since: SystemTime::UNIX_EPOCH,
            suspects: Vec::new(),
        },
    );

    run_next_sweep(&mut engine).await;
    take_loss(&mut engine).await;
    let planned: Vec<_> = engine
        .plans
        .iter()
        .map(|(_, plan)| (plan.cause, plan.root.clone(), plan.only))
        .collect();
    assert_eq!(planned, [(SweepCause::Cut, new, Some(connection))]);
    run_next_sweep(&mut engine).await;

    assert_eq!(names(&received.recv().await.unwrap()), ["a"]);
}

#[tokio::test]
async fn a_registration_sweep_that_never_ran_is_planned_again() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let (mut engine, fleet) = driven_engine(&root);
    engine.setup.per_directory = false;
    engine.source = None;
    let (connection, _received) = registered(&fleet, &root, Takes::All);
    let registry = Arc::clone(&lock_std(&fleet.connections)[0].registry);
    engine.reconcile().await;

    registry
        .unregister(Some(&json!({"unregisterations": [
            {"id": "all", "method": "workspace/didChangeWatchedFiles"},
        ]})))
        .unwrap();
    engine.reconcile().await;
    registry
        .register(Some(&json!({"registrations": [{
            "id": "again",
            "method": "workspace/didChangeWatchedFiles",
            "registerOptions": {"watchers": [{"globPattern": "**/*"}]},
        }]})))
        .unwrap();
    engine.reconcile().await;

    let started = registry.started();
    assert!(engine.plans.iter().any(|(_, plan)| {
        plan.cause == SweepCause::Registered
            && plan.only == Some(connection)
            && plan.since < started
    }));
}

#[test]
fn roots_inside_roots_are_watched_once() {
    let roots = ["/ws/a", "/ws", "/other"].map(PathBuf::from).to_vec();

    assert_eq!(outermost(roots), ["/other", "/ws"].map(PathBuf::from));
}
