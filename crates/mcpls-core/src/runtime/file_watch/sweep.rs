//! Sweeps: the walk that finds what changed while events could not tell,
//! after a loss, for a first registration or under a partially watched root.

use std::collections::BTreeMap;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use tracing::debug;

use super::aggregate::{Change, Found, Observed, observe, walk};
use crate::lsp::ConnectionId;
use crate::lsp::watched_files::FileChangeKind;

/// Most entries one sweep visits.
const MAX_SWEPT_ENTRIES: usize = 100_000;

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

    /// Whether known files that are gone are reported as deleted: after a
    /// loss, and where events may never come.
    const fn recovers_deletions(self) -> bool {
        matches!(self, Self::Rescan | Self::Lost | Self::Partial)
    }
}

/// What one sweep looks at.
#[derive(Debug)]
pub struct SweepPlan {
    pub cause: SweepCause,
    pub root: PathBuf,
    /// The only connection told, or all of them.
    pub only: Option<ConnectionId>,
    /// Files modified before this are not news.
    pub since: SystemTime,
    /// Paths whose deletion may have gone untold, checked besides the known.
    pub suspects: Vec<PathBuf>,
}

/// Whether a sweep reached everything below its root.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SweepCoverage {
    #[default]
    Complete,
    /// The entry limit cut it short.
    Truncated,
}

/// What a sweep found.
#[derive(Debug, Default)]
pub struct SweepOutcome {
    /// Files that are there and changed, with their modification times.
    pub present: Vec<(Change, SystemTime)>,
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
    walk(within, &plan.root, |found| {
        if stop.load(Ordering::Relaxed) {
            return ControlFlow::Break(());
        }
        visited = visited.saturating_add(1);
        if visited > entries {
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
            // A single receiver may never have been told of any of them.
            || (plan.only.is_none()
                && plan.cause.deduplicates()
                && known.get(&path) == Some(&modified))
        {
            return ControlFlow::Continue(());
        }
        // Everything under a directory that appeared is new there.
        let kind = if plan.cause == SweepCause::Cut
            || created.is_some_and(|created| created >= plan.since)
        {
            FileChangeKind::Created
        } else {
            FileChangeKind::Changed
        };
        outcome.present.push((Change { path, kind }, modified));
        ControlFlow::Continue(())
    });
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
    outcome
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn plan(root: &std::path::Path, cause: SweepCause, since: SystemTime) -> SweepPlan {
        SweepPlan {
            cause,
            root: root.to_path_buf(),
            only: None,
            since,
            suspects: Vec::new(),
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

        let present: Vec<_> = rescan.present.iter().map(|(c, _)| c.path.clone()).collect();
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
        let kinds = |since| -> Vec<FileChangeKind> {
            let plan = plan(dir.path(), SweepCause::Lost, since);
            sweep(&plan, dir.path(), &BTreeMap::new(), &Arc::default())
                .present
                .into_iter()
                .map(|(change, _)| change.kind)
                .collect()
        };

        assert_eq!(kinds(modified).len(), 1);
        assert_eq!(
            kinds(modified.checked_add(Duration::from_secs(1)).unwrap()),
            []
        );
        assert_eq!(
            kinds(born.checked_add(hour).unwrap()),
            [FileChangeKind::Changed]
        );
        // Not every file system records a birth time.
        if metadata.created().is_ok() {
            assert_eq!(
                kinds(born.checked_sub(hour).unwrap()),
                [FileChangeKind::Created]
            );
        }
    }
}
