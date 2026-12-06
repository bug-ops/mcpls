//! Coalescing of events per path, the bounded record of files already
//! reported, and the classification of what an event left on disk.

use std::collections::{BTreeMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use ignore::WalkBuilder;

use super::source::{EventHint, is_package_dir, is_skipped};
use crate::lsp::watched_files::FileChangeKind;

/// Most paths pending at once; past it the roots are rescanned instead.
pub const MAX_PENDING_PATHS: usize = 20_000;

/// Longest path reported, in bytes.
pub const MAX_PATH_BYTES: usize = 4096;

/// Most files remembered as reported.
const MAX_KNOWN_PATHS: usize = 10_000;

/// Most files one scan of a directory that appeared reports.
pub const MAX_SCANNED_FILES: usize = 10_000;

/// Most directories one scan of a directory that appeared enters.
pub const MAX_SCANNED_DIRS: usize = 10_000;

/// What was seen for one path within a window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathEvents {
    first: EventHint,
    hints: EventHint,
}

/// The paths with events that are not reported yet.
#[derive(Debug, Default)]
pub struct Pending(BTreeMap<PathBuf, PathEvents>);

/// [`MAX_PENDING_PATHS`] was reached.
#[derive(Debug, PartialEq, Eq)]
pub struct PendingFull;

impl Pending {
    /// Merges `hint` into the events of `path`.
    pub fn add(&mut self, path: PathBuf, hint: EventHint) -> Result<(), PendingFull> {
        if path.as_os_str().len() > MAX_PATH_BYTES {
            return Ok(());
        }
        if let Some(events) = self.0.get_mut(&path) {
            events.hints = events.hints.with(hint);
            return Ok(());
        }
        if self.0.len() >= MAX_PENDING_PATHS {
            return Err(PendingFull);
        }
        self.0.insert(
            path,
            PathEvents {
                first: hint,
                hints: hint,
            },
        );
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }

    pub fn take(&mut self) -> Vec<(PathBuf, PathEvents)> {
        std::mem::take(&mut self.0).into_iter().collect()
    }
}

/// A bounded record of reported files and their modification times, oldest
/// forgotten first. It tells which files a removed directory held, spares a
/// sweep from repeating itself and finds deletions that no event told of.
#[derive(Debug)]
pub struct KnownPaths {
    capacity: usize,
    next: u64,
    by_path: BTreeMap<PathBuf, (u64, SystemTime)>,
    by_age: BTreeMap<u64, PathBuf>,
}

impl Default for KnownPaths {
    fn default() -> Self {
        Self::with_capacity(MAX_KNOWN_PATHS)
    }
}

impl KnownPaths {
    const fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity,
            next: 0,
            by_path: BTreeMap::new(),
            by_age: BTreeMap::new(),
        }
    }

    pub fn insert(&mut self, path: PathBuf, modified: SystemTime) {
        self.next = self.next.saturating_add(1);
        if let Some((age, _)) = self.by_path.insert(path.clone(), (self.next, modified)) {
            self.by_age.remove(&age);
        }
        self.by_age.insert(self.next, path);
        while self.by_path.len() > self.capacity {
            let Some((_, oldest)) = self.by_age.pop_first() else {
                break;
            };
            self.by_path.remove(&oldest);
        }
    }

    pub fn remove(&mut self, path: &Path) {
        if let Some((age, _)) = self.by_path.remove(path) {
            self.by_age.remove(&age);
        }
    }

    /// The modification time `path` had when it was reported.
    pub fn modified(&self, path: &Path) -> Option<SystemTime> {
        self.by_path.get(path).map(|(_, modified)| *modified)
    }

    pub fn contains(&self, path: &Path) -> bool {
        self.by_path.contains_key(path)
    }

    /// The paths at or below `dir`.
    pub fn under(&self, dir: &Path) -> Vec<PathBuf> {
        self.by_path
            .range(dir.to_path_buf()..)
            .take_while(|(path, _)| path.starts_with(dir))
            .map(|(path, _)| path.clone())
            .collect()
    }

    /// Every path with the modification time it had when reported.
    pub fn snapshot(&self) -> BTreeMap<PathBuf, SystemTime> {
        self.by_path
            .iter()
            .map(|(path, (_, modified))| (path.clone(), *modified))
            .collect()
    }
}

/// What a path is on disk, without following a symlink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Observed {
    File(SystemTime),
    Dir,
    Absent,
    /// A symlink, device or unreadable entry; never reported.
    Other,
}

/// Looks `path` up; blocks.
pub fn observe(path: &Path) -> Observed {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => {
            Observed::File(metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH))
        }
        Ok(metadata) if metadata.is_dir() => Observed::Dir,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Observed::Absent,
        Ok(_) | Err(_) => Observed::Other,
    }
}

/// What a change amounts to before it is matched against a connection's
/// watchers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Created,
    Changed,
    Deleted,
    /// A file renamed into place that was never reported: new, or an atomic
    /// save over an existing one. Reported as created to a watcher that wants
    /// creations, else as changed.
    Placed,
}

impl ChangeKind {
    /// The kind sent to a connection, or `None` when no watcher wants any
    /// kind this change can be.
    pub fn resolve(self, wanted: impl Fn(FileChangeKind) -> bool) -> Option<FileChangeKind> {
        let candidates: &[FileChangeKind] = match self {
            Self::Created => &[FileChangeKind::Created],
            Self::Changed => &[FileChangeKind::Changed],
            Self::Deleted => &[FileChangeKind::Deleted],
            Self::Placed => &[FileChangeKind::Created, FileChangeKind::Changed],
        };
        candidates.iter().copied().find(|kind| wanted(*kind))
    }
}

/// One change to report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub path: PathBuf,
    pub kind: ChangeKind,
}

/// What a batch of events amounts to.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Classified {
    pub changes: Vec<Change>,
    /// Directories that appeared, whose content has to be listed.
    pub appeared: Vec<PathBuf>,
}

/// Turns each path's events and what it is now into changes, updating
/// `known`.
///
/// A path that was created and is gone again, without ever being reported,
/// amounts to nothing.
pub fn classify(
    batch: Vec<(PathBuf, PathEvents)>,
    observed: &[Observed],
    known: &mut KnownPaths,
) -> Classified {
    let mut out = Classified::default();
    // A removed directory expands to files that may have events of their own.
    let mut reported_gone = HashSet::new();
    for ((path, events), observed) in batch.into_iter().zip(observed) {
        match *observed {
            Observed::File(modified) => {
                let appeared = events
                    .hints
                    .intersects(EventHint::CREATE.with(EventHint::RENAME_TO));
                // A reported file stays `Changed`: FSEvents keeps its create flag.
                let kind = if appeared
                    && !events.first.intersects(EventHint::REMOVE)
                    && !known.contains(&path)
                {
                    if events.hints.intersects(EventHint::RENAME_TO) {
                        ChangeKind::Placed
                    } else {
                        ChangeKind::Created
                    }
                } else {
                    ChangeKind::Changed
                };
                known.insert(path.clone(), modified);
                out.changes.push(Change { path, kind });
            }
            Observed::Absent => {
                let below = known.under(&path);
                let never_seen = events.first.intersects(EventHint::CREATE) && below.is_empty();
                if never_seen
                    || events
                        .hints
                        .within(EventHint::CREATE.with(EventHint::MODIFY))
                {
                    continue;
                }
                for gone in below.into_iter().chain([path]) {
                    known.remove(&gone);
                    if reported_gone.insert(gone.clone()) {
                        out.changes.push(Change {
                            path: gone,
                            kind: ChangeKind::Deleted,
                        });
                    }
                }
            }
            Observed::Dir => {
                let appeared = EventHint::CREATE
                    .with(EventHint::RENAME_TO)
                    .with(EventHint::FOLDER);
                if !events.hints.intersects(appeared) {
                    continue;
                }
                // A package directory is reported itself and never entered.
                if path.parent().is_some_and(is_package_dir) {
                    out.changes.push(Change {
                        path,
                        kind: ChangeKind::Created,
                    });
                } else {
                    out.appeared.push(path);
                }
            }
            Observed::Other => {}
        }
    }
    out
}

/// One entry a [`walk`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    Dir(PathBuf),
    File {
        path: PathBuf,
        modified: SystemTime,
        created: Option<SystemTime>,
    },
}

/// Whether `dir` is `root` or lies below it with every component from `root`
/// down a directory, none a symlink. Holds only as of the check. Blocks.
pub fn is_real_directory(root: &Path, dir: &Path) -> bool {
    let Ok(below) = dir.strip_prefix(root) else {
        return false;
    };
    let is_directory =
        |path: &Path| std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir());
    let mut path = root.to_path_buf();
    is_directory(&path)
        && below.components().all(|component| {
            path.push(component);
            matches!(component, Component::Normal(_)) && is_directory(&path)
        })
}

/// Lists everything below `start`, itself below `root`, that the skip rules
/// admit, never following symlinks, until `visit` breaks. A `start` that is no
/// longer a real directory below `root` is not listed. Blocks.
pub fn walk(root: &Path, start: &Path, mut visit: impl FnMut(Found) -> std::ops::ControlFlow<()>) {
    if !is_real_directory(root, start) {
        return;
    }
    let boundary = root.to_path_buf();
    let walker = WalkBuilder::new(start)
        .standard_filters(false)
        .follow_links(false)
        .filter_entry(move |entry| {
            entry
                .path()
                .strip_prefix(&boundary)
                .is_ok_and(|relative| !is_skipped(relative))
        })
        .build();
    for entry in walker.filter_map(Result::ok) {
        if entry.depth() == 0 {
            continue;
        }
        let Some(file_type) = entry.file_type() else {
            continue;
        };
        let found = if file_type.is_dir() {
            Found::Dir(entry.into_path())
        } else if file_type.is_file() {
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            Found::File {
                modified: metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                created: metadata.created().ok(),
                path: entry.into_path(),
            }
        } else {
            continue;
        };
        if visit(found).is_break() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: SystemTime = SystemTime::UNIX_EPOCH;

    fn batch(events: &[(&str, &[EventHint])]) -> Vec<(PathBuf, PathEvents)> {
        let mut pending = Pending::default();
        for (path, hints) in events {
            for hint in *hints {
                pending.add(PathBuf::from(path), *hint).unwrap();
            }
        }
        pending.take()
    }

    fn change(path: &str, kind: ChangeKind) -> Change {
        Change {
            path: PathBuf::from(path),
            kind,
        }
    }

    #[test]
    fn a_file_created_and_deleted_within_a_window_is_nothing() {
        let mut known = KnownPaths::default();
        let events = batch(&[("/ws/a", &[EventHint::CREATE, EventHint::REMOVE])]);

        let out = classify(events, &[Observed::Absent], &mut known);

        assert_eq!(out, Classified::default());
    }

    #[test]
    fn deleting_a_reported_file_or_one_that_existed_is_reported() {
        let mut known = KnownPaths::default();
        known.insert(PathBuf::from("/ws/a"), NOW);
        let events = batch(&[
            ("/ws/a", &[EventHint::CREATE, EventHint::REMOVE]),
            ("/ws/b", &[EventHint::MODIFY, EventHint::REMOVE]),
        ]);

        let out = classify(events, &[Observed::Absent, Observed::Absent], &mut known);

        assert_eq!(
            out.changes,
            [
                change("/ws/a", ChangeKind::Deleted),
                change("/ws/b", ChangeKind::Deleted),
            ]
        );
    }

    #[test]
    fn a_removed_directory_expands_to_the_files_it_was_known_to_hold() {
        let mut known = KnownPaths::default();
        known.insert(PathBuf::from("/ws/a/x"), NOW);
        known.insert(PathBuf::from("/ws/ab"), NOW);
        let events = batch(&[("/ws/a", &[EventHint::RENAME_FROM])]);

        let out = classify(events, &[Observed::Absent], &mut known);

        assert_eq!(
            out.changes,
            [
                change("/ws/a/x", ChangeKind::Deleted),
                change("/ws/a", ChangeKind::Deleted),
            ]
        );
        assert!(!known.contains(Path::new("/ws/a/x")));
        assert!(known.contains(Path::new("/ws/ab")));
    }

    /// `rm -rf` raises events for the directory and for each file in it.
    #[test]
    fn a_removed_directory_with_events_for_its_files_reports_each_path_once() {
        let mut known = KnownPaths::default();
        known.insert(PathBuf::from("/ws/b/f1"), NOW);
        known.insert(PathBuf::from("/ws/b/f2"), NOW);
        let events = batch(&[
            ("/ws/b", &[EventHint::REMOVE]),
            ("/ws/b/f1", &[EventHint::REMOVE]),
            ("/ws/b/f2", &[EventHint::MODIFY, EventHint::REMOVE]),
        ]);
        let gone = [Observed::Absent; 3];

        let out = classify(events, &gone, &mut known);

        // `below` holds the directory's known files, then the directory itself.
        assert_eq!(
            out.changes,
            [
                change("/ws/b/f1", ChangeKind::Deleted),
                change("/ws/b/f2", ChangeKind::Deleted),
                change("/ws/b", ChangeKind::Deleted),
            ]
        );
    }

    #[test]
    fn a_present_file_is_created_changed_or_replaced() {
        let mut known = KnownPaths::default();
        let events = batch(&[
            ("/ws/new", &[EventHint::CREATE, EventHint::MODIFY]),
            ("/ws/old", &[EventHint::MODIFY]),
            ("/ws/replaced", &[EventHint::REMOVE, EventHint::CREATE]),
        ]);
        let file = Observed::File(NOW);

        let out = classify(events, &[file, file, file], &mut known);

        assert_eq!(
            out.changes,
            [
                change("/ws/new", ChangeKind::Created),
                change("/ws/old", ChangeKind::Changed),
                change("/ws/replaced", ChangeKind::Changed),
            ]
        );
    }

    #[test]
    fn a_file_renamed_into_place_is_placed_unless_reported_before() {
        let mut known = KnownPaths::default();
        known.insert(PathBuf::from("/ws/seen"), NOW);
        let events = batch(&[
            ("/ws/unseen", &[EventHint::RENAME_TO]),
            ("/ws/seen", &[EventHint::RENAME_TO]),
            ("/ws/both", &[EventHint::CREATE, EventHint::RENAME_TO]),
        ]);
        let file = Observed::File(NOW);

        let out = classify(events, &[file, file, file], &mut known);

        assert_eq!(
            out.changes,
            [
                change("/ws/both", ChangeKind::Placed),
                change("/ws/seen", ChangeKind::Changed),
                change("/ws/unseen", ChangeKind::Placed),
            ]
        );
    }

    #[test]
    fn a_placed_file_is_created_if_wanted_else_changed_else_nothing() {
        use FileChangeKind::{Changed, Created, Deleted};
        let resolve = |kind: ChangeKind, wants: &[FileChangeKind]| {
            kind.resolve(|candidate| wants.contains(&candidate))
        };

        assert_eq!(
            resolve(ChangeKind::Placed, &[Created, Changed]),
            Some(Created)
        );
        assert_eq!(resolve(ChangeKind::Placed, &[Changed]), Some(Changed));
        assert_eq!(resolve(ChangeKind::Placed, &[Deleted]), None);
        assert_eq!(resolve(ChangeKind::Created, &[Changed]), None);
        assert_eq!(resolve(ChangeKind::Changed, &[Changed]), Some(Changed));
        assert_eq!(resolve(ChangeKind::Deleted, &[Deleted]), Some(Deleted));
    }

    #[test]
    fn a_new_directory_is_listed_and_a_new_package_only_reported() {
        let mut known = KnownPaths::default();
        let events = batch(&[
            ("/ws/node_modules/pkg", &[EventHint::CREATE]),
            ("/ws/src", &[EventHint::RENAME_TO]),
        ]);

        let out = classify(events, &[Observed::Dir, Observed::Dir], &mut known);

        assert_eq!(
            out.changes,
            [change("/ws/node_modules/pkg", ChangeKind::Created)]
        );
        assert_eq!(out.appeared, [PathBuf::from("/ws/src")]);
    }

    #[test]
    fn known_paths_forget_the_oldest_first() {
        let mut known = KnownPaths::with_capacity(2);
        for path in ["/a", "/b", "/a", "/c"] {
            known.insert(PathBuf::from(path), NOW);
        }

        assert!(known.contains(Path::new("/a")) && known.contains(Path::new("/c")));
        assert!(!known.contains(Path::new("/b")));
    }

    #[test]
    fn pending_paths_are_bounded() {
        let mut pending = Pending::default();
        for index in 0..MAX_PENDING_PATHS {
            pending
                .add(PathBuf::from(index.to_string()), EventHint::MODIFY)
                .unwrap();
        }

        assert_eq!(
            pending.add(PathBuf::from("more"), EventHint::MODIFY),
            Err(PendingFull)
        );
        assert_eq!(pending.add(PathBuf::from("0"), EventHint::REMOVE), Ok(()));
    }

    #[test]
    fn a_lookup_tells_files_directories_and_absence_apart() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, "x").unwrap();

        assert!(matches!(observe(&file), Observed::File(_)));
        assert_eq!(observe(dir.path()), Observed::Dir);
        assert_eq!(observe(&dir.path().join("none")), Observed::Absent);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_and_failed_lookups_are_never_reported() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, "x").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();

        assert_eq!(observe(&link), Observed::Other);
        // A lookup through a file fails with something other than absence.
        assert_eq!(observe(&file.join("below")), Observed::Other);
        let mut known = KnownPaths::default();
        let events = batch(&[("/ws/link", &[EventHint::CREATE])]);
        assert_eq!(
            classify(events, &[Observed::Other], &mut known),
            Classified::default()
        );
    }

    #[test]
    fn pending_ignores_overlong_paths_and_can_be_emptied() {
        let mut pending = Pending::default();
        assert!(pending.is_empty());
        let too_long = PathBuf::from("a".repeat(MAX_PATH_BYTES + 1));

        pending.add(too_long, EventHint::MODIFY).unwrap();
        assert!(pending.is_empty());
        let longest = PathBuf::from("a".repeat(MAX_PATH_BYTES));
        pending.add(longest, EventHint::MODIFY).unwrap();
        assert!(!pending.is_empty());

        pending.clear();
        assert!(pending.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_start_reached_through_a_symlink_is_not_listed() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir(outside.path().join("sub")).unwrap();
        std::fs::write(outside.path().join("sub/secret"), "x").unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("real/sub")).unwrap();
        std::fs::write(root.join("real/sub/file"), "x").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("link")).unwrap();
        std::os::unix::fs::symlink(root.join("link"), root.join("real/inner")).unwrap();
        let listed = |start: &Path| {
            let mut found = 0_usize;
            walk(root, start, |_| {
                found += 1;
                std::ops::ControlFlow::Continue(())
            });
            found
        };

        assert_eq!(listed(&root.join("real/sub")), 1);
        for start in [
            "link",
            "link/sub",
            "real/inner/sub",
            "real/sub/file",
            "none",
        ] {
            assert_eq!(listed(&root.join(start)), 0, "{start}");
        }
        assert_eq!(listed(outside.path()), 0);
        // The root itself replaced by a link.
        assert!(!is_real_directory(
            &root.join("link"),
            &root.join("link/sub")
        ));
    }
}
