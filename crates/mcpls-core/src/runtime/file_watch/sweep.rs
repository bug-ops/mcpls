//! Sweeps: the walk that finds what changed while events could not tell,
//! after a loss, for a first registration or under a partially watched root.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use tracing::debug;

use super::aggregate::{ChangeKind, Found, Gaps, Observed, Reading, observe, walk_noting};
use crate::lsp::ConnectionId;
use crate::lsp::watch_baseline::Fingerprint;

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
    /// The periodic sweep of a fully watched root, where the watcher can lose
    /// an event without saying so.
    Backstop,
    /// The listing of a directory that appeared was cut short; sweeps that
    /// directory only, once.
    Cut,
}

impl SweepCause {
    /// Whether a sweep stopped before it ran or finished leaves its span owed
    /// to the connections it served.
    pub const fn owes_when_stopped(self) -> bool {
        matches!(self, Self::Registered | Self::Lost)
    }

    /// Whether known files that are gone are reported as deleted: after a
    /// loss, and where events may never come.
    const fn recovers_deletions(self) -> bool {
        matches!(
            self,
            Self::Rescan | Self::Lost | Self::Partial | Self::Backstop
        )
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

    fn merge(&mut self, other: Self) {
        for (connection, since) in other.0 {
            self.0
                .entry(connection)
                .and_modify(|known| *known = (*known).min(since))
                .or_insert(since);
        }
    }

    /// The earliest start.
    fn earliest(&self) -> SystemTime {
        self.0
            .values()
            .copied()
            .min()
            .unwrap_or(SystemTime::UNIX_EPOCH)
    }
}

/// Who a [`SweepCause::Cut`] sweep tells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CutAudience {
    /// Every connection that wants the changes.
    All,
    /// The one whose delivery of the listing failed.
    One(ConnectionId),
}

/// Whom a sweep tells of what it found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recipient {
    /// Every connection that wants the changes.
    Every,
    One(ConnectionId),
}

impl Recipient {
    /// The connection named, `None` for every one: the shape of the engine's
    /// `only` parameters.
    pub const fn only(self) -> Option<ConnectionId> {
        match self {
            Self::Every => None,
            Self::One(connection) => Some(connection),
        }
    }
}

/// What one sweep looks for and whom it tells; each cause carries only what it
/// uses, so no pairing the sweeps do not make can be built.
#[derive(Debug)]
pub enum SweepKind {
    /// Events were lost somewhere below the root.
    Rescan { since: SystemTime },
    /// A notification to `connection` failed; `suspects` are paths whose
    /// deletion may have gone untold, checked besides the known files.
    Lost {
        connection: ConnectionId,
        since: SystemTime,
        suspects: Vec<PathBuf>,
    },
    /// The first sweep of each connection, from its own start.
    Registered(RegisteredSince),
    /// The root is not watched whole.
    Partial { since: SystemTime },
    /// The root is watched whole, but an event may have been lost silently.
    Backstop { since: SystemTime },
    /// A directory that appeared; `already` holds the files its listing
    /// reported, with the modification time they had.
    Cut {
        audience: CutAudience,
        already: BTreeMap<PathBuf, SystemTime>,
    },
}

/// What one sweep looks at.
#[derive(Debug)]
pub struct SweepPlan {
    root: PathBuf,
    kind: SweepKind,
}

impl SweepPlan {
    /// A sweep after events were lost below `root`, looking back to `since`.
    pub const fn rescan(root: PathBuf, since: SystemTime) -> Self {
        Self {
            root,
            kind: SweepKind::Rescan { since },
        }
    }

    /// A sweep making up for a failed delivery to `connection`.
    pub const fn lost(
        root: PathBuf,
        connection: ConnectionId,
        since: SystemTime,
        suspects: Vec<PathBuf>,
    ) -> Self {
        Self {
            root,
            kind: SweepKind::Lost {
                connection,
                since,
                suspects,
            },
        }
    }

    /// The first sweep of `root` for `connection`, which looks back to `since`.
    pub fn registered(root: PathBuf, connection: ConnectionId, since: SystemTime) -> Self {
        let each = RegisteredSince(HashMap::from([(connection, since)]));
        Self {
            root,
            kind: SweepKind::Registered(each),
        }
    }

    /// The sweep of a root that is not watched whole.
    pub const fn partial(root: PathBuf, since: SystemTime) -> Self {
        Self {
            root,
            kind: SweepKind::Partial { since },
        }
    }

    /// The periodic sweep of a fully watched root.
    pub const fn backstop(root: PathBuf, since: SystemTime) -> Self {
        Self {
            root,
            kind: SweepKind::Backstop { since },
        }
    }

    /// The sweep of directory `root` that appeared, which a listing left short.
    pub const fn cut(
        root: PathBuf,
        audience: CutAudience,
        already: BTreeMap<PathBuf, SystemTime>,
    ) -> Self {
        Self {
            root,
            kind: SweepKind::Cut { audience, already },
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The same walk anew if it is periodic, to queue should this run fail.
    pub fn periodic_again(&self) -> Option<Self> {
        match self.kind {
            SweepKind::Partial { since } => Some(Self::partial(self.root.clone(), since)),
            SweepKind::Backstop { since } => Some(Self::backstop(self.root.clone(), since)),
            _ => None,
        }
    }

    /// Why the sweep runs.
    pub const fn cause(&self) -> SweepCause {
        match self.kind {
            SweepKind::Rescan { .. } => SweepCause::Rescan,
            SweepKind::Lost { .. } => SweepCause::Lost,
            SweepKind::Registered(_) => SweepCause::Registered,
            SweepKind::Partial { .. } => SweepCause::Partial,
            SweepKind::Backstop { .. } => SweepCause::Backstop,
            SweepKind::Cut { .. } => SweepCause::Cut,
        }
    }

    /// Files modified before this are not news; for a registration sweep the
    /// earliest of its starts, for a cut one the epoch.
    pub fn since(&self) -> SystemTime {
        match &self.kind {
            SweepKind::Rescan { since }
            | SweepKind::Lost { since, .. }
            | SweepKind::Partial { since }
            | SweepKind::Backstop { since } => *since,
            SweepKind::Registered(each) => each.earliest(),
            SweepKind::Cut { .. } => SystemTime::UNIX_EPOCH,
        }
    }

    /// Whether files already reported with the same modification time are
    /// left out: not when a single receiver may never have been told of them.
    const fn deduplicates(&self) -> bool {
        matches!(
            self.kind,
            SweepKind::Rescan { .. }
                | SweepKind::Partial { .. }
                | SweepKind::Backstop { .. }
                | SweepKind::Cut {
                    audience: CutAudience::All,
                    ..
                }
        )
    }

    /// Whether `other` asks for the same walk.
    pub fn absorbs(&self, other: &Self) -> bool {
        self.root == other.root
            && match (&self.kind, &other.kind) {
                (SweepKind::Rescan { .. }, SweepKind::Rescan { .. })
                | (SweepKind::Registered(_), SweepKind::Registered(_))
                | (SweepKind::Partial { .. }, SweepKind::Partial { .. })
                | (SweepKind::Backstop { .. }, SweepKind::Backstop { .. }) => true,
                (SweepKind::Lost { connection: a, .. }, SweepKind::Lost { connection: b, .. }) => {
                    a == b
                }
                (SweepKind::Cut { audience: a, .. }, SweepKind::Cut { audience: b, .. }) => a == b,
                _ => false,
            }
    }

    /// Folds `other`, which [`Self::absorbs`], into this plan.
    pub fn absorb(&mut self, other: Self) {
        match (&mut self.kind, other.kind) {
            (SweepKind::Rescan { since: mine }, SweepKind::Rescan { since })
            | (SweepKind::Partial { since: mine }, SweepKind::Partial { since })
            | (SweepKind::Backstop { since: mine }, SweepKind::Backstop { since }) => {
                *mine = (*mine).min(since);
            }
            (SweepKind::Registered(mine), SweepKind::Registered(theirs)) => mine.merge(theirs),
            (
                SweepKind::Lost {
                    since: mine,
                    suspects: mine_suspects,
                    ..
                },
                SweepKind::Lost {
                    since, suspects, ..
                },
            ) => {
                *mine = (*mine).min(since);
                mine_suspects.extend(suspects);
                mine_suspects.truncate(super::MAX_SCANNED_FILES);
            }
            (SweepKind::Cut { already: mine, .. }, SweepKind::Cut { already, .. }) => {
                for (path, modified) in already {
                    if mine.len() >= super::MAX_SCANNED_FILES {
                        break;
                    }
                    mine.entry(path).or_insert(modified);
                }
            }
            _ => {}
        }
    }

    /// Each one to tell, with the time its news starts.
    pub fn recipients(&self) -> Vec<(Recipient, SystemTime)> {
        match &self.kind {
            SweepKind::Rescan { since }
            | SweepKind::Partial { since }
            | SweepKind::Backstop { since } => {
                vec![(Recipient::Every, *since)]
            }
            SweepKind::Lost {
                connection, since, ..
            } => vec![(Recipient::One(*connection), *since)],
            SweepKind::Registered(each) => each
                .iter()
                .map(|(connection, since)| (Recipient::One(connection), since))
                .collect(),
            SweepKind::Cut { audience, .. } => vec![(
                match audience {
                    CutAudience::All => Recipient::Every,
                    CutAudience::One(connection) => Recipient::One(*connection),
                },
                SystemTime::UNIX_EPOCH,
            )],
        }
    }

    /// Each named connection the sweep serves, with the time its news starts.
    pub fn served(&self) -> impl Iterator<Item = (ConnectionId, SystemTime)> {
        self.recipients()
            .into_iter()
            .filter_map(|(recipient, since)| Some((recipient.only()?, since)))
    }

    /// What a sweep stopped before it finished leaves owed: each connection it
    /// served, the root and where its news starts.
    pub fn owed_when_stopped(&self) -> Vec<(ConnectionId, PathBuf, SystemTime)> {
        if !self.cause().owes_when_stopped() {
            return Vec::new();
        }
        self.served()
            .map(|(connection, since)| (connection, self.root.clone(), since))
            .collect()
    }

    /// Drops the connections not in `live`; `false` when no one is left to
    /// serve and the plan is not for every connection.
    pub fn retain_live(&mut self, live: &HashSet<ConnectionId>) -> bool {
        match &mut self.kind {
            SweepKind::Rescan { .. }
            | SweepKind::Partial { .. }
            | SweepKind::Backstop { .. }
            | SweepKind::Cut {
                audience: CutAudience::All,
                ..
            } => true,
            SweepKind::Lost { connection, .. }
            | SweepKind::Cut {
                audience: CutAudience::One(connection),
                ..
            } => live.contains(connection),
            SweepKind::Registered(each) => {
                each.0.retain(|connection, _| live.contains(connection));
                !each.0.is_empty()
            }
        }
    }

    /// The suspected deletions of a recovery sweep, and the connection it
    /// serves, taken out of the plan.
    pub fn take_suspects(&mut self) -> Option<(ConnectionId, Vec<PathBuf>)> {
        match &mut self.kind {
            SweepKind::Lost {
                connection,
                suspects,
                ..
            } => Some((*connection, std::mem::take(suspects))),
            _ => None,
        }
    }

    /// The files a cut sweep leaves out as already reported.
    const fn already(&self) -> Option<&BTreeMap<PathBuf, SystemTime>> {
        match &self.kind {
            SweepKind::Cut { already, .. } => Some(already),
            _ => None,
        }
    }

    /// The paths whose deletion may have gone untold.
    fn suspects(&self) -> &[PathBuf] {
        match &self.kind {
            SweepKind::Lost { suspects, .. } => suspects,
            _ => &[],
        }
    }

    /// When the news of `connection` starts, if it is told by this sweep
    /// specifically.
    #[cfg(test)]
    pub fn since_of(&self, connection: ConnectionId) -> Option<SystemTime> {
        self.recipients()
            .into_iter()
            .find_map(|(recipient, since)| {
                (recipient == Recipient::One(connection)).then_some(since)
            })
    }

    /// The files a cut sweep leaves out as already reported.
    #[cfg(test)]
    pub fn already_reported(&self) -> usize {
        self.already().map_or(0, BTreeMap::len)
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
    pub fingerprint: Option<Fingerprint>,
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
    /// What an [`SweepCoverage::Unreadable`] sweep could not read.
    pub gaps: Gaps,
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
    let deduplicates = plan.deduplicates();
    let since = plan.since();
    let already = plan.already();
    let mut gaps = Gaps::default();
    let reading = walk_noting(within, plan.root(), &mut gaps, |found| {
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
        let (path, modified, created, fingerprint) = match found {
            Found::Dir(path) => {
                outcome.directories.push(path);
                return ControlFlow::Continue(());
            }
            Found::File {
                path,
                modified,
                created,
                fingerprint,
            } => (path, modified, created, fingerprint),
        };
        if modified < since
            || already.is_some_and(|already| already.get(&path) == Some(&modified))
            // A single receiver may never have been told of any of them.
            || (deduplicates && known.get(&path) == Some(&modified))
        {
            return ControlFlow::Continue(());
        }
        outcome.present.push(Present {
            path,
            modified,
            created,
            fingerprint,
        });
        ControlFlow::Continue(())
    });
    if reading == Reading::Unreadable && outcome.coverage == SweepCoverage::Complete {
        debug!("sweep could not read some entries");
        outcome.coverage = SweepCoverage::Unreadable;
    }
    if plan.cause().recovers_deletions() {
        let below = known.keys().filter(|path| path.starts_with(plan.root()));
        let suspects = plan
            .suspects()
            .iter()
            .filter(|path| path.starts_with(plan.root()) && !known.contains_key(*path));
        outcome.vanished = below
            .chain(suspects)
            .filter(|path| !stop.load(Ordering::Relaxed) && observe(path) == Observed::Absent)
            .cloned()
            .collect();
    }
    if stop.load(Ordering::Relaxed) {
        outcome.coverage = SweepCoverage::Stopped;
    }
    outcome.gaps = gaps;
    outcome
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn plan(root: &std::path::Path, cause: SweepCause, since: SystemTime) -> SweepPlan {
        let root = root.to_path_buf();
        match cause {
            SweepCause::Rescan => SweepPlan::rescan(root, since),
            SweepCause::Lost => SweepPlan::lost(root, ConnectionId::next(), since, Vec::new()),
            SweepCause::Registered => SweepPlan::registered(root, ConnectionId::next(), since),
            SweepCause::Partial => SweepPlan::partial(root, since),
            SweepCause::Backstop => SweepPlan::backstop(root, since),
            SweepCause::Cut => SweepPlan::cut(root, CutAudience::All, BTreeMap::new()),
        }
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
        let already = BTreeMap::from([
            (dir.path().join("a"), modified("a")),
            (dir.path().join("b"), SystemTime::UNIX_EPOCH),
        ]);
        let cut = SweepPlan::cut(
            dir.path().to_path_buf(),
            CutAudience::One(ConnectionId::next()),
            already,
        );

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

        assert_eq!(merged.since(), early);
        let mut starts = merged.recipients();
        starts.sort_by_key(|(_, since)| *since);
        assert_eq!(starts.len(), 2);
        assert_eq!(merged.since_of(a), Some(early));
        assert_eq!(merged.since_of(b), Some(early));
        let lost = SweepPlan::lost(root, a, late, Vec::new());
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

        assert!(each.retain_live(&live));
        assert_eq!(each.recipients().len(), 1);
        let root = PathBuf::from("/ws");
        let lost = |connection| {
            SweepPlan::lost(root.clone(), connection, SystemTime::UNIX_EPOCH, Vec::new())
        };
        assert!(!lost(b).retain_live(&live));
        assert!(lost(a).retain_live(&live));
        assert!(SweepPlan::rescan(root.clone(), SystemTime::UNIX_EPOCH).retain_live(&live));
        assert!(!SweepPlan::registered(root, b, SystemTime::UNIX_EPOCH).retain_live(&live));
    }
}
