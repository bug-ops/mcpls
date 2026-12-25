//! Reports on-disk changes to the language servers that registered file
//! watchers (`workspace/didChangeWatchedFiles`).
//!
//! The roots are watched only while some running connection has a non-empty
//! registry. Events are filtered on the event thread, coalesced per path,
//! classified against what is on disk and handed to one delivery task per
//! connection, so a server that does not read delays no other. A request
//! first flushes the pending changes to its server. Losses, first
//! registrations and partially watched roots are covered by sweeps. On macOS,
//! where `FSEvents` can lose an event without saying so, a fully watched root
//! is also swept periodically.
//!
//! Not covered: network file systems report no remote changes, and a deletion
//! of a file never reported goes untold when events were lost.

mod aggregate;
mod baseline;
mod source;
mod sweep;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime};

use futures::future::BoxFuture;
use lsp_types::FileEvent;
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{Instant, sleep_until, timeout, timeout_at};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use self::aggregate::{
    Change, ChangeKind, Found, Gaps, KnownPaths, MAX_GAP_DIRS, MAX_SCANNED_DIRS, MAX_SCANNED_FILES,
    Pending, Reading, classify, is_real_directory, observe, walk,
};
use self::source::{
    EVENT_QUEUE_CAPACITY, EventQueue, EventSink, EventSource, NotifySource, RawEvent, WatchError,
    WatchOp, event_channel, is_package_dir,
};
use self::sweep::{
    MAX_SWEPT_ENTRIES, Recipient, SweepCause, SweepCoverage, SweepOutcome, SweepPlan, sweep,
};
use crate::bridge::{ChangeFlush, FileWatchWiring, Translator, try_path_to_uri};
use crate::config::ServerId;
use crate::error::{BackgroundTask, ErrorChain, Result};
use crate::lsp::watch_baseline::BaselineSetup;
use crate::lsp::watched_files::{FileChangeKind, WatchRegistry, WatchSignal};
use crate::lsp::{ConnectionId, LspClient};
use crate::util::{
    PanicMessage, RestartDelays, deadline_after, earlier_by, lock_std, on_blocking_pool, supervise,
};

/// Quiet time after the last event before pending changes are sent.
const QUIET: Duration = Duration::from_millis(100);

/// Longest a change waits, however busy the tree is.
const MAX_AGE: Duration = Duration::from_secs(1);

/// Most events in one notification.
const CHUNK: usize = 1000;

/// Parcels waiting for one connection; past it the connection is
/// [`Delivery::Lost`], so a server that does not read holds bounded memory.
const COURIER_QUEUE: usize = 8;

/// Flush requests waiting for the task.
const FLUSH_QUEUE: usize = 64;

/// Most times a listing of new directories is repeated after their watches.
const MAX_WATCH_ROUNDS: usize = 64;

/// Directories watched in one batch.
const WATCH_BATCH: usize = 1024;

/// Most directories watched one by one, per process.
const MAX_WATCHED_DIRS: usize = 65_536;

/// Delay of the sweep that follows a connection's first registration.
const REGISTERED_DELAY: Duration = Duration::from_secs(1);

/// How far before its own start a connection's first sweep looks.
const REGISTERED_SLACK: Duration = Duration::from_secs(2);

/// Margin for file system clocks coarser than the one marking a flush.
const MARK_SLACK: Duration = Duration::from_secs(1);

/// What a connection was told of a root, which decides how far back its next
/// sweep looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RootCoverage {
    /// Its first sweep of the root has not finished.
    First,
    /// Its first sweep was stopped; it runs again when the connection
    /// registers, and the deletions made meanwhile are kept for it.
    FirstOwed,
    /// Its first sweep finished. `owed` is the start of a sweep that was
    /// stopped before it finished: the next one looks back at least that far.
    Covered { owed: Option<SystemTime> },
}

/// How often a partially watched root is swept.
const PARTIAL_PERIOD: Duration = Duration::from_mins(2);

/// How often a fully watched root is swept on a platform whose watcher can
/// lose an event silently.
const BACKSTOP_PERIOD: Duration = Duration::from_mins(5);

/// Least time between two sweeps of one root after a loss.
const SWEEP_SPACING: Duration = Duration::from_secs(10);

/// A sweep's own duration, times this, also spaces the next one.
const SWEEP_SPACING_FACTOR: u32 = 20;

/// Least time before the next sweep of a root after one that took `took`.
fn spacing(took: Duration) -> Duration {
    SWEEP_SPACING.max(took.saturating_mul(SWEEP_SPACING_FACTOR))
}

/// Longest stopping the watch waits for the directory walk to end.
const ENUMERATION_JOIN: Duration = Duration::from_secs(2);

/// Longest shutdown waits for the deliveries in flight.
const DELIVERY_SHUTDOWN: Duration = Duration::from_secs(2);

/// Restart pacing of the supervised watcher task.
const RESTART: RestartDelays = RestartDelays {
    first: Duration::from_millis(500),
    max: Duration::from_mins(1),
};

/// The connections changes go to.
trait Fleet: Send + Sync + 'static {
    /// The running connections that were offered file watching.
    fn targets(&self) -> Vec<Target>;

    /// Closes the documents among `paths`, which are gone from disk.
    fn forget_deleted<'a>(&'a self, paths: &'a [PathBuf]) -> BoxFuture<'a, ()>;
}

/// One connection that may want changes.
struct Target {
    id: ConnectionId,
    registry: Arc<WatchRegistry>,
    link: Arc<dyn Link>,
}

/// How changes reach one connection.
trait Link: Send + Sync + 'static {
    /// Longest one notification may take to be queued.
    fn timeout(&self) -> Duration;

    /// Brings the open documents among `paths` up to date first.
    fn resync<'a>(&'a self, paths: &'a [&'a Path]) -> BoxFuture<'a, ()>;

    /// Sends one `workspace/didChangeWatchedFiles`.
    fn notify(&self, events: Vec<FileEvent>) -> BoxFuture<'_, Result<()>>;
}

struct TranslatorFleet(Arc<Translator>);

struct TranslatorLink {
    translator: Arc<Translator>,
    server: ServerId,
    client: LspClient,
}

impl Fleet for TranslatorFleet {
    fn targets(&self) -> Vec<Target> {
        self.0
            .watch_targets()
            .into_iter()
            .filter_map(|(server, client)| {
                let registry = Arc::clone(client.watch_registry()?);
                Some(Target {
                    id: client.connection_id(),
                    registry,
                    link: Arc::new(TranslatorLink {
                        translator: Arc::clone(&self.0),
                        server,
                        client,
                    }),
                })
            })
            .collect()
    }

    fn forget_deleted<'a>(&'a self, paths: &'a [PathBuf]) -> BoxFuture<'a, ()> {
        Box::pin(self.0.forget_deleted(paths))
    }
}

impl Link for TranslatorLink {
    fn timeout(&self) -> Duration {
        self.client.request_timeout()
    }

    fn resync<'a>(&'a self, paths: &'a [&'a Path]) -> BoxFuture<'a, ()> {
        Box::pin(
            self.translator
                .resync_changed(&self.server, &self.client, paths),
        )
    }

    fn notify(&self, events: Vec<FileEvent>) -> BoxFuture<'_, Result<()>> {
        Box::pin(self.client.notify_watched_files(events))
    }
}

/// A request to send what is pending to some connections.
#[derive(Debug)]
struct FlushRequest {
    targets: Vec<ConnectionId>,
    deadline: Instant,
    done: oneshot::Sender<()>,
}

/// The request path's handle on the watcher task.
#[derive(Debug)]
struct FileWatchFlush {
    requests: mpsc::Sender<FlushRequest>,
    /// Whether anything is being watched; nothing is pending otherwise.
    active: Arc<AtomicBool>,
}

impl ChangeFlush for FileWatchFlush {
    fn flush<'a>(&'a self, targets: &'a [ConnectionId], deadline: Instant) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if !self.active.load(Ordering::Acquire) {
                return;
            }
            let (done, sent) = oneshot::channel();
            let request = FlushRequest {
                targets: targets.to_vec(),
                deadline,
                done,
            };
            let flushed = async {
                if self.requests.send(request).await.is_ok() {
                    sent.await.ok();
                }
            };
            if timeout_at(deadline, flushed).await.is_err() {
                debug!("file changes were not flushed in time");
            }
        })
    }
}

/// Whether events were lost for one connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Delivery {
    Ok,
    /// Changes up to `since` are all it is known to have.
    Lost {
        since: SystemTime,
    },
}

/// How a delivery that fails is made up for.
#[derive(Debug, Clone)]
enum Redo {
    /// Sweep every root for what changed since.
    Since(SystemTime),
    /// List this directory that appeared again.
    Cut(PathBuf),
}

/// A notification that could not be delivered.
#[derive(Debug)]
struct Loss {
    connection: ConnectionId,
    redo: Redo,
    deleted: Vec<PathBuf>,
}

/// What a delivery task is asked to do.
enum Parcel {
    Changes {
        changes: Arc<Vec<Change>>,
        redo: Redo,
    },
    /// Everything queued before this was handled.
    Flushed(oneshot::Sender<()>),
}

struct Courier {
    parcels: mpsc::Sender<Parcel>,
    delivery: Delivery,
}

/// Sends the parcels of one connection in order, until its sender is gone.
async fn deliver(
    connection: ConnectionId,
    registry: Arc<WatchRegistry>,
    link: Arc<dyn Link>,
    mut parcels: mpsc::Receiver<Parcel>,
    losses: mpsc::UnboundedSender<Loss>,
) {
    while let Some(parcel) = parcels.recv().await {
        match parcel {
            Parcel::Changes { changes, redo } => {
                let snapshot = registry.snapshot();
                let batch = Arc::clone(&changes);
                let resolved = on_blocking_pool(BackgroundTask::FileWatch, move || {
                    batch
                        .iter()
                        .enumerate()
                        .filter_map(|(index, change)| {
                            let kind = change
                                .kind
                                .resolve(|kind| snapshot.matches(&change.path, kind))?;
                            Some((index, kind))
                        })
                        .collect::<Vec<_>>()
                })
                .await;
                // Only a runtime shutting down cancels the work.
                let Ok(resolved) = resolved else {
                    return;
                };
                let wanted: Vec<Wanted<'_>> = resolved
                    .into_iter()
                    .filter_map(|(index, kind)| {
                        Some(Wanted {
                            path: &changes.get(index)?.path,
                            kind,
                        })
                    })
                    .collect();
                if let Err(deleted) = send(link.as_ref(), &wanted).await {
                    let loss = Loss {
                        connection,
                        redo,
                        deleted,
                    };
                    if losses.send(loss).is_err() {
                        return;
                    }
                }
            }
            // The requester may have stopped waiting.
            Parcel::Flushed(done) => {
                let _ = done.send(());
            }
        }
    }
}

/// A change as one connection is told of it.
struct Wanted<'a> {
    path: &'a Path,
    kind: FileChangeKind,
}

/// Sends `changes` in chunks; on failure, returns the deletions not sent.
async fn send(link: &dyn Link, changes: &[Wanted<'_>]) -> std::result::Result<(), Vec<PathBuf>> {
    let present: Vec<&Path> = changes
        .iter()
        .filter(|change| change.kind != FileChangeKind::Deleted)
        .map(|change| change.path)
        .collect();
    link.resync(&present).await;
    for (index, chunk) in changes.chunks(CHUNK).enumerate() {
        let events = chunk
            .iter()
            .filter_map(|change| {
                try_path_to_uri(change.path).map(|uri| FileEvent::new(uri, change.kind.into()))
            })
            .collect();
        let sent = timeout(link.timeout(), link.notify(events)).await;
        if !matches!(sent, Ok(Ok(()))) {
            if let Ok(Err(error)) = sent {
                debug!(error = %ErrorChain(&error), "could not report file changes");
            }
            return Err(changes
                .iter()
                .skip(index.saturating_mul(CHUNK))
                .filter(|change| change.kind == FileChangeKind::Deleted)
                .map(|change| change.path.to_path_buf())
                .collect());
        }
    }
    Ok(())
}

/// The paths `changes` report as gone.
fn deleted_in(changes: &[Change]) -> Vec<PathBuf> {
    changes
        .iter()
        .filter(|change| change.kind == ChangeKind::Deleted)
        .map(|change| change.path.clone())
        .collect()
}

type SourceFactory = Arc<dyn Fn(EventSink) -> Option<Box<dyn EventSource>> + Send + Sync>;

/// What the engine is built from, kept across restarts of its task.
#[derive(Clone)]
struct Setup {
    fleet: Arc<dyn Fleet>,
    signal: WatchSignal,
    source: SourceFactory,
    roots: Vec<PathBuf>,
    mode: WatchMode,
    /// How often a fully watched root is swept; `None` never.
    backstop: Option<Duration>,
    active: Arc<AtomicBool>,
}

/// How the source watches the roots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchMode {
    /// One recursive watch per root.
    Recursive,
    /// One watch per directory, as inotify needs.
    PerDirectory {
        /// Most directories watched one by one.
        max_watched_dirs: usize,
    },
}

impl WatchMode {
    /// The mode the platform's native source needs.
    const fn of_platform() -> Self {
        if cfg!(target_os = "linux") {
            Self::PerDirectory {
                max_watched_dirs: MAX_WATCHED_DIRS,
            }
        } else {
            Self::Recursive
        }
    }
}

/// What the enumeration of the roots sends, per directory watch.
enum Enumerated {
    Directories(Vec<PathBuf>),
    /// Part of the root could not be read, so its directories have no watch.
    Unreadable(PathBuf),
    /// Every directory of the root was sent.
    Finished(PathBuf),
}

/// The walk that lists the directories of the roots to watch them one by one.
struct Enumeration {
    batches: mpsc::Receiver<Enumerated>,
    /// Ends the walk; one per walk, so a walk stuck in a system call cannot
    /// read a later one's.
    stop: Arc<AtomicBool>,
    walk: Option<JoinHandle<Result<()>>>,
    /// The roots that reported `Finished`.
    finished: BTreeSet<PathBuf>,
}

impl Enumeration {
    fn start(roots: Vec<PathBuf>) -> Self {
        let (batches, received) = mpsc::channel(4);
        let stop = Arc::<AtomicBool>::default();
        let walking = Arc::clone(&stop);
        let walk = tokio::spawn(on_blocking_pool(BackgroundTask::FileWatch, move || {
            for root in roots {
                enumerate(&root, &batches, &walking);
            }
        }));
        Self {
            batches: received,
            stop,
            walk: Some(walk),
            finished: BTreeSet::new(),
        }
    }

    /// Stops the walk and waits for it up to [`ENUMERATION_JOIN`]; a walk stuck
    /// in a system call is left to end at its next entry. Returns the roots it
    /// finished.
    async fn finish(mut self) -> BTreeSet<PathBuf> {
        self.stop.store(true, Ordering::Relaxed);
        self.batches.close();
        if let Some(mut walk) = self.walk.take() {
            match timeout(ENUMERATION_JOIN, &mut walk).await {
                Err(_) => debug!("a directory walk did not stop in time"),
                Ok(Err(failed)) => {
                    if let Some(panic) = PanicMessage::from_join_error(failed) {
                        error!(%panic, "a directory walk panicked");
                    }
                }
                Ok(Ok(Err(error))) => {
                    debug!(error = %ErrorChain(&error), "a directory walk was cancelled");
                }
                Ok(Ok(Ok(()))) => {}
            }
        }
        std::mem::take(&mut self.finished)
    }
}

impl Drop for Enumeration {
    fn drop(&mut self) {
        // Also on a panic: no walk may outlive its engine.
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// The state of a source that watches directory by directory.
struct PerDirectory {
    watched: BTreeSet<PathBuf>,
    max_watched_dirs: usize,
    /// When the watching began: a directory without a watch yet has told of no
    /// change since.
    started: SystemTime,
    enumeration: Option<Enumeration>,
}

enum ModeState {
    Recursive,
    PerDirectory(PerDirectory),
}

/// How long the pending changes have been collecting.
#[derive(Debug, Clone, Copy)]
struct PendingWindow {
    first: Instant,
    last: Instant,
}

/// The directories of one root that sweeps cannot read.
enum RootGaps {
    /// Each with the time from which its changes are unaccounted for.
    Recorded(BTreeMap<PathBuf, SystemTime>),
    /// More than [`MAX_GAP_DIRS`]: every unreadable sweep holds the root back.
    /// Keeps the earliest time recorded.
    Overflowed(SystemTime),
}

impl RootGaps {
    /// The earliest time from which changes are unaccounted for.
    fn earliest(&self) -> Option<SystemTime> {
        match self {
            Self::Recorded(known) => known.values().copied().min(),
            Self::Overflowed(since) => Some(*since),
        }
    }
}

/// The unreadable directories of each root; outlives a stop, after which the
/// changes made in them would otherwise be owed by nothing.
type Unreadable = BTreeMap<PathBuf, RootGaps>;

/// The roots only a slow sweep covers whole.
#[derive(Default)]
struct Partial {
    roots: BTreeSet<PathBuf>,
    unreadable: Unreadable,
}

/// What the gaps of a sweep change.
#[derive(Default)]
struct Noted {
    /// Every gap was already known, so the sweep missed nothing new.
    only_known: bool,
    /// Directories readable again, with the time each is unaccounted from.
    reopened: Vec<(PathBuf, SystemTime)>,
    /// A directory not known before is unreadable.
    grew: bool,
}

impl Partial {
    /// Records the `gaps` of a walk of all of `below`, in `root`; each has told
    /// nothing certain since `unaccounted`, or since an earlier time recorded.
    fn note(&mut self, root: &Path, below: &Path, gaps: &Gaps, unaccounted: SystemTime) -> Noted {
        let entry = self
            .unreadable
            .entry(root.to_path_buf())
            .or_insert_with(|| RootGaps::Recorded(BTreeMap::new()));
        let known = match entry {
            RootGaps::Recorded(known) => known,
            RootGaps::Overflowed(since) => {
                if !gaps.dirs.is_empty() {
                    *since = unaccounted.min(*since);
                }
                return Noted::default();
            }
        };
        let mut noted = Noted {
            only_known: !gaps.unplaced
                && !gaps.dirs.is_empty()
                && gaps.dirs.iter().all(|dir| known.contains_key(dir)),
            ..Noted::default()
        };
        if !gaps.unplaced {
            known.retain(|dir, first| {
                let reopened = dir.starts_with(below)
                    && !dir.ancestors().any(|above| gaps.dirs.contains(above));
                if reopened {
                    noted.reopened.push((dir.clone(), *first));
                }
                !reopened
            });
        }
        for dir in &gaps.dirs {
            let first = known.entry(dir.clone()).or_insert_with(|| {
                noted.grew = true;
                unaccounted
            });
            *first = unaccounted.min(*first);
        }
        if known.len() > MAX_GAP_DIRS {
            let earliest = known.values().copied().fold(unaccounted, SystemTime::min);
            *entry = RootGaps::Overflowed(earliest);
            noted.only_known = false;
        }
        noted
    }
}

/// A running source and what depends on it.
struct ActiveWatch {
    /// Shared with the blocking pool while a watch change runs.
    source: Arc<StdMutex<Box<dyn EventSource>>>,
    mode: ModeState,
    partial: Partial,
    pending: Pending,
    window: Option<PendingWindow>,
}

impl ActiveWatch {
    fn new(source: Box<dyn EventSource>, mode: ModeState) -> Self {
        Self {
            source: Arc::new(StdMutex::new(source)),
            mode,
            partial: Partial::default(),
            pending: Pending::default(),
            window: None,
        }
    }

    fn touch(&mut self, now: Instant) {
        let first = self.window.map_or(now, |window| window.first);
        self.window = Some(PendingWindow { first, last: now });
    }

    fn clear_pending(&mut self) {
        self.pending.clear();
        self.window = None;
    }

    /// Ends the directory walk and drops the source, which joins its thread.
    async fn stop(self) {
        let Self { source, mode, .. } = self;
        if let ModeState::PerDirectory(PerDirectory {
            enumeration: Some(enumeration),
            ..
        }) = mode
        {
            enumeration.finish().await;
        }
        if let Err(error) = on_blocking_pool(BackgroundTask::FileWatch, move || drop(source)).await
        {
            debug!(error = %ErrorChain(&error), "could not stop the file watcher");
        }
    }
}

/// Whether the engine watches, and what that holds.
enum Watching {
    Stopped {
        /// What the next run starts with.
        unreadable: Unreadable,
    },
    /// The source could not start; only sweeps find changes.
    SourceFailed {
        partial: Partial,
    },
    Active(ActiveWatch),
}

impl std::fmt::Debug for Watching {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Stopped { .. } => "Stopped",
            Self::SourceFailed { .. } => "SourceFailed",
            Self::Active(_) => "Active",
        })
    }
}

impl Watching {
    /// Stopped with nothing left over from a run.
    const fn stopped() -> Self {
        Self::Stopped {
            unreadable: BTreeMap::new(),
        }
    }

    const fn active_mut(&mut self) -> Option<&mut ActiveWatch> {
        match self {
            Self::Active(active) => Some(active),
            _ => None,
        }
    }

    const fn partial(&self) -> Option<&BTreeSet<PathBuf>> {
        match self {
            Self::Stopped { .. } => None,
            Self::SourceFailed { partial } => Some(&partial.roots),
            Self::Active(active) => Some(&active.partial.roots),
        }
    }

    const fn partial_mut(&mut self) -> Option<&mut Partial> {
        match self {
            Self::Stopped { .. } => None,
            Self::SourceFailed { partial } => Some(partial),
            Self::Active(active) => Some(&mut active.partial),
        }
    }

    const fn per_directory(&self) -> Option<&PerDirectory> {
        match self {
            Self::Active(ActiveWatch {
                mode: ModeState::PerDirectory(directories),
                ..
            }) => Some(directories),
            _ => None,
        }
    }

    const fn per_directory_mut(&mut self) -> Option<&mut PerDirectory> {
        match self {
            Self::Active(ActiveWatch {
                mode: ModeState::PerDirectory(directories),
                ..
            }) => Some(directories),
            _ => None,
        }
    }

    fn source(&self) -> Option<Arc<StdMutex<Box<dyn EventSource>>>> {
        match self {
            Self::Active(active) => Some(Arc::clone(&active.source)),
            _ => None,
        }
    }

    const fn window(&self) -> Option<PendingWindow> {
        match self {
            Self::Active(active) => active.window,
            _ => None,
        }
    }

    /// What was collected so far; nothing unless the source runs.
    fn take_pending(&mut self) -> Vec<(PathBuf, aggregate::PathEvents)> {
        self.active_mut().map_or_else(Vec::new, |active| {
            active.window = None;
            active.pending.take()
        })
    }

    /// The directory walk's batches, once one runs.
    fn batches(&mut self) -> Option<&mut mpsc::Receiver<Enumerated>> {
        let enumeration = self.per_directory_mut()?.enumeration.as_mut()?;
        Some(&mut enumeration.batches)
    }

    fn take_enumeration(&mut self) -> Option<Enumeration> {
        self.per_directory_mut()?.enumeration.take()
    }
}

struct SweepDone {
    plan: SweepPlan,
    outcome: SweepOutcome,
    began: SystemTime,
    took: Duration,
}

/// What became of one directory watched on its own.
enum SingleWatch {
    Watched,
    /// It is gone, so there is nothing to watch.
    Vanished,
    /// It is there and could not be watched.
    Refused,
}

/// The sweep on the blocking pool and what is left to settle should it not
/// finish.
struct RunningSweep {
    task: JoinHandle<Result<SweepDone>>,
    plan: SweepPlan,
    /// Set once watching stopped under it, which records its debts.
    stop: Arc<AtomicBool>,
}

struct Engine {
    setup: Setup,
    sink: EventSink,
    queue: EventQueue,
    watching: Watching,
    /// A truncated [`SweepCause::Cut`] sweep was already reported.
    warned_cut: bool,
    known: KnownPaths,
    couriers: HashMap<ConnectionId, Courier>,
    deliveries: JoinSet<()>,
    losses: mpsc::UnboundedSender<Loss>,
    lost: mpsc::UnboundedReceiver<Loss>,
    coverage: HashMap<(ConnectionId, PathBuf), RootCoverage>,
    /// Deletions reported while a covered connection had no watchers, for its
    /// sweep when it registers again.
    lapse_deletions: HashMap<ConnectionId, Vec<PathBuf>>,
    plans: Vec<(Instant, SweepPlan)>,
    running: Option<RunningSweep>,
    stop_sweeps: Arc<AtomicBool>,
    not_before: HashMap<PathBuf, Instant>,
    last_flush: SystemTime,
}

/// Resolves at `deadline`, never without one.
async fn until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// Resolves when the running sweep ends, never without one; the sweep stays in
/// place for [`Engine::finish_sweep`] to take.
async fn finished(
    running: &mut Option<RunningSweep>,
) -> std::result::Result<Result<SweepDone>, tokio::task::JoinError> {
    match running {
        Some(running) => (&mut running.task).await,
        None => std::future::pending().await,
    }
}

async fn next_batch<T>(receiver: Option<&mut mpsc::Receiver<T>>) -> Option<T> {
    match receiver {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending().await,
    }
}

/// Whether `dir` gets a watch of its own: the entries of `node_modules` are
/// reported by its watch and never entered.
fn is_watchable(dir: &Path) -> bool {
    !dir.parent().is_some_and(is_package_dir)
}

/// The outermost of `paths`, without repeats.
fn outermost(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
    paths.sort();
    let mut kept: Vec<PathBuf> = Vec::new();
    for path in paths {
        // Paths order by component, so what a directory holds follows it.
        if kept.last().is_none_or(|outer| !path.starts_with(outer)) {
            kept.push(path);
        }
    }
    kept
}

/// Sends the directories to watch below `root`, `root` first, in batches, then
/// that the root is finished. A walk told to stop reports nothing more, so the
/// engine does not read a cut walk as whole.
fn enumerate(root: &Path, batches: &mpsc::Sender<Enumerated>, stop: &Arc<AtomicBool>) {
    let mut batch = vec![root.to_path_buf()];
    let send = |batch| {
        batches
            .blocking_send(Enumerated::Directories(batch))
            .is_ok()
    };
    let mut ran_out = true;
    let reading = walk(root, root, |found| {
        if stop.load(Ordering::Relaxed) {
            ran_out = false;
            return std::ops::ControlFlow::Break(());
        }
        if let Found::Dir(dir) = found
            && is_watchable(&dir)
        {
            batch.push(dir);
            if batch.len() >= WATCH_BATCH && !send(std::mem::take(&mut batch)) {
                ran_out = false;
                return std::ops::ControlFlow::Break(());
            }
        }
        std::ops::ControlFlow::Continue(())
    });
    if ran_out && !stop.load(Ordering::Relaxed) && (batch.is_empty() || send(batch)) {
        // A closed channel means the watch was stopped.
        if reading == Reading::Unreadable {
            let _ = batches.blocking_send(Enumerated::Unreadable(root.to_path_buf()));
        }
        let _ = batches.blocking_send(Enumerated::Finished(root.to_path_buf()));
    }
}

/// The cap that cut the listing of a directory that appeared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScanCut {
    Files,
    Directories,
}

/// Walks a directory that appeared below `root`, counting what it holds
/// against both caps; returns the cap that cut the walk short, if one did.
fn walk_appeared(root: &Path, dir: &Path, mut visit: impl FnMut(Found)) -> Option<ScanCut> {
    let (mut files, mut directories) = (0_usize, 0_usize);
    let mut cut = None;
    walk(root, dir, |found| {
        let (count, cap, reached) = match found {
            Found::Dir(_) => (&mut directories, MAX_SCANNED_DIRS, ScanCut::Directories),
            Found::File { .. } => (&mut files, MAX_SCANNED_FILES, ScanCut::Files),
        };
        *count = count.saturating_add(1);
        if *count > cap {
            cut = Some(reached);
            return std::ops::ControlFlow::Break(());
        }
        visit(found);
        std::ops::ControlFlow::Continue(())
    });
    cut
}

/// The directories to watch for a directory that appeared.
struct Below {
    directories: Vec<PathBuf>,
    /// Whether neither the directory cap nor the entry limit cut the listing.
    whole: bool,
}

/// `dir` and the directories below it, up to [`MAX_SCANNED_DIRS`] of them;
/// files count only against the entry limit, so a large directory still has
/// every subdirectory watched before it is listed.
fn directories_below(root: &Path, dir: &Path) -> Below {
    directories_below_at_most(root, dir, MAX_SWEPT_ENTRIES)
}

fn directories_below_at_most(root: &Path, dir: &Path, limit: usize) -> Below {
    let mut below = Below {
        directories: Vec::new(),
        whole: true,
    };
    if !is_real_directory(root, dir) {
        return below;
    }
    below.directories.push(dir.to_path_buf());
    let mut entries = 0_usize;
    walk(root, dir, |found| {
        entries = entries.saturating_add(1);
        let over_cap = matches!(found, Found::Dir(_)) && below.directories.len() > MAX_SCANNED_DIRS;
        if entries > limit || over_cap {
            below.whole = false;
            return std::ops::ControlFlow::Break(());
        }
        if let Found::Dir(dir) = found {
            below.directories.push(dir);
        }
        std::ops::ControlFlow::Continue(())
    });
    below
}

/// The files and directories of directories that appeared.
#[derive(Default)]
struct Scanned {
    files: Vec<(PathBuf, SystemTime)>,
    directories: Vec<PathBuf>,
    /// Directories whose listing stopped at the file cap.
    truncated_files: Vec<PathBuf>,
    /// Directories whose listing stopped at the directory cap.
    truncated_dirs: Vec<PathBuf>,
    /// The files reported below each cut directory.
    reported: HashMap<PathBuf, BTreeMap<PathBuf, SystemTime>>,
}

impl Scanned {
    /// Adds what a later listing found.
    fn absorb(&mut self, later: Self) {
        self.files.extend(later.files);
        self.directories.extend(later.directories);
        self.truncated_files.extend(later.truncated_files);
        self.truncated_dirs.extend(later.truncated_dirs);
        self.reported.extend(later.reported);
    }
}

fn scan(appeared: &[(PathBuf, PathBuf)]) -> Scanned {
    let mut out = Scanned::default();
    for (root, dir) in appeared {
        if !is_real_directory(root, dir) {
            continue;
        }
        out.directories.push(dir.clone());
        let first = out.files.len();
        let cut = walk_appeared(root, dir, |found| match found {
            Found::Dir(dir) => out.directories.push(dir),
            Found::File { path, modified, .. } => out.files.push((path, modified)),
        });
        match cut {
            Some(ScanCut::Files) => out.truncated_files.push(dir.clone()),
            Some(ScanCut::Directories) => out.truncated_dirs.push(dir.clone()),
            None => continue,
        }
        let reported = out.files.iter().skip(first).cloned().collect();
        out.reported.insert(dir.clone(), reported);
    }
    out
}

impl Engine {
    fn new(setup: Setup) -> Self {
        let (sink, queue) = event_channel(EVENT_QUEUE_CAPACITY);
        let (losses, lost) = mpsc::unbounded_channel();
        Self {
            setup,
            sink,
            queue,
            watching: Watching::stopped(),
            warned_cut: false,
            known: KnownPaths::default(),
            couriers: HashMap::new(),
            deliveries: JoinSet::new(),
            losses,
            lost,
            coverage: HashMap::new(),
            lapse_deletions: HashMap::new(),
            plans: Vec::new(),
            running: None,
            stop_sweeps: Arc::default(),
            not_before: HashMap::new(),
            last_flush: SystemTime::now(),
        }
    }

    async fn run(mut self, requests: &mut mpsc::Receiver<FlushRequest>, stop: CancellationToken) {
        let signal = self.setup.signal.clone();
        self.reconcile().await;
        loop {
            let flush_at = self.flush_due();
            let sweep_at = self.sweep_due();
            let idle = self.running.is_none();
            tokio::select! {
                biased;
                () = stop.cancelled() => break,
                Some(request) = requests.recv() => self.flush(Some(request)).await,
                () = signal.raised() => self.reconcile().await,
                Some(event) = self.queue.events.recv() => self.ingest(event),
                () = until(flush_at) => self.flush(None).await,
                done = finished(&mut self.running) => self.finish_sweep(done).await,
                () = until(sweep_at), if idle => self.start_sweep(),
                batch = next_batch(self.watching.batches()) => self.watch_batch(batch).await,
                Some(loss) = self.lost.recv() => self.record_loss(&loss),
                Some(joined) = self.deliveries.join_next(), if !self.deliveries.is_empty() => {
                    if let Err(failed) = joined
                        && let Some(panic) = PanicMessage::from_join_error(failed)
                    {
                        error!(%panic, "file change delivery panicked");
                    }
                }
            }
            if self.queue.take_overflow() {
                self.plan_rescan(None);
            }
        }
        self.shutdown().await;
    }

    fn ingest(&mut self, event: RawEvent) {
        let Watching::Active(active) = &mut self.watching else {
            return;
        };
        match event {
            RawEvent::Path(path, hint) => {
                if active.pending.add(path, hint).is_err() {
                    active.clear_pending();
                    self.plan_rescan(None);
                } else if !active.pending.is_empty() {
                    active.touch(Instant::now());
                }
            }
            RawEvent::Rescan(path) => self.plan_rescan(path.as_deref()),
        }
    }

    fn flush_due(&self) -> Option<Instant> {
        let window = self.watching.window()?;
        let quiet = window.last.checked_add(QUIET)?;
        let oldest = window.first.checked_add(MAX_AGE)?;
        Some(quiet.min(oldest))
    }

    fn root_of(&self, path: &Path) -> Option<&PathBuf> {
        self.setup.roots.iter().find(|root| path.starts_with(root))
    }

    /// Classifies and dispatches everything received so far.
    async fn flush(&mut self, request: Option<FlushRequest>) {
        while let Ok(event) = self.queue.events.try_recv() {
            self.ingest(event);
        }
        let started = SystemTime::now();
        let batch = self.watching.take_pending();
        if !batch.is_empty() {
            let paths: Vec<PathBuf> = batch.iter().map(|(path, _)| path.clone()).collect();
            let observed = on_blocking_pool(BackgroundTask::FileWatch, move || {
                batch
                    .into_iter()
                    .map(|(path, events)| {
                        let seen = observe(&path);
                        (path, events, seen)
                    })
                    .collect::<Vec<_>>()
            })
            .await;
            match observed {
                Ok(observed) => {
                    let classified = classify(observed, &mut self.known);
                    let mut changes = classified.changes;
                    // Before the new paths are watched: inotify descriptors
                    // are per inode, so a moved tree keeps them.
                    self.unwatch(&deleted_in(&changes)).await;
                    changes.extend(self.scan_appeared(classified.appeared).await);
                    self.report(changes, None, Redo::Since(self.mark())).await;
                }
                Err(error) => {
                    debug!(error = %ErrorChain(&error), "could not look up changed files");
                    self.rescan_below(&paths);
                }
            }
        }
        self.last_flush = started;
        if let Some(request) = request {
            self.acknowledge(request);
        }
    }

    /// Rescans below each of `paths`, whose lookup did not run.
    fn rescan_below(&mut self, paths: &[PathBuf]) {
        for path in paths {
            self.plan_rescan(Some(path));
        }
    }

    /// The changes behind directories that appeared. Where watches are per
    /// directory they are installed before the listing, so a file created in
    /// between raises an event; `KnownPaths` keeps it from being doubled.
    async fn scan_appeared(&mut self, appeared: Vec<PathBuf>) -> Vec<Change> {
        // A nested directory is listed with the one holding it, once.
        let appeared: Vec<(PathBuf, PathBuf)> = outermost(appeared)
            .into_iter()
            .filter_map(|dir| Some((self.root_of(&dir)?.clone(), dir)))
            .collect();
        if appeared.is_empty() {
            return Vec::new();
        }
        self.watch_appeared(&appeared).await;
        let dirs: Vec<PathBuf> = appeared.iter().map(|(_, dir)| dir.clone()).collect();
        let scanned = on_blocking_pool(BackgroundTask::FileWatch, move || scan(&appeared)).await;
        let Ok(mut scanned) = scanned else {
            self.rescan_below(&dirs);
            return Vec::new();
        };
        self.watch_until_listed(&mut scanned).await;
        // A recursive watch already covers what a cut listing left out.
        if self.watching.per_directory().is_some() {
            for dir in &scanned.truncated_dirs {
                self.mark_partial_around(dir);
            }
        }
        for dir in scanned
            .truncated_files
            .into_iter()
            .chain(scanned.truncated_dirs)
        {
            let already = scanned.reported.remove(&dir).unwrap_or_default();
            let plan = SweepPlan::cut(dir, Recipient::Every, already);
            self.plan_sweep(Instant::now(), plan);
        }
        scanned
            .files
            .into_iter()
            .filter_map(|(path, modified)| {
                // Already reported by its own event.
                if self.known.modified(&path) == Some(modified) {
                    return None;
                }
                self.known.insert(path.clone(), modified);
                Some(Change {
                    path,
                    kind: ChangeKind::Created,
                })
            })
            .collect()
    }

    /// Watches the directories `scanned` found that had no watch yet, then
    /// lists them again, until a listing finds none: a file created in a
    /// directory between its first listing and its watch raised no event, and
    /// the listing after the watch holds it.
    async fn watch_until_listed(&mut self, scanned: &mut Scanned) {
        let mut tried: HashSet<PathBuf> = HashSet::new();
        let mut latest = scanned.directories.clone();
        for round in 0..=MAX_WATCH_ROUNDS {
            let Some(directories) = self.watching.per_directory() else {
                return;
            };
            let fresh: Vec<PathBuf> = latest
                .iter()
                .filter(|dir| {
                    is_watchable(dir)
                        && !directories.watched.contains(*dir)
                        && !tried.contains(*dir)
                })
                .cloned()
                .collect();
            if fresh.is_empty() {
                return;
            }
            if round == MAX_WATCH_ROUNDS
                || tried.len().saturating_add(fresh.len()) > MAX_SCANNED_DIRS
            {
                debug!(
                    rounds = round,
                    "new directories kept appearing while watched; the roots are swept"
                );
                for dir in &fresh {
                    self.mark_partial_around(dir);
                }
                return;
            }
            debug!(
                round,
                directories = fresh.len(),
                "watching directories that appeared"
            );
            tried.extend(fresh.iter().cloned());
            self.watch_directories(fresh.clone()).await;
            let again: Vec<(PathBuf, PathBuf)> = outermost(fresh)
                .into_iter()
                .filter_map(|dir| Some((self.root_of(&dir)?.clone(), dir)))
                .collect();
            let dirs: Vec<PathBuf> = again.iter().map(|(_, dir)| dir.clone()).collect();
            let Ok(next) = on_blocking_pool(BackgroundTask::FileWatch, move || scan(&again)).await
            else {
                self.rescan_below(&dirs);
                return;
            };
            latest.clone_from(&next.directories);
            scanned.absorb(next);
        }
    }

    /// Watches the appeared directories and all below them.
    async fn watch_appeared(&mut self, appeared: &[(PathBuf, PathBuf)]) {
        if self.watching.per_directory().is_none() {
            return;
        }
        let listed = appeared.to_vec();
        let listings = on_blocking_pool(BackgroundTask::FileWatch, move || {
            listed
                .into_iter()
                .map(|(root, dir)| {
                    let below = directories_below(&root, &dir);
                    (root, below)
                })
                .collect::<Vec<_>>()
        })
        .await;
        match listings {
            Ok(listings) => {
                for (root, below) in listings {
                    if !below.whole {
                        self.mark_partial(&root);
                    }
                    self.watch_directories(below.directories).await;
                }
            }
            Err(error) => debug!(error = %ErrorChain(&error), "could not list new directories"),
        }
    }

    /// Closes deleted documents, drops their watches and dispatches `changes`.
    async fn report(&mut self, changes: Vec<Change>, only: Option<ConnectionId>, redo: Redo) {
        let deleted = deleted_in(&changes);
        if !deleted.is_empty() {
            self.unwatch(&deleted).await;
            self.setup.fleet.forget_deleted(&deleted).await;
        }
        if !changes.is_empty() {
            self.dispatch(&Arc::new(changes), only, &redo);
        }
    }

    /// The modification time before which a loss now cannot have hidden news.
    fn mark(&self) -> SystemTime {
        earlier_by(self.last_flush, MARK_SLACK)
    }

    fn dispatch(&mut self, changes: &Arc<Vec<Change>>, only: Option<ConnectionId>, redo: &Redo) {
        let targets = self.setup.fleet.targets();
        for target in targets {
            if target.registry.is_empty() {
                self.remember_lapse_deletions(target.id, changes);
                continue;
            }
            if only.is_some_and(|only| only != target.id) {
                continue;
            }
            let parcel = Parcel::Changes {
                changes: Arc::clone(changes),
                redo: redo.clone(),
            };
            if self.courier(&target).parcels.try_send(parcel).is_err() {
                self.record_loss(&Loss {
                    connection: target.id,
                    redo: redo.clone(),
                    deleted: deleted_in(changes),
                });
            }
        }
    }

    /// Keeps what `changes` delete for a connection that lapsed, which the
    /// shared record of known files no longer holds once they are reported.
    fn remember_lapse_deletions(&mut self, connection: ConnectionId, changes: &[Change]) {
        if !self
            .coverage
            .keys()
            .any(|(covered, _)| *covered == connection)
        {
            return;
        }
        self.keep_lapse_deletions(connection, deleted_in(changes));
    }

    /// Adds `deleted` to what `connection` is told after its lapse, up to
    /// [`MAX_SCANNED_FILES`] paths.
    fn keep_lapse_deletions(&mut self, connection: ConnectionId, deleted: Vec<PathBuf>) {
        if deleted.is_empty() {
            return;
        }
        let kept = self.lapse_deletions.entry(connection).or_default();
        let room = MAX_SCANNED_FILES.saturating_sub(kept.len());
        if deleted.len() > room {
            debug!("deletions during a registration lapse passed the limit; some stay untold");
        }
        kept.extend(deleted.into_iter().take(room));
    }

    fn courier(&mut self, target: &Target) -> &Courier {
        let deliveries = &mut self.deliveries;
        let losses = &self.losses;
        self.couriers.entry(target.id).or_insert_with(|| {
            let (parcels, queue) = mpsc::channel(COURIER_QUEUE);
            deliveries.spawn(deliver(
                target.id,
                Arc::clone(&target.registry),
                Arc::clone(&target.link),
                queue,
                losses.clone(),
            ));
            Courier {
                parcels,
                delivery: Delivery::Ok,
            }
        })
    }

    /// Answers `request` once its targets sent what was queued before it,
    /// waiting for room in a full queue up to the flush deadline.
    fn acknowledge(&mut self, request: FlushRequest) {
        let queues: Vec<mpsc::Sender<Parcel>> = request
            .targets
            .iter()
            .filter_map(|target| Some(self.couriers.get(target)?.parcels.clone()))
            .collect();
        let deadline = request.deadline;
        self.deliveries.spawn(async move {
            let marked = async {
                let mut waits = Vec::with_capacity(queues.len());
                for queue in queues {
                    let (done, sent) = oneshot::channel();
                    // A closed queue means the connection is gone.
                    if queue.send(Parcel::Flushed(done)).await.is_ok() {
                        waits.push(sent);
                    }
                }
                for wait in waits {
                    wait.await.ok();
                }
            };
            if timeout_at(deadline, marked).await.is_err() {
                debug!("file changes were not sent before the flush deadline");
            }
            let _ = request.done.send(());
        });
    }

    fn record_loss(&mut self, loss: &Loss) {
        let Some(courier) = self.couriers.get_mut(&loss.connection) else {
            return;
        };
        let missed = match &loss.redo {
            Redo::Since(since) => *since,
            Redo::Cut(dir) => {
                // Later, so a connection that takes nothing is not listed for
                // again and again.
                let now = Instant::now();
                self.plan_sweep(
                    deadline_after(now, SWEEP_SPACING),
                    SweepPlan::cut(
                        dir.clone(),
                        Recipient::One(loss.connection),
                        BTreeMap::new(),
                    ),
                );
                return;
            }
        };
        let since = match courier.delivery {
            Delivery::Ok => missed,
            Delivery::Lost { since } => since.min(missed),
        };
        courier.delivery = Delivery::Lost { since };
        let due = Instant::now();
        for root in self.setup.roots.clone() {
            let plan = SweepPlan::lost(root, loss.connection, since, loss.deleted.clone());
            self.plan_sweep(due, plan);
        }
    }

    fn plan_rescan(&mut self, path: Option<&Path>) {
        let since = self.mark();
        let roots: Vec<PathBuf> = self
            .setup
            .roots
            .iter()
            .filter(|root| path.is_none_or(|path| path.starts_with(root) || root.starts_with(path)))
            .cloned()
            .collect();
        for root in roots {
            self.plan_sweep(Instant::now(), SweepPlan::rescan(root, since));
        }
    }

    /// Queues a sweep, merging it into one already waiting for the same work.
    fn plan_sweep(&mut self, due: Instant, mut plan: SweepPlan) {
        for (queued_due, queued) in &mut self.plans {
            match queued.absorb(plan) {
                Ok(()) => {
                    *queued_due = (*queued_due).min(due);
                    return;
                }
                Err(unmerged) => plan = unmerged,
            }
        }
        self.plans.push((due, plan));
    }

    /// When the queued sweep that may start soonest may start.
    fn next_sweep(&self) -> Option<(usize, Instant)> {
        self.plans
            .iter()
            .enumerate()
            .map(|(index, (due, plan))| {
                let spaced = match plan.cause() {
                    SweepCause::Registered | SweepCause::Cut => None,
                    _ => self.not_before.get(plan.root()),
                };
                (
                    index,
                    spaced.map_or(*due, |not_before| (*due).max(*not_before)),
                )
            })
            .min_by_key(|(_, at)| *at)
    }

    fn sweep_due(&self) -> Option<Instant> {
        self.next_sweep().map(|(_, at)| at)
    }

    fn start_sweep(&mut self) {
        let Some((index, _)) = self.next_sweep() else {
            return;
        };
        let (_, plan) = self.plans.swap_remove(index);
        let Some(within) = self.root_of(plan.root()).cloned() else {
            return;
        };
        let known = self.known.snapshot();
        let stop = Arc::clone(&self.stop_sweeps);
        let unfinished = plan.clone();
        let task = tokio::spawn(on_blocking_pool(BackgroundTask::FileWatch, move || {
            let began = SystemTime::now();
            let started = std::time::Instant::now();
            let outcome = sweep(&plan, &within, &known, &stop);
            SweepDone {
                plan,
                outcome,
                began,
                took: started.elapsed(),
            }
        }));
        self.running = Some(RunningSweep {
            task,
            plan: unfinished,
            stop: Arc::clone(&self.stop_sweeps),
        });
    }

    async fn finish_sweep(
        &mut self,
        done: std::result::Result<Result<SweepDone>, tokio::task::JoinError>,
    ) {
        let running = self.running.take();
        let SweepDone {
            mut plan,
            outcome,
            began,
            took,
        } = match done {
            Ok(Ok(done)) => done,
            Ok(Err(error)) => {
                debug!(error = %ErrorChain(&error), "a file sweep did not finish");
                self.retry_sweep(running);
                return;
            }
            Err(failed) => {
                if let Some(panic) = PanicMessage::from_join_error(failed) {
                    error!(%panic, "a file sweep panicked");
                }
                self.retry_sweep(running);
                return;
            }
        };
        if plan.cause() != SweepCause::Cut {
            let not_before = deadline_after(Instant::now(), spacing(took));
            self.not_before
                .insert(plan.root().to_path_buf(), not_before);
        }
        if plan.cause() == SweepCause::Cut
            && outcome.coverage == SweepCoverage::Truncated
            && !std::mem::replace(&mut self.warned_cut, true)
        {
            warn!("a new directory is too large to list whole; some of its files are not reported");
        }
        self.watch_directories(outcome.directories).await;
        for found in &outcome.present {
            self.known.insert(found.path.clone(), found.modified);
        }
        for path in &outcome.vanished {
            self.known.remove(path);
        }
        if plan.cause() == SweepCause::Backstop
            && !(outcome.present.is_empty() && outcome.vanished.is_empty())
        {
            info!(
                files = outcome.present.len(),
                deleted = outcome.vanished.len(),
                "a periodic sweep found changes that were not reported"
            );
        }
        let coverage = self.note_gaps(&plan, outcome.coverage, &outcome.gaps, began);
        if plan.cause() == SweepCause::Registered {
            match coverage {
                SweepCoverage::Stopped => {}
                // Its connections stay `First`; the root's partial sweeps look
                // back to where this one began until the subtree can be read.
                SweepCoverage::Unreadable => self.mark_partial_since(plan.root(), plan.since()),
                SweepCoverage::Complete | SweepCoverage::Truncated => self.mark_covered(&plan),
            }
        }
        if coverage == SweepCoverage::Stopped {
            self.keep_suspects(&mut plan);
        }
        for (recipient, since) in plan.recipients() {
            let connection = recipient.only();
            self.settle_delivery(&plan, coverage, connection, since);
            let baseline = self
                .registry_of(connection)
                .and_then(|registry| registry.baseline());
            let present = outcome.present.iter().filter(|found| {
                found.modified >= since
                    && !baseline.as_ref().is_some_and(|baseline| {
                        baseline.unchanged(&found.path, found.fingerprint.as_ref())
                    })
            });
            let mut changes: Vec<Change> = present
                .map(|found| Change {
                    path: found.path.clone(),
                    kind: found.kind(plan.cause(), since),
                })
                .collect();
            changes.extend(outcome.vanished.iter().map(|path| Change {
                path: path.clone(),
                kind: ChangeKind::Deleted,
            }));
            // A failed delivery must look back as far as this sweep did.
            let redo = if plan.cause() == SweepCause::Cut {
                Redo::Cut(plan.root().to_path_buf())
            } else {
                Redo::Since(since)
            };
            self.report(changes, connection, redo).await;
        }
        if plan.cause() == SweepCause::Registered {
            self.drop_finished_baselines(&plan);
        }
        self.follow_up(&plan, coverage, began);
    }

    /// Queues what follows a finished partial or backstop sweep.
    fn follow_up(&mut self, plan: &SweepPlan, coverage: SweepCoverage, began: SystemTime) {
        let root = plan.root();
        let partial = self
            .watching
            .partial()
            .is_some_and(|partial| partial.contains(root));
        if plan.cause() == SweepCause::Partial && partial && coverage == SweepCoverage::Complete {
            self.cover_waiting(root);
        }
        // A stopped backstop sweep was already owed, and a restart plans anew.
        if plan.cause() == SweepCause::Backstop && !partial && coverage == SweepCoverage::Stopped {
            return;
        }
        // From where this walk began: what changed behind it is still news;
        // a walk that missed a subtree looks back as far as the one before.
        let since = match coverage {
            SweepCoverage::Unreadable => plan.since(),
            _ => earlier_by(began, MARK_SLACK),
        };
        self.plan_periodic(plan.cause(), root, since);
    }

    /// Queues a failed sweep again, so what it owed is not lost. The retry is
    /// spaced, as a walk may fail every time.
    fn retry_sweep(&mut self, failed: Option<RunningSweep>) {
        let Some(RunningSweep { mut plan, stop, .. }) = failed else {
            return;
        };
        if stop.load(Ordering::Relaxed) {
            self.keep_suspects(&mut plan);
            return;
        }
        match plan.cause() {
            cause @ (SweepCause::Partial | SweepCause::Backstop) => {
                self.plan_periodic(cause, plan.root(), plan.since());
            }
            SweepCause::Rescan | SweepCause::Lost | SweepCause::Registered | SweepCause::Cut => {
                self.plan_sweep(deadline_after(Instant::now(), SWEEP_SPACING), plan);
            }
        }
    }

    /// Queues the next periodic sweep of `root` after one of `cause`. A root
    /// that became partial under a backstop sweep hands its look-back to the
    /// partial sweep.
    fn plan_periodic(&mut self, cause: SweepCause, root: &Path, since: SystemTime) {
        let Some(partial) = self.watching.partial() else {
            return;
        };
        match (cause, partial.contains(root)) {
            (SweepCause::Partial | SweepCause::Backstop, true) => {
                self.plan_partial(root.to_path_buf(), since);
            }
            (SweepCause::Backstop, false) => self.plan_backstop(root.to_path_buf(), since),
            _ => {}
        }
    }

    /// Records what a walk could not read and plans the sweep of what became
    /// readable; returns the coverage the sweep counts as, which is whole when
    /// all it missed was unreadable before.
    fn note_gaps(
        &mut self,
        plan: &SweepPlan,
        coverage: SweepCoverage,
        gaps: &Gaps,
        began: SystemTime,
    ) -> SweepCoverage {
        if !matches!(
            coverage,
            SweepCoverage::Complete | SweepCoverage::Unreadable
        ) {
            return coverage;
        }
        let Some(root) = self.root_of(plan.root()).cloned() else {
            return coverage;
        };
        // Changes made before a directory turned unreadable may be missed too, so
        // its debt starts where this sweep looked back to; a `Cut` looks back to
        // the epoch and takes the root's periodic watermark instead.
        let unaccounted = if plan.cause() == SweepCause::Cut {
            self.plans
                .iter()
                .find(|(_, queued)| {
                    matches!(queued.cause(), SweepCause::Partial | SweepCause::Backstop)
                        && queued.root() == root
                })
                .map_or(began, |(_, queued)| queued.since())
        } else {
            plan.since()
        };
        let Some(partial) = self.watching.partial_mut() else {
            return coverage;
        };
        let noted = partial.note(&root, plan.root(), gaps, unaccounted);
        if noted.grew {
            self.mark_partial_since_unless_partial(&root, unaccounted);
        }
        for (dir, first) in noted.reopened {
            let plan = SweepPlan::rescan(dir, earlier_by(first, MARK_SLACK));
            self.plan_sweep(Instant::now(), plan);
        }
        if noted.only_known {
            SweepCoverage::Complete
        } else {
            coverage
        }
    }

    /// A whole partial sweep of `root` looked back far enough for every
    /// connection still `First` that has no sweep of its own queued.
    fn cover_waiting(&mut self, root: &Path) {
        let queued: HashSet<ConnectionId> = self
            .plans
            .iter()
            .filter(|(_, plan)| plan.cause() == SweepCause::Registered && plan.root() == root)
            .flat_map(|(_, plan)| plan.served().map(|(connection, _)| connection))
            .collect();
        for ((connection, covered), entry) in &mut self.coverage {
            if covered == root && !queued.contains(connection) && *entry == RootCoverage::First {
                *entry = RootCoverage::Covered { owed: None };
            }
        }
    }

    /// A connection a finished registration sweep served has been told of the
    /// root.
    fn mark_covered(&mut self, plan: &SweepPlan) {
        for (connection, _) in plan.served() {
            if let Some(entry) = self
                .coverage
                .get_mut(&(connection, plan.root().to_path_buf()))
                && *entry == RootCoverage::First
            {
                *entry = RootCoverage::Covered { owed: None };
            }
        }
    }

    /// The registry of `connection`, when one is named and running.
    fn registry_of(&self, connection: Option<ConnectionId>) -> Option<Arc<WatchRegistry>> {
        let connection = connection?;
        self.setup
            .fleet
            .targets()
            .into_iter()
            .find(|target| target.id == connection)
            .map(|target| target.registry)
    }

    /// Forgets the baseline of each connection `plan` served whose first sweeps
    /// of every root have finished, the catch-ups of the directory walk
    /// included: those look back over what the baseline covers.
    fn drop_finished_baselines(&self, plan: &SweepPlan) {
        for (connection, _) in plan.served() {
            let covered = self.setup.roots.iter().all(|root| {
                matches!(
                    self.coverage.get(&(connection, root.clone())),
                    Some(RootCoverage::Covered { .. })
                )
            });
            if covered
                && !self.catch_up_pending(connection)
                && let Some(registry) = self.registry_of(Some(connection))
            {
                registry.drop_baseline();
            }
        }
    }

    /// Whether the directory walk may still plan, or has queued, a sweep of
    /// `connection`.
    fn catch_up_pending(&self, connection: ConnectionId) -> bool {
        let walking = self
            .watching
            .per_directory()
            .and_then(|directories| directories.enumeration.as_ref())
            .is_some_and(|walk| {
                !self
                    .setup
                    .roots
                    .iter()
                    .all(|root| walk.finished.contains(root))
            });
        walking
            || self.plans.iter().any(|(_, plan)| {
                plan.cause() == SweepCause::Registered
                    && plan.served().any(|(served, _)| served == connection)
            })
    }

    /// Ends the loss of `connection` that a whole sweep made up for.
    fn settle_delivery(
        &mut self,
        plan: &SweepPlan,
        coverage: SweepCoverage,
        connection: Option<ConnectionId>,
        since: SystemTime,
    ) {
        let Some(connection) = connection else {
            return;
        };
        if coverage != SweepCoverage::Complete || plan.cause() == SweepCause::Cut {
            return;
        }
        if let Some(courier) = self.couriers.get_mut(&connection)
            && let Delivery::Lost { since: lost } = courier.delivery
            && since <= lost
        {
            courier.delivery = Delivery::Ok;
        }
    }

    fn plan_partial(&mut self, root: PathBuf, since: SystemTime) {
        let now = Instant::now();
        let plan = SweepPlan::partial(root, since);
        self.plan_sweep(deadline_after(now, PARTIAL_PERIOD), plan);
    }

    fn plan_backstop(&mut self, root: PathBuf, since: SystemTime) {
        let Some(period) = self.setup.backstop else {
            return;
        };
        let plan = SweepPlan::backstop(root, since);
        self.plan_sweep(deadline_after(Instant::now(), period), plan);
    }

    /// Drops the queued backstop sweep of `root` and returns how far back it
    /// would have looked.
    fn take_backstop(&mut self, root: &Path) -> Option<SystemTime> {
        let index = self
            .plans
            .iter()
            .position(|(_, plan)| plan.cause() == SweepCause::Backstop && plan.root() == root)?;
        Some(self.plans.swap_remove(index).1.since())
    }

    fn mark_partial(&mut self, root: &Path) {
        self.mark_partial_since_unless_partial(root, self.mark());
    }

    /// Marks partial the root that `dir` lies below.
    fn mark_partial_around(&mut self, dir: &Path) {
        if let Some(root) = self.root_of(dir).cloned() {
            self.mark_partial(&root);
        }
    }

    /// Leaves the look-back of a root already partial as it is.
    fn mark_partial_since_unless_partial(&mut self, root: &Path, since: SystemTime) {
        if self
            .watching
            .partial()
            .is_some_and(|partial| !partial.contains(root))
        {
            self.mark_partial_since(root, since);
        }
    }

    /// Marks `root` partial, its partial sweep looking back to `since`; a root
    /// that already is gets the earlier of the two. The partial sweep replaces
    /// the backstop sweep and takes over its look-back.
    fn mark_partial_since(&mut self, root: &Path, since: SystemTime) {
        let Some(partial) = self.watching.partial_mut() else {
            return;
        };
        if partial.roots.insert(root.to_path_buf()) {
            warn!(
                "a workspace root is only partially watched; some changes are found by a slow sweep"
            );
        }
        let since = self
            .take_backstop(root)
            .map_or(since, |backstop| backstop.min(since));
        self.plan_partial(root.to_path_buf(), since);
    }

    /// Runs `work` on the source on the blocking pool; `Ok(None)` when there
    /// is no source.
    async fn with_source<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut dyn EventSource) -> T + Send + 'static,
    ) -> Result<Option<T>> {
        let Some(source) = self.watching.source() else {
            return Ok(None);
        };
        let out = on_blocking_pool(BackgroundTask::FileWatch, move || {
            work(lock_std(&source).as_mut())
        })
        .await?;
        Ok(Some(out))
    }

    /// Applies watch changes on the blocking pool.
    async fn update_source(&self, ops: Vec<WatchOp>) -> std::result::Result<(), WatchError> {
        match self.with_source(move |source| source.update(ops)).await {
            Ok(Some(result)) => result,
            Ok(None) => Ok(()),
            Err(_) => Err(WatchError::Failed),
        }
    }

    /// Notes directories the source now watches.
    fn record_watched(&mut self, directories: impl IntoIterator<Item = PathBuf>) {
        if let Some(per_directory) = self.watching.per_directory_mut() {
            per_directory.watched.extend(directories);
        }
    }

    async fn watch_batch(&mut self, batch: Option<Enumerated>) {
        match batch {
            Some(Enumerated::Directories(directories)) => {
                self.watch_directories(directories).await;
            }
            Some(Enumerated::Unreadable(root)) => self.mark_partial(&root),
            Some(Enumerated::Finished(root)) => {
                if let Some(enumeration) = self
                    .watching
                    .per_directory_mut()
                    .and_then(|directories| directories.enumeration.as_mut())
                {
                    enumeration.finished.insert(root.clone());
                }
                self.plan_catch_up(&root);
            }
            None => self.end_enumeration().await,
        }
    }

    /// The channel closed: roots whose walk did not report `Finished` were not
    /// entirely watched, so they are partial and swept once.
    async fn end_enumeration(&mut self) {
        let Some(enumeration) = self.watching.take_enumeration() else {
            return;
        };
        let finished = enumeration.finish().await;
        for root in self.setup.roots.clone() {
            if finished.contains(&root) {
                continue;
            }
            debug!("a directory walk ended before its root was watched whole");
            self.mark_partial(&root);
            self.plan_catch_up(&root);
        }
    }

    /// Sweeps `root` for every registered connection: a change in a directory
    /// that had no watch yet raised no event. A connection that was swept
    /// before looks back only to the enumeration, and to what it still owes.
    fn plan_catch_up(&mut self, root: &Path) {
        let Some(enumerated) = self.watching.per_directory().map(|per_dir| per_dir.started) else {
            return;
        };
        let now = Instant::now();
        let covered_from = earlier_by(enumerated, REGISTERED_SLACK);
        for target in self.setup.fleet.targets() {
            if target.registry.is_empty() {
                continue;
            }
            let since = self
                .take_owed(target.id, root, covered_from)
                .unwrap_or_else(|| {
                    let since = enumerated.min(target.registry.started());
                    earlier_by(since, REGISTERED_SLACK)
                });
            self.plan_sweep(
                now,
                SweepPlan::registered(root.to_path_buf(), target.id, since),
            );
        }
    }

    /// Watches the directories not watched yet, where watches are one by one.
    async fn watch_directories(&mut self, directories: Vec<PathBuf>) {
        let Some(per_directory) = self.watching.per_directory() else {
            return;
        };
        let mut fresh: Vec<PathBuf> = directories
            .into_iter()
            .filter(|dir| is_watchable(dir) && !per_directory.watched.contains(dir))
            .collect();
        let room = per_directory
            .max_watched_dirs
            .saturating_sub(per_directory.watched.len());
        if fresh.len() > room {
            for dir in fresh.split_off(room) {
                self.mark_partial_around(&dir);
            }
        }
        for chunk in fresh.chunks(WATCH_BATCH) {
            let ops = chunk
                .iter()
                .map(|dir| WatchOp::NonRecursive(dir.clone()))
                .collect();
            let limit = match self.update_source(ops).await {
                Ok(()) => {
                    self.record_watched(chunk.iter().cloned());
                    false
                }
                Err(WatchError::Limit) => {
                    self.record_watched(chunk.iter().cloned());
                    true
                }
                Err(WatchError::Failed) => self.watch_singly(chunk).await,
            };
            if limit {
                for dir in chunk {
                    self.mark_partial_around(dir);
                }
                // Abandoning the enumeration leaves every root short of watches.
                if let Some(enumeration) = self.watching.take_enumeration() {
                    enumeration.finish().await;
                    for root in self.setup.roots.clone() {
                        self.mark_partial(&root);
                        self.plan_catch_up(&root);
                    }
                }
                return;
            }
        }
    }

    /// Watches the directories of a chunk the source failed on one by one, to
    /// find the ones it refused: those stay unwatched, to be asked for again,
    /// and make their root partial. Returns whether the system limit was hit.
    async fn watch_singly(&mut self, chunk: &[PathBuf]) -> bool {
        let dirs = chunk.to_vec();
        // A lone directory is the one that failed; asking again would only repeat it.
        let alone = dirs.len() == 1;
        let tried = self
            .with_source(move |source| {
                let mut outcomes = Vec::with_capacity(dirs.len());
                for dir in dirs {
                    let result = if alone {
                        Err(WatchError::Failed)
                    } else {
                        source.update(vec![WatchOp::NonRecursive(dir.clone())])
                    };
                    let limit = matches!(result, Err(WatchError::Limit));
                    let watch = if result.is_ok() {
                        SingleWatch::Watched
                    } else if std::fs::symlink_metadata(&dir).is_err() {
                        SingleWatch::Vanished
                    } else {
                        SingleWatch::Refused
                    };
                    outcomes.push((dir, watch));
                    if limit {
                        return (outcomes, true);
                    }
                }
                (outcomes, false)
            })
            .await;
        let Ok(Some((outcomes, limit))) = tried else {
            return false;
        };
        for (dir, watch) in outcomes {
            match watch {
                SingleWatch::Watched => self.record_watched([dir]),
                SingleWatch::Vanished => {}
                SingleWatch::Refused => {
                    debug!("a directory could not be watched; its root is swept instead");
                    self.mark_partial_around(&dir);
                }
            }
        }
        limit
    }

    async fn unwatch(&mut self, deleted: &[PathBuf]) {
        let Some(per_directory) = self.watching.per_directory_mut() else {
            return;
        };
        let gone: Vec<PathBuf> = deleted
            .iter()
            .flat_map(|path| {
                per_directory
                    .watched
                    .range(path.clone()..)
                    .take_while(move |dir| dir.starts_with(path))
                    .cloned()
            })
            .collect();
        if gone.is_empty() {
            return;
        }
        for dir in &gone {
            per_directory.watched.remove(dir);
        }
        let ops = gone.into_iter().map(WatchOp::Unwatch).collect();
        if self.update_source(ops).await.is_err() {
            debug!("could not unwatch removed directories");
        }
    }

    /// Starts or stops watching to match the registries, and plans the sweep
    /// of every connection that registered for the first time.
    async fn reconcile(&mut self) {
        let targets = self.setup.fleet.targets();
        let live: HashSet<ConnectionId> = targets.iter().map(|target| target.id).collect();
        self.couriers.retain(|id, _| live.contains(id));
        self.coverage.retain(|(id, _), _| live.contains(id));
        self.lapse_deletions.retain(|id, _| live.contains(id));
        self.plans.retain_mut(|(_, plan)| plan.retain_live(&live));
        let wanting: Vec<Target> = targets
            .into_iter()
            .filter(|target| !target.registry.is_empty())
            .collect();
        if wanting.is_empty() {
            self.stop_watching().await;
            return;
        }
        if matches!(self.watching, Watching::Stopped { .. }) {
            self.start_watching().await;
        }
        for target in wanting {
            self.courier(&target);
            if let Some(lapsed) = target.registry.take_lapse() {
                self.plan_lapsed(target.id, lapsed);
            }
            self.plan_first_sweeps(&target);
        }
    }

    /// Plans the first sweep of every root the connection was not swept for.
    fn plan_first_sweeps(&mut self, target: &Target) {
        let started = target.registry.started();
        let since = earlier_by(started, REGISTERED_SLACK);
        let now = Instant::now();
        let due = deadline_after(now, REGISTERED_DELAY);
        for root in self.setup.roots.clone() {
            let key = (target.id, root.clone());
            if matches!(
                self.coverage.get(&key),
                Some(RootCoverage::First | RootCoverage::Covered { .. })
            ) {
                continue;
            }
            self.coverage.insert(key, RootCoverage::First);
            self.plan_sweep(due, SweepPlan::registered(root, target.id, since));
        }
    }

    /// Makes up for the changes a server missed between unregistering its
    /// last watcher and registering again: what was pending then was dropped.
    fn plan_lapsed(&mut self, connection: ConnectionId, lapsed: SystemTime) {
        let from = earlier_by(lapsed, REGISTERED_SLACK);
        let due = Instant::now();
        let suspects = self.lapse_deletions.remove(&connection).unwrap_or_default();
        for root in self.setup.roots.clone() {
            let since = self.take_owed(connection, &root, from).unwrap_or(from);
            let plan = SweepPlan::lost(root, connection, since, suspects.clone());
            self.plan_sweep(due, plan);
        }
    }

    async fn start_watching(&mut self) {
        self.sink.set_roots(self.setup.roots.clone());
        let source = (self.setup.source)(self.sink.clone());
        self.last_flush = SystemTime::now();
        self.stop_sweeps = Arc::default();
        let roots = self.setup.roots.clone();
        let unreadable = match &mut self.watching {
            Watching::Stopped { unreadable } => std::mem::take(unreadable),
            Watching::SourceFailed { .. } | Watching::Active(_) => Unreadable::new(),
        };
        let Some(source) = source else {
            warn!("could not start the file watcher; changes are only found by a slow sweep");
            self.watching = Watching::SourceFailed {
                partial: Partial {
                    roots: roots.iter().cloned().collect(),
                    unreadable,
                },
            };
            for root in roots {
                self.plan_partial(root, self.mark());
            }
            self.mark_unreadable_partial();
            return;
        };
        self.setup.active.store(true, Ordering::Release);
        let mode = match self.setup.mode {
            WatchMode::Recursive => ModeState::Recursive,
            WatchMode::PerDirectory { max_watched_dirs } => ModeState::PerDirectory(PerDirectory {
                watched: BTreeSet::new(),
                max_watched_dirs,
                started: self.last_flush,
                enumeration: Some(Enumeration::start(roots.clone())),
            }),
        };
        let recursive = matches!(mode, ModeState::Recursive);
        let mut active = ActiveWatch::new(source, mode);
        active.partial.unreadable = unreadable;
        self.watching = Watching::Active(active);
        if recursive {
            for root in &roots {
                let ops = vec![WatchOp::Recursive(root.clone())];
                if self.update_source(ops).await.is_err() {
                    self.mark_partial(root);
                }
            }
        }
        self.mark_unreadable_partial();
        for root in roots {
            if self
                .watching
                .partial()
                .is_some_and(|partial| !partial.contains(&root))
            {
                self.plan_backstop(root, self.mark());
            }
        }
    }

    /// Marks partial each root that starts with unreadable directories, its
    /// sweep looking back to the earliest time one of them is unaccounted from.
    fn mark_unreadable_partial(&mut self) {
        let Some(partial) = self.watching.partial_mut() else {
            return;
        };
        let carried: Vec<(PathBuf, SystemTime)> = partial
            .unreadable
            .iter()
            .filter_map(|(root, gaps)| Some((root.clone(), gaps.earliest()?)))
            .collect();
        for (root, since) in carried {
            self.mark_partial_since(&root, since);
        }
    }

    async fn stop_watching(&mut self) {
        // A sweep that was already stopped has its debts recorded.
        let mut owed = self
            .running
            .as_ref()
            .filter(|running| !running.stop.load(Ordering::Relaxed))
            .map_or_default(|running| self.owed_if_stopped(&running.plan));
        self.setup.active.store(false, Ordering::Release);
        self.stop_sweeps.store(true, Ordering::Relaxed);
        let unreadable = match std::mem::replace(&mut self.watching, Watching::stopped()) {
            Watching::Stopped { unreadable } => unreadable,
            Watching::SourceFailed { partial } => partial.unreadable,
            Watching::Active(mut active) => {
                let unreadable = std::mem::take(&mut active.partial.unreadable);
                active.stop().await;
                unreadable
            }
        };
        self.watching = Watching::Stopped { unreadable };
        // A registration or lapse sweep that did not finish runs again when
        // the connection comes back, or is owed to its next sweep.
        for (_, mut plan) in std::mem::take(&mut self.plans) {
            self.keep_suspects(&mut plan);
            owed.extend(self.owed_if_stopped(&plan));
        }
        for (connection, root, since) in owed {
            self.owe(connection, root, since);
        }
    }

    /// What stopping leaves owed if `plan` does not finish. A backstop sweep
    /// names no connection, so each covered one is owed its look-back.
    fn owed_if_stopped(&self, plan: &SweepPlan) -> Vec<(ConnectionId, PathBuf, SystemTime)> {
        if plan.cause() != SweepCause::Backstop {
            return plan.owed_when_stopped();
        }
        self.coverage
            .iter()
            .filter(|((_, root), entry)| {
                root == plan.root() && matches!(entry, RootCoverage::Covered { .. })
            })
            .map(|((connection, root), _)| (*connection, root.clone(), plan.since()))
            .collect()
    }

    /// Keeps the suspected deletions of a recovery sweep that will not run for
    /// the connection it serves, to be told once it registers again.
    fn keep_suspects(&mut self, plan: &mut SweepPlan) {
        let Some((connection, suspects)) = plan.take_suspects() else {
            return;
        };
        if self
            .coverage
            .keys()
            .any(|(covered, _)| *covered == connection)
        {
            self.keep_lapse_deletions(connection, suspects);
        }
    }

    /// For a connection swept before, where its next sweep of `root` starts:
    /// `default`, or earlier if a stopped sweep still owes it; the debt is
    /// settled by planning that sweep.
    fn take_owed(
        &mut self,
        connection: ConnectionId,
        root: &Path,
        default: SystemTime,
    ) -> Option<SystemTime> {
        let Some(RootCoverage::Covered { owed }) =
            self.coverage.get_mut(&(connection, root.to_path_buf()))
        else {
            return None;
        };
        Some(owed.take().map_or(default, |owed| owed.min(default)))
    }

    /// Records that a stopped sweep left `connection` uninformed about `root`
    /// since `since`.
    fn owe(&mut self, connection: ConnectionId, root: PathBuf, since: SystemTime) {
        let key = (connection, root);
        match self.coverage.get(&key).copied() {
            Some(RootCoverage::First | RootCoverage::FirstOwed) => {
                self.coverage.insert(key, RootCoverage::FirstOwed);
            }
            Some(RootCoverage::Covered { owed }) => {
                let owed = owed.map_or(since, |owed| owed.min(since));
                self.coverage
                    .insert(key, RootCoverage::Covered { owed: Some(owed) });
            }
            None => {}
        }
    }

    async fn shutdown(mut self) {
        self.stop_watching().await;
        if let Some(running) = self.running.take()
            && let Err(failed) = running.task.await
            && let Some(panic) = PanicMessage::from_join_error(failed)
        {
            error!(%panic, "a file sweep panicked");
        }
        self.couriers.clear();
        let drained = async { while self.deliveries.join_next().await.is_some() {} };
        if timeout(DELIVERY_SHUTDOWN, drained).await.is_err() {
            self.deliveries.abort_all();
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // Also on a panic: no walk may outlive the engine.
        self.stop_sweeps.store(true, Ordering::Relaxed);
        self.setup.active.store(false, Ordering::Release);
    }
}

/// A running watcher: the task and the token that stops it.
#[derive(Debug)]
pub struct FileWatchHandle {
    stop: CancellationToken,
    task: JoinHandle<()>,
}

fn spawn_engine(
    setup: Setup,
    requests: mpsc::Receiver<FlushRequest>,
    stop: CancellationToken,
) -> FileWatchHandle {
    let requests = Arc::new(Mutex::new(requests));
    let token = stop.clone();
    let task = tokio::spawn(async move {
        supervise(
            BackgroundTask::FileWatch,
            || {
                let (setup, requests, token) =
                    (setup.clone(), Arc::clone(&requests), token.clone());
                async move {
                    let mut requests = requests.lock().await;
                    Engine::new(setup).run(&mut requests, token).await;
                }
            },
            &token,
            RESTART,
        )
        .await;
    });
    FileWatchHandle { stop, task }
}

/// File watching before the translator it serves exists: the signal the
/// connections raise and the flush a request waits for, both of which the
/// translator is built with, and the queue [`spawn_file_watch`] starts the
/// watcher on.
#[derive(Debug)]
pub struct PreparedWatch {
    signal: WatchSignal,
    requests: mpsc::Receiver<FlushRequest>,
    active: Arc<AtomicBool>,
    wiring: FileWatchWiring,
}

impl PreparedWatch {
    /// The signal every connection raises when it wants file changes.
    pub(crate) const fn signal(&self) -> &WatchSignal {
        &self.signal
    }

    /// What the translator is built with to turn file watching on.
    pub(crate) fn wiring(&self) -> FileWatchWiring {
        self.wiring.clone()
    }
}

/// What a server's spawns need to record the files before the server starts,
/// for the first sweeps of its connections.
pub fn baseline_setup() -> BaselineSetup {
    BaselineSetup::new(baseline::probe)
}

/// Creates the parts of file watching a translator is built with.
pub fn prepare_file_watch() -> PreparedWatch {
    let signal = WatchSignal::default();
    let (requests, received) = mpsc::channel(FLUSH_QUEUE);
    let active = Arc::<AtomicBool>::default();
    let flush = Arc::new(FileWatchFlush {
        requests,
        active: Arc::clone(&active),
    });
    PreparedWatch {
        wiring: FileWatchWiring::new(signal.clone(), flush),
        signal,
        requests: received,
        active,
    }
}

/// Starts reporting file changes, until `cancel` fires or the handle is
/// stopped. `watch` comes from [`prepare_file_watch`], and `translator` must
/// have been built with its [`PreparedWatch::wiring`].
pub fn spawn_file_watch(
    translator: &Arc<Translator>,
    watch: PreparedWatch,
    cancel: &CancellationToken,
) -> FileWatchHandle {
    let PreparedWatch {
        signal,
        requests: received,
        active,
        wiring: _,
    } = watch;
    let setup = Setup {
        fleet: Arc::new(TranslatorFleet(Arc::clone(translator))),
        signal,
        source: Arc::new(|sink| match NotifySource::start(sink) {
            Ok(source) => Some(Box::new(source) as Box<dyn EventSource>),
            Err(error) => {
                debug!(error = %error, "could not create a file watcher");
                None
            }
        }),
        roots: outermost(translator.canonical_roots()),
        mode: WatchMode::of_platform(),
        backstop: cfg!(target_os = "macos").then_some(BACKSTOP_PERIOD),
        active,
    };
    spawn_engine(setup, received, cancel.child_token())
}

/// Stops the watcher and waits until its event threads, sweeps and deliveries
/// are gone.
pub async fn stop_file_watch(handle: FileWatchHandle) {
    handle.stop.cancel();
    if let Err(failed) = handle.task.await
        && let Some(panic) = PanicMessage::from_join_error(failed)
    {
        error!(%panic, "file watching panicked");
    }
}

#[cfg(test)]
mod tests;
