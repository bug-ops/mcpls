//! The state of the workspace files just before a language server starts, so
//! the catch-up sweep of its first file-watch registration does not send what
//! the server's own enumeration reads anyway.
//!
//! A [`WatchBaseline`] is made by a [`BaselineProbe`] before the child is
//! spawned and kept by the connection's registry until its first sweeps have
//! finished or [`BASELINE_TTL`] passes. A file is skipped only when its
//! [`Fingerprint`] equals the recorded one; any difference sends it as before.

use std::collections::HashMap;
use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use crate::bridge::WorkspaceRoots;
use crate::util::lock_std;

/// Longest the probe walks the workspace; past it there is no baseline.
pub const BASELINE_BUDGET: Duration = Duration::from_secs(1);

/// Longest the spawn waits for the probe: its own budget plus the time to
/// notice it, so a walk stuck on a hung mount cannot hold the spawn.
pub const BASELINE_DEADLINE: Duration = Duration::from_millis(1500);

/// Wait after a probe that recorded something, before the server is spawned:
/// a write in the same clock tick as its fingerprint then happened before the
/// spawn, and the server reads it.
pub const BASELINE_SETTLE: Duration = Duration::from_millis(50);

/// How long a connection's registry keeps its baseline at most.
pub const BASELINE_TTL: Duration = Duration::from_secs(60);

/// A time with the sub-second part kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    secs: i64,
    nanos: i64,
}

/// What identifies a file's content and place to the second decimal of a clock
/// tick: device, inode, size, modification and change time.
///
/// Built only from [`Metadata`], and only where both times have a sub-second
/// part; a file with a whole-second time has none, as that clock cannot tell
/// two writes apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fingerprint {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: Stamp,
    ctime: Stamp,
}

impl Fingerprint {
    /// The fingerprint of `metadata`, or `None` where it cannot tell a rewrite
    /// from the recorded state: no change time on this platform, or a
    /// whole-second modification or change time.
    #[cfg(unix)]
    #[must_use]
    pub fn of(metadata: &Metadata) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;

        if metadata.mtime_nsec() == 0 || metadata.ctime_nsec() == 0 {
            return None;
        }
        Some(Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
            size: metadata.size(),
            mtime: Stamp {
                secs: metadata.mtime(),
                nanos: metadata.mtime_nsec(),
            },
            ctime: Stamp {
                secs: metadata.ctime(),
                nanos: metadata.ctime_nsec(),
            },
        })
    }

    /// No change time is available here, so nothing is ever skipped.
    #[cfg(not(unix))]
    #[must_use]
    pub const fn of(_metadata: &Metadata) -> Option<Self> {
        None
    }
}

/// The fingerprints of the recently modified files of a workspace, as they
/// were just before a server started.
#[derive(Debug, Default)]
pub struct WatchBaseline {
    entries: HashMap<PathBuf, Fingerprint>,
}

impl WatchBaseline {
    /// A baseline of `entries`.
    #[must_use]
    pub const fn new(entries: HashMap<PathBuf, Fingerprint>) -> Self {
        Self { entries }
    }

    /// Whether nothing was recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Whether `path` has exactly the recorded fingerprint, so a server that
    /// read the tree after the probe already knows its state.
    #[must_use]
    pub fn unchanged(&self, path: &Path, current: Option<&Fingerprint>) -> bool {
        current.is_some_and(|current| self.entries.get(path) == Some(current))
    }
}

/// Records the baseline of a workspace's files; blocks. `None` exactly when the
/// walk passed its bounds: the workspace is too large to record.
pub type BaselineProbe = fn(&WorkspaceRoots) -> Option<WatchBaseline>;

/// Whether an earlier connection of the same server registered watchers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PriorConnection {
    /// No connection yet.
    None,
    /// It registered a watcher.
    Registered,
    /// It never did, so the server does not ask for file watching.
    NeverRegistered,
}

/// Set by a connection's registry on its first accepted registration.
pub type RegisteredFlag = Arc<AtomicBool>;

/// Whether the latest connection of one server registered, shared by its
/// respawns and restarts; it outlives that connection's registry.
#[derive(Debug, Default)]
pub struct SpawnHistory {
    latest: StdMutex<Option<RegisteredFlag>>,
    too_large: AtomicBool,
}

impl SpawnHistory {
    fn prior(&self) -> PriorConnection {
        lock_std(&self.latest)
            .as_ref()
            .map_or(PriorConnection::None, |flag| {
                if flag.load(Ordering::Acquire) {
                    PriorConnection::Registered
                } else {
                    PriorConnection::NeverRegistered
                }
            })
    }

    /// Whether the next spawn gets a baseline: not when the previous
    /// connection of this server never registered a watcher, and not once a
    /// probe found the workspace too large (it is not probed again for this
    /// server).
    #[must_use]
    pub fn wants_baseline(&self) -> bool {
        !self.too_large.load(Ordering::Acquire) && self.prior() != PriorConnection::NeverRegistered
    }

    /// Notes that the workspace passed the probe's bounds or time.
    pub fn mark_too_large(&self) {
        self.too_large.store(true, Ordering::Release);
    }

    /// Starts the record of a connection about to spawn; its registry sets the
    /// returned flag on its first registration.
    #[must_use]
    pub fn record(&self) -> RegisteredFlag {
        let flag = RegisteredFlag::default();
        *lock_std(&self.latest) = Some(Arc::clone(&flag));
        flag
    }
}

/// What a server's spawns need to make baselines.
#[derive(Debug, Clone)]
pub struct BaselineSetup {
    probe: BaselineProbe,
    history: Arc<SpawnHistory>,
}

impl BaselineSetup {
    /// A setup probing with `probe`, with a history of its own.
    #[must_use]
    pub fn new(probe: BaselineProbe) -> Self {
        Self {
            probe,
            history: Arc::default(),
        }
    }

    /// The probe.
    #[must_use]
    pub const fn probe(&self) -> BaselineProbe {
        self.probe
    }

    /// The history shared by every spawn of the server.
    #[must_use]
    pub const fn history(&self) -> &Arc<SpawnHistory> {
        &self.history
    }
}
