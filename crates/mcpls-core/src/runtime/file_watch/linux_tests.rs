//! Linux-only file watching scenarios on the real inotify source.
//!
//! Every wait polls for its expected state up to [`DEADLINE`]; none sleeps a
//! fixed time, so a slow machine only makes a test slower.

use std::os::unix::fs::PermissionsExt;

use lsp_types::FileChangeType;
use serde_json::json;
use tempfile::TempDir;

use super::*;

const DEADLINE: Duration = Duration::from_secs(20);

type Events = mpsc::UnboundedReceiver<Vec<FileEvent>>;

fn native_setup(
    fleet: &Arc<FakeFleet>,
    signal: &WatchSignal,
    root: &Path,
    active: &Arc<AtomicBool>,
) -> Setup {
    Setup {
        fleet: Arc::<FakeFleet>::clone(fleet),
        signal: signal.clone(),
        source: Arc::new(|sink| {
            let source = NotifySource::start(sink).ok()?;
            Some(Box::new(source) as Box<dyn EventSource>)
        }),
        roots: vec![root.to_path_buf()],
        mode: WatchMode::of_platform(),
        backstop: None,
        active: Arc::clone(active),
    }
}

/// A running watcher on a temporary root, with one registered connection.
struct Live {
    _dir: TempDir,
    root: PathBuf,
    signal: WatchSignal,
    active: Arc<AtomicBool>,
    registry: Arc<WatchRegistry>,
    events: Events,
    handle: FileWatchHandle,
    _requests: mpsc::Sender<FlushRequest>,
}

impl Live {
    /// Starts watching a root `prepare` filled, and registers at once.
    fn spawn(prepare: impl FnOnce(&Path)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        prepare(&root);
        let fleet = Arc::new(FakeFleet::default());
        let signal = WatchSignal::default();
        let active = Arc::<AtomicBool>::default();
        let (requests, received) = mpsc::channel(FLUSH_QUEUE);
        let setup = native_setup(&fleet, &signal, &root, &active);
        let handle = spawn_engine(setup, received, CancellationToken::new());
        let (connection, events) = registered(&fleet, &root, Takes::All);
        let registry = registry_of(&fleet, connection);
        signal.raise();
        Self {
            _dir: dir,
            root,
            signal,
            active,
            registry,
            events,
            handle,
            _requests: requests,
        }
    }

    /// Like [`Live::spawn`], once events flow past the first sweeps.
    async fn start(prepare: impl FnOnce(&Path)) -> Self {
        let mut live = Self::spawn(prepare);
        until_watching(&live.root, &mut live.events).await;
        live
    }

    async fn stop(self) {
        stop_file_watch(self.handle).await;
    }

    /// Waits until the engine watches (or no longer does).
    async fn until_active(&self, wanted: bool) {
        let reached = async {
            while self.active.load(Ordering::Acquire) != wanted {
                tokio::task::yield_now().await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        assert!(
            timeout(DEADLINE, reached).await.is_ok(),
            "the engine never became {}",
            if wanted { "active" } else { "idle" }
        );
    }
}

fn unregister(registry: &WatchRegistry, id: &str) {
    registry
        .unregister(Some(&json!({"unregisterations": [
            {"id": id, "method": "workspace/didChangeWatchedFiles"},
        ]})))
        .unwrap();
}

fn register(registry: &WatchRegistry, id: &str) {
    registry
        .register(Some(&json!({"registrations": [{
            "id": id,
            "method": "workspace/didChangeWatchedFiles",
            "registerOptions": {"watchers": [{"globPattern": "**/*"}]},
        }]})))
        .unwrap();
}

/// Waits for an event of `kind` for the path ending in `suffix`.
async fn expect(events: &mut Events, suffix: &str, kind: FileChangeType) {
    expect_all(events, &[(suffix, kind)]).await;
}

/// Waits until every wanted event arrived, in any order or batching.
async fn expect_all(events: &mut Events, wanted: &[(&str, FileChangeType)]) {
    let mut missing: Vec<(&str, FileChangeType)> = wanted.to_vec();
    let found = async {
        while !missing.is_empty() {
            let Some(batch) = events.recv().await else {
                return;
            };
            missing.retain(|(suffix, kind)| {
                !batch
                    .iter()
                    .any(|event| event.uri.as_ref().ends_with(suffix) && event.kind == *kind)
            });
        }
    };
    let finished = timeout(DEADLINE, found).await;
    assert!(
        finished.is_ok() && missing.is_empty(),
        "events never reported: {missing:?}"
    );
}

/// Writes `{stem}{n}` files into `dir`, one per round, until a notification
/// reports one: the directory is watched once that happens.
async fn write_until_reported(events: &mut Events, dir: &Path, stem: &str) {
    let marker = format!("/{stem}");
    let probed = async {
        for index in 0_usize.. {
            std::fs::write(dir.join(format!("{stem}{index}")), "x").unwrap();
            if let Ok(Some(batch)) = timeout(Duration::from_millis(250), events.recv()).await
                && batch
                    .iter()
                    .any(|event| event.uri.as_ref().contains(&marker))
            {
                return;
            }
        }
    };
    assert!(
        timeout(DEADLINE, probed).await.is_ok(),
        "nothing written into {} was ever reported",
        dir.display()
    );
}

#[tokio::test]
async fn files_are_reported_as_created_changed_deleted_and_renamed() {
    let mut live = Live::start(|_| {}).await;
    let (a, b, c) = (
        live.root.join("a.fk"),
        live.root.join("b.fk"),
        live.root.join("c.fk"),
    );

    std::fs::write(&a, "x").unwrap();
    expect(&mut live.events, "/a.fk", FileChangeType::Created).await;
    std::fs::write(&a, "a longer text").unwrap();
    expect(&mut live.events, "/a.fk", FileChangeType::Changed).await;
    std::fs::remove_file(&a).unwrap();
    expect(&mut live.events, "/a.fk", FileChangeType::Deleted).await;

    std::fs::write(&b, "x").unwrap();
    expect(&mut live.events, "/b.fk", FileChangeType::Created).await;
    std::fs::rename(&b, &c).unwrap();
    expect_all(
        &mut live.events,
        &[
            ("/b.fk", FileChangeType::Deleted),
            ("/c.fk", FileChangeType::Created),
        ],
    )
    .await;
    live.stop().await;
}

#[tokio::test]
async fn a_directory_moved_in_is_listed_and_then_watched() {
    let mut live = Live::start(|_| {}).await;
    let staging = tempfile::tempdir_in(live.root.parent().unwrap()).unwrap();
    std::fs::create_dir_all(staging.path().join("pkg/inner")).unwrap();
    std::fs::write(staging.path().join("pkg/inner/x.fk"), "x").unwrap();

    std::fs::rename(staging.path().join("pkg"), live.root.join("pkg")).unwrap();

    expect(&mut live.events, "/pkg/inner/x.fk", FileChangeType::Created).await;
    write_until_reported(&mut live.events, &live.root.join("pkg/inner"), "later").await;
    live.stop().await;
}

#[tokio::test]
async fn a_deep_chain_created_at_once_is_listed_and_watched_to_its_end() {
    let mut live = Live::start(|_| {}).await;
    let mut deepest = live.root.clone();
    for level in 0..40 {
        deepest.push(format!("d{level}"));
    }

    std::fs::create_dir_all(&deepest).unwrap();
    std::fs::write(deepest.join("early.fk"), "x").unwrap();

    expect(&mut live.events, "/early.fk", FileChangeType::Created).await;
    write_until_reported(&mut live.events, &deepest, "late").await;
    live.stop().await;
}

/// A directory that cannot be listed, or `None` where the platform (or root)
/// lets it be read anyway.
fn locked_directory(root: &Path) -> Option<PathBuf> {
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

fn unlock(locked: &Path) {
    std::fs::set_permissions(locked, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// #1088 and #1092: a subtree that cannot be read keeps its root partial and
/// hides nothing else; once readable, a later sweep reports what it holds.
#[tokio::test]
async fn an_unreadable_subtree_leaves_the_root_to_sweeps_until_it_can_be_read() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    std::fs::create_dir(root.join("open")).unwrap();
    std::fs::write(root.join("open/found.fk"), "x").unwrap();
    let Some(locked) = locked_directory(&root) else {
        return;
    };
    let fleet = Arc::new(FakeFleet::default());
    let (_, mut events) = registered(&fleet, &root, Takes::All);
    let signal = WatchSignal::default();
    let mut engine = Engine::new(native_setup(&fleet, &signal, &root, &Arc::default()));

    engine.reconcile().await;
    while engine.is_enumerating() {
        let batch = next_batch(engine.watching.batches()).await;
        engine.watch_batch(batch).await;
    }
    assert!(engine.partial_roots().contains(&root), "root not partial");

    run_next_sweep(&mut engine).await;
    expect(&mut events, "/open/found.fk", FileChangeType::Created).await;
    unlock(&locked);
    run_next_sweep(&mut engine).await;
    expect(&mut events, "/locked/a.py", FileChangeType::Created).await;
    engine.stop_watching().await;
}

/// Stopping, restarting and registering again while the registration sweeps
/// are still due leaves the server told of what existed, and events flowing.
#[tokio::test]
async fn watching_stopped_and_restarted_before_the_first_sweeps_still_converges() {
    let mut live = Live::spawn(|root| {
        for dir in 0..10 {
            let dir = root.join(format!("pkg{dir}"));
            std::fs::create_dir(&dir).unwrap();
            for file in 0..50 {
                std::fs::write(dir.join(format!("f{file}.fk")), "x").unwrap();
            }
        }
        std::fs::write(root.join("sentinel.fk"), "x").unwrap();
    });
    live.until_active(true).await;

    let ids = ["all", "r1", "r2", "r3"];
    for pair in ids.windows(2) {
        unregister(&live.registry, pair[0]);
        live.signal.raise();
        live.until_active(false).await;
        register(&live.registry, pair[1]);
        live.signal.raise();
        live.until_active(true).await;
    }

    expect(&mut live.events, "/sentinel.fk", FileChangeType::Created).await;
    write_until_reported(&mut live.events, &live.root, "after").await;
    live.stop().await;
}
