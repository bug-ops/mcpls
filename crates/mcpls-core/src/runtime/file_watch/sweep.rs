//! Sweeps: the walk that finds what changed while events could not tell,
//! after a loss, for a first registration or under a partially watched root.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use tracing::debug;

use super::aggregate::{ChangeKind, Found, Observed, Reading, observe, walk};
use crate::lsp::ConnectionId;

/// Most entries one sweep visits.
pub const MAX_SWEPT_ENTRIES: usize = 100_000;

/// Most path bytes one sweep visits, so a very deep tree is cut by size as well
/// as by count.
pub const MAX_SWEPT_PATH_BYTES: usize = 32 * 1024 * 1024;

/// Why a sweep runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SweepCause {
    /// The system lost events.
    Rescan,
    /// A notification could not be delivered.
    Lost,
    /// A server registered its first watchers.
    Registered,
    /// A root is not watched whole.
    Partial,
    /// The listing of a directory that appeared was cut short; sweeps that
    /// directory only, once.
    Cut,
}

impl SweepCause {
    /// Whether files already reported with the same modification time are
    /// left out: not when the receiver may never have been told of them.
    const fn deduplicates(self) -> bool {
        matches!(self, Self::Rescan | Self::Partial | Self::Cut)
    }

    /// Whether a sweep stopped before it ran or finished leaves its span owed
    /// to the connections it served.
    pub const fn owes_when_stopped(self) -> bool {
        matches!(self, Self::Registered | Self::Lost)
    }

    /// Whether known files that are gone are reported as deleted: after a
    /// loss, and where events may never come.
    const fn recovers_deletions(self) -> bool {
        matches!(self, Self::Rescan | Self::Lost | Self::Partial)
    }
}

/// The connections a [`SweepCause::Registered`] sweep serves, each with the
/// time its own news starts. Only [`SweepPlan::registered`] builds one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RegisteredSince(HashMap<ConnectionId, SystemTime>);

impl RegisteredSince {
    pub fn iter(&self) -> impl Iterator<Item = (ConnectionId, SystemTime)> {
        self.0
            .iter()
            .map(|(connection, since)| (*connection, *since))
    }

    #[cfg(test)]
    pub fn get(&self, connection: ConnectionId) -> Option<SystemTime> {
        self.0.get(&connection).copied()
    }

    fn merge(&mut self, other: Self) {
        for (connection, since) in other.0 {
            self.0
                .entry(connection)
                .and_modify(|known| *known = (*known).min(since))
                .or_insert(since);
        }
    }
}

/// Who a sweep tells.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Audience {
    /// Every connection that wants the changes.
    All,
    One(ConnectionId),
    /// Each connection with its own start; see [`SweepPlan::registered`].
    Each(RegisteredSince),
}

impl Audience {
    /// Whether sweeps for the two can be one walk.
    fn merges_with(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::All, Self::All) | (Self::Each(_), Self::Each(_)) => true,
            (Self::One(a), Self::One(b)) => a == b,
            _ => false,
        }
    }

    /// Drops the connections not in `live`; `false` when no one is left.
    pub fn retain_live(&mut self, live: &HashSet<ConnectionId>) -> bool {
        match self {
            Self::All => true,
            Self::One(connection) => live.contains(connection),
            Self::Each(each) => {
                each.0.retain(|connection, _| live.contains(connection));
                !each.0.is_empty()
            }
        }
    }
}

/// What one sweep looks at.
#[derive(Debug)]
pub struct SweepPlan {
    pub cause: SweepCause,
    pub root: PathBuf,
    pub audience: Audience,
    /// Files modified before this are not news; for [`Audience::Each`] the
    /// earliest of its starts.
    pub since: SystemTime,
    /// Paths whose deletion may have gone untold, checked besides the known.
    pub suspects: Vec<PathBuf>,
    /// Files already reported, with the modification time they had.
    pub already: BTreeMap<PathBuf, SystemTime>,
}

impl SweepPlan {
    pub const fn new(
        cause: SweepCause,
        root: PathBuf,
        audience: Audience,
        since: SystemTime,
    ) -> Self {
        Self {
            cause,
            root,
            audience,
            since,
            suspects: Vec::new(),
            already: BTreeMap::new(),
        }
    }

    /// The first sweep of `root` for `connection`, which looks back to `since`.
    pub fn registered(root: PathBuf, connection: ConnectionId, since: SystemTime) -> Self {
        let each = RegisteredSince(HashMap::from([(connection, since)]));
        Self::new(SweepCause::Registered, root, Audience::Each(each), since)
    }

    /// Whether `other` asks for the same walk.
    pub fn absorbs(&self, other: &Self) -> bool {
        self.cause == other.cause
            && self.root == other.root
            && self.audience.merges_with(&other.audience)
    }

    /// Folds `other`, which [`Self::absorbs`], into this plan.
    pub fn absorb(&mut self, other: Self) {
        self.since = self.since.min(other.since);
        if let (Audience::Each(mine), Audience::Each(theirs)) = (&mut self.audience, other.audience)
        {
            mine.merge(theirs);
        }
        self.suspects.extend(other.suspects);
        self.suspects.truncate(super::MAX_SCANNED_FILES);
        for (path, modified) in other.already {
            if self.already.len() >= super::MAX_SCANNED_FILES {
                break;
            }
            self.already.entry(path).or_insert(modified);
        }
    }

    /// Each connection to tell, `None` standing for every one, with the time
    /// its news starts.
    pub fn recipients(&self) -> Vec<(Option<ConnectionId>, SystemTime)> {
        match &self.audience {
            Audience::All => vec![(None, self.since)],
            Audience::One(connection) => vec![(Some(*connection), self.since)],
            Audience::Each(each) => each
                .iter()
                .map(|(connection, since)| (Some(connection), since))
                .collect(),
        }
    }

    /// When the news of `connection` starts, if it is told by this sweep
    /// specifically.
    #[cfg(test)]
    pub fn since_of(&self, connection: ConnectionId) -> Option<SystemTime> {
        match &self.audience {
            Audience::All => None,
            Audience::One(only) => (*only == connection).then_some(self.since),
            Audience::Each(each) => each.get(connection),
        }
    }
}

/// Whether a sweep reached everything below its root.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SweepCoverage {
    #[default]
    Complete,
    /// The entry limit cut it short.
    Truncated,
    /// Some directory could not be read, so what lies below it was not seen.
    Unreadable,
    /// The watch was stopped under it.
    Stopped,
}

/// A file a sweep found that is news to some connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Present {
    pub path: PathBuf,
    pub modified: SystemTime,
    pub created: Option<SystemTime>,
}

impl Present {
    /// What the file is to a connection whose news starts at `since`.
    pub fn kind(&self, cause: SweepCause, since: SystemTime) -> ChangeKind {
        // Everything under a directory that appeared is new there.
        if cause == SweepCause::Cut || self.created.is_some_and(|created| created >= since) {
            ChangeKind::Created
        } else {
            ChangeKind::Changed
        }
    }
}

/// What a sweep found.
#[derive(Debug, Default)]
pub struct SweepOutcome {
    /// Files that are there and modified since the earliest start.
    pub present: Vec<Present>,
    /// Files that are gone.
    pub vanished: Vec<PathBuf>,
    /// Every directory visited, to be watched where watches are per directory.
    pub directories: Vec<PathBuf>,
    pub coverage: SweepCoverage,
}

/// Runs `plan` over the file system below the workspace root `within`;
/// blocks. `known` holds the modification times already reported, and `stop`
/// ends the walk early.
pub fn sweep(
    plan: &SweepPlan,
    within: &Path,
    known: &BTreeMap<PathBuf, SystemTime>,
    stop: &Arc<AtomicBool>,
) -> SweepOutcome {
    sweep_at_most(plan, within, known, stop, MAX_SWEPT_ENTRIES)
}

fn sweep_at_most(
    plan: &SweepPlan,
    within: &Path,
    known: &BTreeMap<PathBuf, SystemTime>,
    stop: &Arc<AtomicBool>,
    entries: usize,
) -> SweepOutcome {
    let mut outcome = SweepOutcome::default();
    let mut visited = 0_usize;
    let mut path_bytes = 0_usize;
    let deduplicates = matches!(plan.audience, Audience::All) && plan.cause.deduplicates();
    let reading = walk(within, &plan.root, |found| {
        if stop.load(Ordering::Relaxed) {
            return ControlFlow::Break(());
        }
        visited = visited.saturating_add(1);
        path_bytes = path_bytes.saturating_add(found.path().as_os_str().len());
        if visited > entries || path_bytes > MAX_SWEPT_PATH_BYTES {
            debug!("sweep truncated at its entry limit");
            outcome.coverage = SweepCoverage::Truncated;
            return ControlFlow::Break(());
        }
        let (path, modified, created) = match found {
            Found::Dir(path) => {
                outcome.directories.push(path);
                return ControlFlow::Continue(());
            }
            Found::File {
                path,
                modified,
                created,
            } => (path, modified, created),
        };
        if modified < plan.since
            || plan.already.get(&path) == Some(&modified)
            // A single receiver may never have been told of any of them.
            || (deduplicates && known.get(&path) == Some(&modified))
        {
            return ControlFlow::Continue(());
        }
        outcome.present.push(Present {
            path,
            modified,
            created,
        });
        ControlFlow::Continue(())
    });
    if reading == Reading::Unreadable && outcome.coverage == SweepCoverage::Complete {
        debug!("sweep could not read some entries");
        outcome.coverage = SweepCoverage::Unreadable;
    }
    if plan.cause.recovers_deletions() {
        let below = known.keys().filter(|path| path.starts_with(&plan.root));
        let suspects = plan
            .suspects
            .iter()
            .filter(|path| path.starts_with(&plan.root) && !known.contains_key(*path));
        outcome.vanished = below
            .chain(suspects)
            .filter(|path| !stop.load(Ordering::Relaxed) && observe(path) == Observed::Absent)
            .cloned()
            .collect();
    }
    if stop.load(Ordering::Relaxed) {
        outcome.coverage = SweepCoverage::Stopped;
    }
    outcome
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn plan(root: &std::path::Path, cause: SweepCause, since: SystemTime) -> SweepPlan {
        SweepPlan::new(cause, root.to_path_buf(), Audience::All, since)
    }

    #[test]
    fn a_sweep_reports_news_deletions_and_skips_what_it_already_told() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("same"), "x").unwrap();
        std::fs::write(root.join("new"), "x").unwrap();
        std::fs::create_dir(root.join("target")).unwrap();
        std::fs::write(root.join("target/built"), "x").unwrap();
        let modified = std::fs::metadata(root.join("same"))
            .unwrap()
            .modified()
            .unwrap();
        let known = BTreeMap::from([(root.join("same"), modified), (root.join("gone"), modified)]);
        let since = modified.checked_sub(Duration::from_hours(1)).unwrap();
        let stop = Arc::default();

        let rescan = sweep(&plan(root, SweepCause::Rescan, since), root, &known, &stop);

        let present: Vec<_> = rescan
            .present
            .iter()
            .map(|found| found.path.clone())
            .collect();
        assert_eq!(present, [root.join("new")]);
        assert_eq!(rescan.vanished, [root.join("gone")]);

        let registered = sweep(
            &plan(root, SweepCause::Registered, since),
            root,
            &known,
            &stop,
        );
        assert_eq!(registered.present.len(), 2);
        assert_eq!(registered.vanished, Vec::<PathBuf>::new());
    }

    #[test]
    fn files_older_than_the_mark_are_not_news() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("old"), "x").unwrap();
        let later = SystemTime::now()
            .checked_add(Duration::from_hours(1))
            .unwrap();

        let outcome = sweep(
            &plan(dir.path(), SweepCause::Lost, later),
            dir.path(),
            &BTreeMap::new(),
            &Arc::default(),
        );

        assert_eq!(outcome.present.len(), 0);
    }

    #[test]
    fn a_sweep_stops_at_its_entry_limit() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a", "b", "c"] {
            std::fs::write(dir.path().join(name), "x").unwrap();
        }
        let everything = plan(dir.path(), SweepCause::Lost, SystemTime::UNIX_EPOCH);

        let run = |entries| {
            let outcome = sweep_at_most(
                &everything,
                dir.path(),
                &BTreeMap::new(),
                &Arc::default(),
                entries,
            );
            (outcome.present.len(), outcome.coverage)
        };

        assert_eq!(run(2), (2, SweepCoverage::Truncated));
        assert_eq!(run(3), (3, SweepCoverage::Complete));
    }

    /// News starts at the mark itself; a file born before it was changed, one
    /// born after it was created.
    #[test]
    fn the_mark_separates_old_changed_and_created_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        std::fs::write(&path, "x").unwrap();
        let hour = Duration::from_hours(1);
        let born = SystemTime::now();
        let modified = born.checked_add(hour * 2).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let metadata = std::fs::metadata(&path).unwrap();
        let modified = metadata.modified().unwrap();
        let kinds = |since| -> Vec<ChangeKind> {
            let plan = plan(dir.path(), SweepCause::Lost, since);
            sweep(&plan, dir.path(), &BTreeMap::new(), &Arc::default())
                .present
                .into_iter()
                .map(|found| found.kind(SweepCause::Lost, since))
                .collect()
        };

        assert_eq!(kinds(modified).len(), 1);
        assert_eq!(
            kinds(modified.checked_add(Duration::from_secs(1)).unwrap()),
            []
        );
        assert_eq!(
            kinds(born.checked_add(hour).unwrap()),
            [ChangeKind::Changed]
        );
        // Not every file system records a birth time.
        if metadata.created().is_ok() {
            assert_eq!(
                kinds(born.checked_sub(hour).unwrap()),
                [ChangeKind::Created]
            );
        }
    }

    #[test]
    fn a_stopped_sweep_says_so_and_a_known_path_is_not_listed_twice() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), "x").unwrap();
        std::fs::write(dir.path().join("b"), "x").unwrap();
        let modified = |name: &str| {
            std::fs::metadata(dir.path().join(name))
                .unwrap()
                .modified()
                .unwrap()
        };
        let mut cut = plan(dir.path(), SweepCause::Cut, SystemTime::UNIX_EPOCH);
        cut.audience = Audience::One(ConnectionId::next());
        cut.already.insert(dir.path().join("a"), modified("a"));
        cut.already
            .insert(dir.path().join("b"), SystemTime::UNIX_EPOCH);

        let outcome = sweep(&cut, dir.path(), &BTreeMap::new(), &Arc::default());
        let told: Vec<_> = outcome.present.iter().map(|found| &found.path).collect();
        assert_eq!(told, [&dir.path().join("b")]);
        assert_eq!(outcome.coverage, SweepCoverage::Complete);

        let stopped = Arc::new(AtomicBool::new(true));
        let outcome = sweep(&cut, dir.path(), &BTreeMap::new(), &stopped);
        assert_eq!(outcome.coverage, SweepCoverage::Stopped);
    }

    #[test]
    fn registered_plans_of_one_root_merge_with_each_connections_own_start() {
        let root = PathBuf::from("/ws");
        let (a, b) = (ConnectionId::next(), ConnectionId::next());
        let early = SystemTime::UNIX_EPOCH + Duration::from_secs(10);
        let late = SystemTime::UNIX_EPOCH + Duration::from_secs(20);
        let mut merged = SweepPlan::registered(root.clone(), a, late);
        let next = SweepPlan::registered(root.clone(), b, early);
        assert!(merged.absorbs(&next));
        merged.absorb(next);
        merged.absorb(SweepPlan::registered(root.clone(), a, early));

        assert_eq!(merged.since, early);
        let mut starts = merged.recipients();
        starts.sort_by_key(|(_, since)| *since);
        assert_eq!(starts.len(), 2);
        assert_eq!(merged.since_of(a), Some(early));
        assert_eq!(merged.since_of(b), Some(early));
        let lost = SweepPlan::new(SweepCause::Lost, root, Audience::One(a), late);
        assert!(!merged.absorbs(&lost));
        assert_eq!(lost.since_of(b), None);
    }

    #[test]
    fn audiences_drop_connections_that_are_gone() {
        let (a, b) = (ConnectionId::next(), ConnectionId::next());
        let live = HashSet::from([a]);
        let mut each = SweepPlan::registered(PathBuf::from("/ws"), a, SystemTime::UNIX_EPOCH);
        each.absorb(SweepPlan::registered(
            PathBuf::from("/ws"),
            b,
            SystemTime::UNIX_EPOCH,
        ));

        assert!(each.audience.retain_live(&live));
        assert_eq!(each.recipients().len(), 1);
        assert!(!Audience::One(b).retain_live(&live));
        assert!(Audience::All.retain_live(&live));
        assert!(
            !SweepPlan::registered(PathBuf::from("/ws"), b, SystemTime::UNIX_EPOCH)
                .audience
                .retain_live(&live)
        );
    }
}
