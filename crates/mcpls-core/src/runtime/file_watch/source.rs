//! Where file system events come from: the OS watcher behind [`EventSource`],
//! the fixed skip rules, and the bounded hand-off from the event thread.

use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use notify::event::{CreateKind, ModifyKind, RemoveKind, RenameMode};
use notify::{Config, Event, EventKind, EventKindMask, PathOp, RecommendedWatcher, Watcher as _};
use tokio::sync::mpsc;
use tracing::debug;

use crate::util::{Flag, FlagSet, lock_std};

/// Events waiting between the event thread and the watcher task.
pub const EVENT_QUEUE_CAPACITY: usize = 8192;

/// How long a test waits for an event of the real source. A loaded machine
/// delivers late (`FSEvents`: 92 s seen) or never, which no deadline covers
/// (#1141).
#[cfg(test)]
pub const OS_DELIVERY_DEADLINE: std::time::Duration = std::time::Duration::from_mins(3);

/// Directories never entered nor reported.
const SKIPPED_NAMES: [&str; 6] = [".git", ".hg", ".svn", ".jj", "target", "__pycache__"];

/// The package directory whose entries are reported but never entered.
const PACKAGE_DIR: &str = "node_modules";

/// One thing an event can say happened to a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventFlag {
    Create,
    Modify,
    Remove,
    RenameFrom,
    RenameTo,
    Folder,
}

impl Flag for EventFlag {
    fn bit(self) -> u8 {
        match self {
            Self::Create => 1,
            Self::Modify => 1 << 1,
            Self::Remove => 1 << 2,
            Self::RenameFrom => 1 << 3,
            Self::RenameTo => 1 << 4,
            Self::Folder => 1 << 5,
        }
    }
}

/// What an event says happened to a path.
pub type EventHint = FlagSet<EventFlag>;

/// One thing the event thread hands over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RawEvent {
    /// A path inside a watched root.
    Path(PathBuf, EventHint),
    /// Events were lost below `0`, or everywhere.
    Rescan(Option<PathBuf>),
}

/// Whether `relative`, a path below a watched root, is never reported.
pub fn is_skipped(relative: &Path) -> bool {
    let mut after_packages: Option<usize> = None;
    for component in relative.components() {
        let Component::Normal(name) = component else {
            continue;
        };
        if let Some(depth) = &mut after_packages {
            *depth = depth.saturating_add(1);
            if *depth > 1 {
                return true;
            }
        }
        if SKIPPED_NAMES.iter().any(|skipped| name == *skipped) {
            return true;
        }
        if after_packages.is_none() && name == PACKAGE_DIR {
            after_packages = Some(0);
        }
    }
    false
}

/// Whether a walk lists the directory at `relative` but does not enter it.
pub fn is_package_dir(relative: &Path) -> bool {
    relative.file_name().is_some_and(|name| name == PACKAGE_DIR)
}

/// The receiving side of the event thread: filtered, bounded, non-blocking.
#[derive(Debug, Clone)]
pub struct EventSink {
    roots: Arc<StdMutex<Vec<PathBuf>>>,
    events: mpsc::Sender<RawEvent>,
    overflow: Arc<AtomicBool>,
}

/// The task's end of an [`EventSink`].
#[derive(Debug)]
pub struct EventQueue {
    pub events: mpsc::Receiver<RawEvent>,
    overflow: Arc<AtomicBool>,
}

impl EventQueue {
    /// Whether events were dropped since the last call.
    pub fn take_overflow(&self) -> bool {
        self.overflow.swap(false, Ordering::AcqRel)
    }
}

/// A connected sink and queue holding at most `capacity` events. A loss only
/// happens while the queue is full, so the task wakes for it anyway.
pub fn event_channel(capacity: usize) -> (EventSink, EventQueue) {
    let (tx, rx) = mpsc::channel(capacity);
    let overflow = Arc::new(AtomicBool::new(false));
    (
        EventSink {
            roots: Arc::default(),
            events: tx,
            overflow: Arc::clone(&overflow),
        },
        EventQueue {
            events: rx,
            overflow,
        },
    )
}

impl EventSink {
    /// Replaces the roots paths are accepted under.
    pub fn set_roots(&self, roots: Vec<PathBuf>) {
        *lock_std(&self.roots) = roots;
    }

    /// Queues `path` if it lies under a root and is not skipped.
    pub fn path(&self, path: PathBuf, hint: EventHint) {
        let accepted = lock_std(&self.roots).iter().any(|root| {
            path.strip_prefix(root)
                .is_ok_and(|relative| !relative.as_os_str().is_empty() && !is_skipped(relative))
        });
        if accepted {
            self.send(RawEvent::Path(path, hint));
        }
    }

    /// Queues the loss of events below `path`, or everywhere.
    pub fn rescan(&self, path: Option<PathBuf>) {
        self.send(RawEvent::Rescan(path));
    }

    fn send(&self, event: RawEvent) {
        if self.events.try_send(event).is_err() {
            self.overflow.store(true, Ordering::Release);
        }
    }
}

/// Classifies one `notify` event into `sink`.
fn forward(sink: &EventSink, event: Event) {
    if event.need_rescan() {
        if event.paths.is_empty() {
            sink.rescan(None);
        }
        for path in event.paths {
            sink.rescan(Some(path));
        }
        return;
    }
    let folder = |is_folder: bool| {
        if is_folder {
            EventHint::of(EventFlag::Folder)
        } else {
            EventHint::default()
        }
    };
    let hint = match event.kind {
        EventKind::Access(_) => return,
        EventKind::Create(kind) => {
            EventHint::of(EventFlag::Create).union(folder(kind == CreateKind::Folder))
        }
        EventKind::Remove(kind) => {
            EventHint::of(EventFlag::Remove).union(folder(kind == RemoveKind::Folder))
        }
        EventKind::Modify(ModifyKind::Name(mode)) => match mode {
            RenameMode::From => EventHint::of(EventFlag::RenameFrom),
            RenameMode::To => EventHint::of(EventFlag::RenameTo),
            RenameMode::Both => {
                let mut paths = event.paths.into_iter();
                if let Some(from) = paths.next() {
                    sink.path(from, EventHint::of(EventFlag::RenameFrom));
                }
                for to in paths {
                    sink.path(to, EventHint::of(EventFlag::RenameTo));
                }
                return;
            }
            RenameMode::Any | RenameMode::Other => {
                EventHint::of(EventFlag::RenameFrom).with(EventFlag::RenameTo)
            }
        },
        EventKind::Modify(_) | EventKind::Any | EventKind::Other => {
            EventHint::of(EventFlag::Modify)
        }
    };
    for path in event.paths {
        sink.path(path, hint);
    }
}

/// How a path is watched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchOp {
    /// The directory and everything below it.
    Recursive(PathBuf),
    /// The directory and its immediate entries.
    NonRecursive(PathBuf),
    /// No longer watched.
    Unwatch(PathBuf),
}

/// Why a batch of watch changes was not applied whole.
#[derive(Debug)]
pub enum WatchError {
    /// The system has no watches left.
    Limit,
    /// Some other operation failed; the rest were applied.
    Failed,
}

/// A source of events whose watched paths can be changed; dropping it stops it.
pub trait EventSource: Send {
    /// Applies `ops` in order, stopping early only at [`WatchError::Limit`].
    fn update(&mut self, ops: Vec<WatchOp>) -> Result<(), WatchError>;
}

/// The operating system's native event source.
pub struct NotifySource(RecommendedWatcher);

impl NotifySource {
    /// Starts a source reporting into `sink`.
    pub fn start(sink: EventSink) -> notify::Result<Self> {
        let config = Config::default()
            .with_follow_symlinks(false)
            .with_fsevent_latency(std::time::Duration::ZERO)
            .with_event_kinds(EventKindMask::CORE);
        let handler = move |event: notify::Result<Event>| match event {
            Ok(event) => forward(&sink, event),
            Err(error) => {
                debug!(error = %error, "file watcher reported an error");
                sink.rescan(None);
            }
        };
        RecommendedWatcher::new(handler, config).map(Self)
    }
}

impl EventSource for NotifySource {
    fn update(&mut self, ops: Vec<WatchOp>) -> Result<(), WatchError> {
        // Unwatching a path the system already dropped is not a failure.
        let mut batch = Vec::with_capacity(ops.len());
        for op in ops {
            match op {
                WatchOp::Recursive(path) => batch.push(PathOp::watch_recursive(path)),
                WatchOp::NonRecursive(path) => batch.push(PathOp::watch_non_recursive(path)),
                WatchOp::Unwatch(path) => {
                    if let Err(error) = self.0.unwatch(&path) {
                        debug!(error = %error, "could not unwatch a directory");
                    }
                }
            }
        }
        let mut outcome = Ok(());
        while !batch.is_empty() {
            let Err(error) = self.0.update_paths(std::mem::take(&mut batch)) else {
                break;
            };
            debug!(error = %error.source, "could not watch a directory");
            if is_watch_limit(&error.source) {
                return Err(WatchError::Limit);
            }
            // One vanished directory must not drop the rest of the batch.
            outcome = Err(WatchError::Failed);
            batch = error.remaining;
        }
        outcome
    }
}

fn is_watch_limit(error: &notify::Error) -> bool {
    match &error.kind {
        notify::ErrorKind::MaxFilesWatch => true,
        notify::ErrorKind::Io(io) => io.kind() == std::io::ErrorKind::StorageFull,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_output_and_package_contents_are_skipped() {
        for skipped in [
            ".git",
            ".git/index",
            "a/target/debug",
            "node_modules/pkg/index.js",
            "a/node_modules/@scope/pkg",
            "node_modules/pkg/node_modules",
        ] {
            assert!(is_skipped(Path::new(skipped)), "{skipped}");
        }
        for reported in [
            "node_modules",
            "node_modules/pkg",
            "src/targets.rs",
            "build/compile_commands.json",
        ] {
            assert!(!is_skipped(Path::new(reported)), "{reported}");
        }
    }

    #[test]
    fn only_paths_below_a_root_reach_the_queue() {
        let (sink, mut queue) = event_channel(4);
        sink.set_roots(vec![PathBuf::from("/ws")]);

        sink.path(PathBuf::from("/ws"), EventHint::of(EventFlag::Modify));
        sink.path(PathBuf::from("/other/a"), EventHint::of(EventFlag::Modify));
        sink.path(
            PathBuf::from("/ws/.git/a"),
            EventHint::of(EventFlag::Modify),
        );
        sink.path(PathBuf::from("/ws/a"), EventHint::of(EventFlag::Create));

        assert_eq!(
            queue.events.try_recv().ok(),
            Some(RawEvent::Path(
                PathBuf::from("/ws/a"),
                EventHint::of(EventFlag::Create)
            ))
        );
        assert!(queue.events.try_recv().is_err());
    }

    #[test]
    fn a_full_queue_records_the_overflow() {
        let (sink, queue) = event_channel(1);
        sink.rescan(None);
        assert!(!queue.take_overflow());

        sink.rescan(None);

        assert!(queue.take_overflow());
        assert!(!queue.take_overflow());
    }

    /// The real backend: each change arrives, and a skipped directory gets
    /// no watch of its own.
    #[tokio::test]
    async fn the_native_source_reports_create_modify_delete_and_a_move() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        std::fs::create_dir(root.join("old")).unwrap();
        let (sink, mut queue) = event_channel(EVENT_QUEUE_CAPACITY);
        sink.set_roots(vec![root.clone()]);
        let mut source = NotifySource::start(sink).unwrap();
        let ops = if cfg!(target_os = "linux") {
            vec![
                WatchOp::NonRecursive(root.clone()),
                WatchOp::NonRecursive(root.join("old")),
            ]
        } else {
            vec![WatchOp::Recursive(root.clone())]
        };
        source.update(ops).unwrap();
        let file = root.join("a.fk");

        std::fs::write(&file, "one").unwrap();
        wait_for(&mut queue, &file).await;
        std::fs::write(&file, "one two").unwrap();
        wait_for(&mut queue, &file).await;
        std::fs::remove_file(&file).unwrap();
        wait_for(&mut queue, &file).await;
        std::fs::rename(root.join("old"), root.join("moved")).unwrap();
        wait_for(&mut queue, &root.join("moved")).await;
    }

    async fn wait_for(queue: &mut EventQueue, path: &Path) {
        let found = async {
            while let Some(event) = queue.events.recv().await {
                if matches!(&event, RawEvent::Path(seen, _) if seen == path) {
                    return true;
                }
            }
            false
        };
        let found = tokio::time::timeout(OS_DELIVERY_DEADLINE, found).await;
        assert_eq!(found, Ok(true), "no event for {}", path.display());
    }
}
